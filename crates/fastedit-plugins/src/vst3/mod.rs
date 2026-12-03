//! VST3 hosting, on the `vst3` crate's bindings.
//!
//! VST3 is COM-shaped without being COM: reference-counted interfaces, a
//! class factory and 128-bit class ids. A plugin is two halves that may or
//! may not be the same object: a component, which processes audio, and a
//! controller, which owns the parameters and the editor. Keeping them in
//! step is the host's job: values set here go to the controller at once and
//! to the component through the processor's parameter changes.
//!
//! Values are VST3's normalised 0–1 throughout.

mod com;
pub mod module;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use vst3::Steinberg::Vst::{
    AudioBusBuffers, AudioBusBuffers__type0, BusDirections_, BusInfo, IAudioProcessor, IAudioProcessorTrait,
    IComponent, IComponentHandler, IComponentTrait, IConnectionPoint, IConnectionPointTrait, IEditController,
    IEditControllerTrait, IParameterChanges, IUnitInfo, IUnitInfoTrait, MediaTypes_, ParameterInfo,
    ParameterInfo_::ParameterFlags_, ProcessContext, ProcessContext_::StatesAndFlags_, ProcessData, ProcessModes_,
    ProcessSetup, RestartFlags_, SpeakerArr, SpeakerArrangement, String128, SymbolicSampleSizes_, UnitInfo, ProgramListInfo,
    kInfiniteTail,
};
use vst3::Steinberg::{
    FUnknown, IBStream, IPlugFrame, IPlugView, IPlugViewTrait, IPluginBaseTrait, IPluginFactory2,
    IPluginFactory2Trait, IPluginFactoryTrait, PClassInfo, PClassInfo2, PFactoryInfo, TUID, ViewRect, kResultOk,
    kResultTrue,
};
use vst3::{ComPtr, ComWrapper, Interface};

use self::com::{BStream, ComponentHandler, HostApplication, Link, ParamChanges, PlugFrame, SharedLink, lock};
use crate::io::{self, ParamChange, ProcEnds, Recent, Router};
use crate::{Config, Error, Format, ParamInfo, ParentWindow, PluginDesc, PluginEvents, ProcessMode, TailLength, c_text, failed};

/// A class id as FastRoute stored it: the 16 bytes as upper-case hex.
pub(crate) fn hex(t: &TUID) -> String {
    t.iter().map(|b| format!("{:02X}", *b as u8)).collect()
}

pub(crate) fn from_hex(s: &str) -> Option<TUID> {
    let s = s.trim();
    if s.len() != 32 || !s.is_ascii() {
        return None;
    }
    let mut t: TUID = [0; 16];
    for (i, d) in t.iter_mut().enumerate() {
        *d = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()? as _;
    }
    Some(t)
}

fn chars(s: &[std::ffi::c_char]) -> String {
    let bytes: Vec<u8> = s.iter().map(|&c| c as u8).collect();
    c_text(&bytes)
}

/// Instruments and effects share one VST3 category ("Audio Module Class");
/// what separates them is the subcategory list (`Fx|Reverb`,
/// `Instrument|Synth`), which only the second version of the factory
/// interface hands out. `None` = an instrument, left out; otherwise whether
/// it says it's an effect.
pub(crate) fn effect_kind(subcategories: &[String]) -> Option<bool> {
    let fx = subcategories.iter().any(|s| s.starts_with("Fx"));
    let instrument = subcategories.iter().any(|s| s.starts_with("Instrument"));
    if instrument && !fx { None } else { Some(fx) }
}

/// Everything in one `.vst3` module.
pub(crate) fn scan(path: &Path) -> Result<Vec<PluginDesc>, Error> {
    let f = module::factory_for(path)?;
    // SAFETY: calls into a live factory with buffers of the right types.
    unsafe {
        let mut fi: PFactoryInfo = std::mem::zeroed();
        let vendor = if f.getFactoryInfo(&mut fi) == kResultOk { chars(&fi.vendor) } else { String::new() };
        let f2 = f.cast::<IPluginFactory2>();
        let mut out = Vec::new();
        for i in 0..f.countClasses() {
            let mut ci: PClassInfo = std::mem::zeroed();
            if f.getClassInfo(i, &mut ci) != kResultOk || chars(&ci.category) != "Audio Module Class" {
                continue;
            }
            let mut ci2: PClassInfo2 = std::mem::zeroed();
            let (features, version, class_vendor) = match &f2 {
                Some(f2) if f2.getClassInfo2(i, &mut ci2) == kResultOk => (
                    chars(&ci2.subCategories)
                        .split('|')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                    chars(&ci2.version),
                    chars(&ci2.vendor),
                ),
                _ => (Vec::new(), String::new(), String::new()),
            };
            let Some(is_effect) = effect_kind(&features) else { continue };
            let id = hex(&ci.cid);
            let name = chars(&ci.name);
            out.push(PluginDesc {
                format: Format::Vst3,
                name: if name.is_empty() { id.clone() } else { name },
                id,
                vendor: if class_vendor.is_empty() { vendor.clone() } else { class_vendor },
                version,
                path: path.to_path_buf(),
                is_effect,
                features,
            });
        }
        Ok(out)
    }
}

fn channels_of(arr: SpeakerArrangement) -> usize {
    arr.count_ones() as usize
}

pub(crate) struct Vst3Plugin {
    component: ComPtr<IComponent>,
    audio: ComPtr<IAudioProcessor>,
    controller: Option<ComPtr<IEditController>>,
    /// The controller is its own object (and so needs its own terminate).
    separate: bool,
    conns: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
    host: ComWrapper<HostApplication>,
    handler: ComWrapper<ComponentHandler>,
    frame: ComWrapper<PlugFrame>,
    link: SharedLink,
    view: Option<ComPtr<IPlugView>>,
    cfg: Config,
    params: Vec<ParamInfo>,
    /// Main bus channels (0 in = no input bus).
    in_ch: usize,
    out_ch: usize,
    from_proc: Option<rtrb::Consumer<ParamChange>>,
    alive: Option<Arc<AtomicBool>>,
    /// Values set that the component may not have had yet: each new
    /// processor starts by sending them.
    recent: Recent,
    changed: Vec<u32>,
    active: bool,
    latency: usize,
    tail: TailLength,
    /// The program-change parameter: id, unit, step count.
    program: Option<(u32, i32, i32)>,
}

impl Vst3Plugin {
    fn host_context(&self) -> *mut FUnknown {
        self.host.as_com_ref::<vst3::Steinberg::Vst::IHostApplication>().map_or(std::ptr::null_mut(), |r| r.as_ptr())
            as *mut FUnknown
    }

    pub fn load(desc: &PluginDesc, cfg: Config) -> Result<Self, Error> {
        let factory = module::factory_for(&desc.path)?;
        let cid = from_hex(&desc.id).ok_or_else(|| failed(format!("{} has no usable class id.", desc.name)))?;
        let gone = || {
            failed(format!("{} is not in {} any more. Scan the plugin folders again.", desc.name, desc.path.display()))
        };
        // SAFETY: COM calls on live objects, with the interfaces asked for.
        unsafe {
            let mut obj = std::ptr::null_mut();
            let r = factory.createInstance(cid.as_ptr(), IComponent::IID.as_ptr() as *const _, &mut obj);
            let component = (r == kResultOk).then(|| ComPtr::<IComponent>::from_raw(obj as *mut IComponent)).flatten();
            let component = component.ok_or_else(gone)?;
            let link: SharedLink = Arc::new(std::sync::Mutex::new(Link::default()));
            let mut p = Vst3Plugin {
                audio: component.cast::<IAudioProcessor>().ok_or_else(|| failed(format!("{} does not process audio.", desc.name)))?,
                component,
                controller: None,
                separate: false,
                conns: None,
                host: ComWrapper::new(HostApplication),
                handler: ComWrapper::new(ComponentHandler(link.clone())),
                frame: ComWrapper::new(PlugFrame(link.clone())),
                link,
                view: None,
                cfg,
                params: Vec::new(),
                in_ch: 2,
                out_ch: 2,
                from_proc: None,
                alive: None,
                recent: Recent::default(),
                changed: Vec::new(),
                active: false,
                latency: 0,
                tail: TailLength::Frames(0),
                program: None,
            };
            if p.component.initialize(p.host_context()) != kResultOk {
                // Nothing to terminate; just let go.
                p.controller = None;
                return Err(failed(format!("{} refused to initialise.", desc.name)));
            }
            // The controller is usually a separate object; a single-component
            // effect is its own. Either way it owns the parameters.
            let mut ccid: TUID = [0; 16];
            if p.component.getControllerClassId(&mut ccid) == kResultOk && ccid != [0; 16] {
                let mut obj = std::ptr::null_mut();
                if factory.createInstance(ccid.as_ptr(), IEditController::IID.as_ptr() as *const _, &mut obj) == kResultOk
                    && let Some(c) = ComPtr::<IEditController>::from_raw(obj as *mut IEditController)
                    && c.initialize(p.host_context()) == kResultOk
                {
                    p.controller = Some(c);
                    p.separate = true;
                }
            }
            if p.controller.is_none() {
                p.controller = p.component.cast::<IEditController>();
            }
            if let Some(c) = p.controller.clone() {
                let handler = p.handler.as_com_ref::<IComponentHandler>().map_or(std::ptr::null_mut(), |r| r.as_ptr());
                c.setComponentHandler(handler);
                p.connect();
                // The controller learns the component's settings.
                let s = ComWrapper::new(BStream::default());
                if let Some(sp) = s.to_com_ptr::<IBStream>()
                    && p.component.getState(sp.as_ptr()) == kResultOk
                {
                    s.rewind();
                    c.setComponentState(sp.as_ptr());
                }
            }
            p.arrange();
            p.read_params();
            Ok(p)
        }
    }

    /// Connect the two halves straight to each other (a host may sit in the
    /// middle and marshal between threads; FastEdit, like FastRoute, never
    /// calls either half from anywhere the other isn't already safe).
    unsafe fn connect(&mut self) {
        if !self.separate {
            return;
        }
        let Some(c) = &self.controller else { return };
        if let (Some(a), Some(b)) = (self.component.cast::<IConnectionPoint>(), c.cast::<IConnectionPoint>()) {
            unsafe {
                a.connect(b.as_ptr());
                b.connect(a.as_ptr());
            }
            self.conns = Some((a, b));
        }
    }

    /// Stereo in and out (mono for mono material if the plugin can), the
    /// main buses on and the others (side-chains) off. A plugin that turns
    /// the arrangement down still runs in its own; what it reports back is
    /// what gets used.
    unsafe fn arrange(&mut self) {
        let audio = MediaTypes_::kAudio as i32;
        let (input, output) = (BusDirections_::kInput as i32, BusDirections_::kOutput as i32);
        unsafe {
            let n_in = self.component.getBusCount(audio, input).max(0);
            let n_out = self.component.getBusCount(audio, output).max(0);
            let current = |dir: i32, i: i32| {
                let mut a: SpeakerArrangement = 0;
                if self.audio.getBusArrangement(dir, i, &mut a) == kResultOk { a } else { SpeakerArr::kStereo }
            };
            let wanted: &[SpeakerArrangement] =
                if self.cfg.channels == 1 { &[SpeakerArr::kMono, SpeakerArr::kStereo] } else { &[SpeakerArr::kStereo] };
            for &w in wanted {
                let mut ins: Vec<SpeakerArrangement> = (0..n_in).map(|i| if i == 0 { w } else { current(input, i) }).collect();
                let mut outs: Vec<SpeakerArrangement> =
                    (0..n_out).map(|i| if i == 0 { w } else { current(output, i) }).collect();
                if self.audio.setBusArrangements(ins.as_mut_ptr(), n_in, outs.as_mut_ptr(), n_out) == kResultTrue {
                    break;
                }
            }
            let main = |dir: i32, n: i32| -> usize {
                if n == 0 {
                    return 0;
                }
                let mut a: SpeakerArrangement = 0;
                if self.audio.getBusArrangement(dir, 0, &mut a) == kResultOk && a != 0 {
                    return channels_of(a);
                }
                let mut info: BusInfo = std::mem::zeroed();
                if self.component.getBusInfo(audio, dir, 0, &mut info) == kResultOk {
                    info.channelCount.max(0) as usize
                } else {
                    2
                }
            };
            self.in_ch = main(input, n_in);
            self.out_ch = main(output, n_out);
            for i in 0..n_in {
                self.component.activateBus(audio, input, i, (i == 0) as u8);
            }
            for i in 0..n_out {
                self.component.activateBus(audio, output, i, (i == 0) as u8);
            }
        }
    }

    fn read_params(&mut self) {
        self.params.clear();
        self.program = None;
        let Some(c) = &self.controller else { return };
        // SAFETY: COM calls on a live controller with buffers of the right types.
        unsafe {
            let mut units = std::collections::HashMap::new();
            if let Some(u) = c.cast::<IUnitInfo>() {
                for i in 0..u.getUnitCount() {
                    let mut info: UnitInfo = std::mem::zeroed();
                    if u.getUnitInfo(i, &mut info) == kResultOk && info.id != 0 {
                        units.insert(info.id, com::wide(&info.name));
                    }
                }
            }
            for i in 0..c.getParameterCount() {
                let mut info: ParameterInfo = std::mem::zeroed();
                if c.getParameterInfo(i, &mut info) != kResultOk {
                    continue;
                }
                let f = info.flags;
                let has = |flag: i32| f & flag != 0;
                if has(ParameterFlags_::kIsProgramChange as i32) && self.program.is_none() {
                    self.program = Some((info.id, info.unitId, info.stepCount));
                }
                let mut name = com::wide(&info.title);
                if name.is_empty() {
                    name = com::wide(&info.shortTitle);
                }
                self.params.push(ParamInfo {
                    id: info.id,
                    name: if name.is_empty() { format!("Parameter {}", i + 1) } else { name },
                    unit: com::wide(&info.units),
                    group: units.get(&info.unitId).cloned().unwrap_or_default(),
                    min: 0.0,
                    max: 1.0,
                    default: info.defaultNormalizedValue.clamp(0.0, 1.0),
                    steps: info.stepCount.max(0) as u32,
                    is_enum: has(ParameterFlags_::kIsList as i32),
                    // A program-change list is a different kind of thing and
                    // doesn't belong next to the gain (FastRoute).
                    hidden: has(ParameterFlags_::kIsHidden as i32) || has(ParameterFlags_::kIsProgramChange as i32),
                    read_only: has(ParameterFlags_::kIsReadOnly as i32),
                    bypass: has(ParameterFlags_::kIsBypass as i32),
                });
            }
        }
    }

    pub fn params(&self) -> &[ParamInfo] {
        &self.params
    }

    pub fn processor_in_use(&self) -> bool {
        self.alive.as_ref().is_some_and(|a| a.load(Ordering::Acquire))
    }

    fn drain(&mut self) {
        let Some(q) = &mut self.from_proc else { return };
        while let Ok(c) = q.pop() {
            if let Some(ctl) = &self.controller {
                // SAFETY: a live controller.
                unsafe { ctl.setParamNormalized(c.id, c.value) };
            }
            self.changed.push(c.id);
        }
    }

    /// Once the processor has gone: stop the component.
    fn settle(&mut self) {
        self.drain();
        if self.alive.is_none() || self.processor_in_use() {
            return;
        }
        lock(&self.link).to_proc = None;
        self.alive = None;
        self.from_proc = None;
        self.deactivate();
    }

    fn deactivate(&mut self) {
        if self.active {
            // SAFETY: a live component; nothing is processing.
            unsafe { self.component.setActive(0) };
            self.active = false;
        }
    }

    pub fn value(&mut self, id: u32) -> f64 {
        self.settle();
        if let Some(c) = &self.controller {
            // SAFETY: a live controller.
            return unsafe { c.getParamNormalized(id) };
        }
        self.recent.get(id).or_else(|| self.params.iter().find(|p| p.id == id).map(|p| p.default)).unwrap_or(0.0)
    }

    pub fn set_value(&mut self, id: u32, value: f64) {
        self.settle();
        let value = value.clamp(0.0, 1.0);
        // The controller holds what the editor shows; the component is told
        // separately, through process. Both, or the halves disagree.
        if let Some(c) = &self.controller {
            // SAFETY: a live controller.
            unsafe { c.setParamNormalized(id, value) };
        }
        self.recent.set(id, value);
        if let Some(q) = lock(&self.link).to_proc.as_mut() {
            let _ = q.push(ParamChange { id, value });
        }
    }

    pub fn value_text(&mut self, id: u32, value: f64) -> Option<String> {
        let c = self.controller.as_ref()?;
        let mut s: String128 = [0; 128];
        // SAFETY: a live controller and a String128.
        let ok = unsafe { c.getParamStringByValue(id, value, &mut s) } == kResultOk;
        let t = com::wide(&s);
        (ok && !t.is_empty()).then_some(t)
    }

    pub fn text_to_value(&mut self, id: u32, text: &str) -> Option<f64> {
        let c = self.controller.as_ref()?;
        let mut w: Vec<u16> = text.trim().encode_utf16().collect();
        w.push(0);
        let mut v = 0.0;
        // SAFETY: a live controller and a NUL-terminated UTF-16 string.
        let ok = unsafe { c.getParamValueByString(id, w.as_mut_ptr() as *mut _, &mut v) } == kResultOk;
        (ok && v.is_finite()).then_some(v.clamp(0.0, 1.0))
    }

    /// The plugin's programs: the program list of the unit its
    /// program-change parameter belongs to (IUnitInfo), or failing that the
    /// parameter's own value texts.
    pub fn builtin_presets(&mut self) -> Vec<crate::Preset> {
        let Some((param, unit, steps)) = self.program else { return Vec::new() };
        let mut names: Vec<String> = Vec::new();
        let mut category = String::new();
        if let Some(u) = self.controller.as_ref().and_then(|c| c.cast::<IUnitInfo>()) {
            // SAFETY: COM calls on a live controller with buffers of the right types.
            unsafe {
                let mut list_id = -1;
                for i in 0..u.getUnitCount() {
                    let mut info: UnitInfo = std::mem::zeroed();
                    if u.getUnitInfo(i, &mut info) == kResultOk && info.id == unit {
                        list_id = info.programListId;
                    }
                }
                for i in 0..u.getProgramListCount() {
                    let mut li: ProgramListInfo = std::mem::zeroed();
                    if u.getProgramListInfo(i, &mut li) != kResultOk || (list_id != -1 && li.id != list_id) {
                        continue;
                    }
                    category = com::wide(&li.name);
                    for k in 0..li.programCount.max(0) {
                        let mut s: String128 = [0; 128];
                        let ok = u.getProgramName(li.id, k, &mut s) == kResultOk;
                        names.push(if ok { com::wide(&s) } else { String::new() });
                    }
                    break;
                }
            }
        }
        if names.is_empty() && steps > 0 {
            names = (0..=steps).map(|k| self.value_text(param, k as f64 / steps as f64).unwrap_or_default()).collect();
        }
        let count = names.len() as u32;
        names
            .into_iter()
            .enumerate()
            .map(|(k, n)| crate::Preset {
                name: if n.trim().is_empty() { format!("Program {}", k + 1) } else { n.trim().to_string() },
                category: category.clone(),
                kind: crate::PresetKind::Builtin(crate::BuiltinPreset::Vst3Program { param, index: k as u32, count }),
            })
            .collect()
    }

    /// Choose a program through the program-change parameter (the
    /// controller follows at once; the component when it next processes).
    pub fn load_builtin(&mut self, b: &crate::BuiltinPreset) -> Result<(), Error> {
        let crate::BuiltinPreset::Vst3Program { param, index, count } = *b else {
            return Err(Error::NotSupported("That preset isn't a VST3 program.".into()));
        };
        let v = if count > 1 { index as f64 / (count - 1) as f64 } else { 0.0 };
        self.set_value(param, v);
        self.changed.extend(self.params.iter().map(|p| p.id));
        Ok(())
    }

    pub fn latency(&mut self) -> usize {
        self.latency
    }

    pub fn tail(&mut self) -> TailLength {
        self.tail
    }

    /// `FEV3`, then the component's state and the controller's, each with a
    /// little-endian u32 length.
    pub fn save_state(&mut self) -> Result<Vec<u8>, Error> {
        self.settle();
        // SAFETY: COM calls on live objects with our own streams.
        unsafe {
            let comp = ComWrapper::new(BStream::default());
            let cp = comp.to_com_ptr::<IBStream>().ok_or_else(|| failed("No stream."))?;
            if self.component.getState(cp.as_ptr()) != kResultOk {
                return Err(failed("The plugin could not save its settings."));
            }
            let ctrl = ComWrapper::new(BStream::default());
            if let (Some(c), Some(sp)) = (&self.controller, ctrl.to_com_ptr::<IBStream>()) {
                c.getState(sp.as_ptr());
            }
            let (a, b) = (comp.bytes(), ctrl.bytes());
            let mut out = b"FEV3".to_vec();
            out.extend((a.len() as u32).to_le_bytes());
            out.extend(&a);
            out.extend((b.len() as u32).to_le_bytes());
            out.extend(&b);
            Ok(out)
        }
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), Error> {
        self.settle();
        let bad = || failed("Those settings aren't for a VST3 plugin.");
        let rest = data.strip_prefix(b"FEV3").ok_or_else(bad)?;
        let take = |r: &[u8]| -> Option<(Vec<u8>, usize)> {
            let n = u32::from_le_bytes(r.get(..4)?.try_into().ok()?) as usize;
            Some((r.get(4..4 + n)?.to_vec(), 4 + n))
        };
        let (comp, used) = take(rest).ok_or_else(bad)?;
        let (ctrl, _) = take(&rest[used..]).ok_or_else(bad)?;
        // SAFETY: COM calls on live objects with our own streams.
        unsafe {
            let s = ComWrapper::new(BStream::with(&comp));
            let sp = s.to_com_ptr::<IBStream>().ok_or_else(|| failed("No stream."))?;
            if self.component.setState(sp.as_ptr()) != kResultOk {
                return Err(failed("The plugin could not load those settings."));
            }
            if let Some(c) = &self.controller {
                s.rewind();
                c.setComponentState(sp.as_ptr());
                if !ctrl.is_empty() {
                    let s2 = ComWrapper::new(BStream::with(&ctrl));
                    if let Some(sp2) = s2.to_com_ptr::<IBStream>() {
                        c.setState(sp2.as_ptr());
                    }
                }
            }
        }
        self.recent.clear();
        self.changed.extend(self.params.iter().map(|p| p.id));
        Ok(())
    }

    pub fn has_editor(&mut self) -> bool {
        self.controller.is_some()
    }

    pub fn open_editor(&mut self, parent: ParentWindow) -> Result<(u32, u32), Error> {
        if self.view.is_some() {
            return Ok(self.editor_size().unwrap_or((640, 400)));
        }
        let none = || Error::NotSupported("This plugin has no editor.".into());
        let c = self.controller.clone().ok_or_else(none)?;
        let (handle, ty) = match parent {
            ParentWindow::Win32(h) => (h, vst3::Steinberg::kPlatformTypeHWND),
            ParentWindow::Cocoa(v) => (v, vst3::Steinberg::kPlatformTypeNSView),
            ParentWindow::X11(_) => {
                return Err(Error::NotSupported("VST3 editors can't be shown on Linux yet.".into()));
            }
        };
        // SAFETY: COM calls on live objects; the caller keeps `parent` alive.
        unsafe {
            let view = ComPtr::<IPlugView>::from_raw(c.createView(c"editor".as_ptr())).ok_or_else(none)?;
            if view.isPlatformTypeSupported(ty) != kResultTrue {
                return Err(Error::NotSupported("This plugin's editor can't be shown in a FastEdit window.".into()));
            }
            let frame = self.frame.as_com_ref::<IPlugFrame>().map_or(std::ptr::null_mut(), |r| r.as_ptr());
            view.setFrame(frame);
            if view.attached(handle, ty) != kResultOk {
                view.setFrame(std::ptr::null_mut());
                return Err(failed("The plugin's editor would not attach to its window."));
            }
            self.view = Some(view);
        }
        Ok(self.editor_size().unwrap_or((640, 400)))
    }

    pub fn editor_size(&mut self) -> Option<(u32, u32)> {
        let v = self.view.as_ref()?;
        let mut r = ViewRect { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: a live view.
        (unsafe { v.getSize(&mut r) } == kResultOk)
            .then(|| ((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32))
    }

    pub fn close_editor(&mut self) {
        if let Some(v) = self.view.take() {
            // SAFETY: a live, attached view.
            unsafe {
                v.removed();
                v.setFrame(std::ptr::null_mut());
            }
        }
    }

    pub fn processor(&mut self, mode: ProcessMode) -> Result<Vst3Processor, Error> {
        self.settle();
        if self.processor_in_use() {
            return Err(Error::InUse);
        }
        self.deactivate();
        let pmode = match mode {
            ProcessMode::Realtime => ProcessModes_::kRealtime,
            ProcessMode::Offline => ProcessModes_::kOffline,
        } as i32;
        // SAFETY: COM calls on live objects; nothing is processing.
        unsafe {
            let mut setup = ProcessSetup {
                processMode: pmode,
                symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
                maxSamplesPerBlock: self.cfg.max_block as i32,
                sampleRate: self.cfg.rate,
            };
            if self.audio.setupProcessing(&mut setup) != kResultOk {
                return Err(failed(format!("The plugin would not run at {} Hz.", self.cfg.rate)));
            }
            if self.component.setActive(1) != kResultOk {
                return Err(failed("The plugin would not start."));
            }
            self.active = true;
            self.latency = self.audio.getLatencySamples() as usize;
            self.tail = match self.audio.getTailSamples() {
                t if t == kInfiniteTail => TailLength::Infinite,
                t => TailLength::Frames(t as usize),
            };
        }
        let (mut ui, ends) = io::queues();
        for c in self.recent.iter() {
            let _ = ui.to_proc.push(c);
        }
        let block = self.cfg.max_block;
        let mut in_bufs = vec![vec![0.0f32; block]; self.in_ch];
        let mut out_bufs = vec![vec![0.0f32; block]; self.out_ch];
        let pool = self.params.len().clamp(16, 512);
        let changes = ComWrapper::new(ParamChanges::new(pool));
        let out_changes = ComWrapper::new(ParamChanges::new(pool));
        let ptr = |c: &ComWrapper<ParamChanges>| {
            c.as_com_ref::<IParameterChanges>().map_or(std::ptr::null_mut(), |r| r.as_ptr())
        };
        // SAFETY: a plain C struct; zero is a valid (empty) context.
        let mut ctx: ProcessContext = unsafe { std::mem::zeroed() };
        ctx.state = (StatesAndFlags_::kTempoValid | StatesAndFlags_::kTimeSigValid) as u32;
        ctx.sampleRate = self.cfg.rate;
        ctx.tempo = 120.0;
        ctx.timeSigNumerator = 4;
        ctx.timeSigDenominator = 4;
        let proc = Vst3Processor {
            audio: self.audio.clone(),
            changes_ptr: ptr(&changes),
            out_ptr: ptr(&out_changes),
            changes,
            out_changes,
            in_ptrs: in_bufs.iter_mut().map(|b| b.as_mut_ptr()).collect(),
            out_ptrs: out_bufs.iter_mut().map(|b| b.as_mut_ptr()).collect(),
            in_bufs,
            out_bufs,
            ctx,
            mode: pmode,
            router: Router::new(self.cfg.channels, self.latency),
            block,
            latency: self.latency,
            tail: self.tail,
            processing: false,
            ends,
        };
        lock(&self.link).to_proc = Some(ui.to_proc);
        self.from_proc = Some(ui.from_proc);
        self.alive = Some(ui.alive);
        Ok(proc)
    }

    pub fn poll(&mut self) -> PluginEvents {
        let mut ev = PluginEvents::default();
        self.settle();
        let (edits, restart, resize) = {
            let mut l = lock(&self.link);
            (std::mem::take(&mut l.edits), std::mem::take(&mut l.restart), l.resize.take())
        };
        for c in edits {
            self.recent.set(c.id, c.value);
            self.changed.push(c.id);
        }
        let has = |f: i32| restart & f != 0;
        if has(RestartFlags_::kParamTitlesChanged as i32) || has(RestartFlags_::kParamIDMappingChanged as i32) {
            self.read_params();
            ev.params_changed = true;
        }
        if has(RestartFlags_::kParamValuesChanged as i32) {
            self.changed.extend(self.params.iter().map(|p| p.id));
        }
        ev.restart = has(RestartFlags_::kLatencyChanged as i32)
            || has(RestartFlags_::kIoChanged as i32)
            || has(RestartFlags_::kReloadComponent as i32);
        ev.editor_resize = resize;
        self.changed.sort_unstable();
        self.changed.dedup();
        ev.changed = std::mem::take(&mut self.changed);
        ev
    }
}

impl Drop for Vst3Plugin {
    fn drop(&mut self) {
        self.close_editor();
        self.settle();
        if self.processor_in_use() {
            // Tearing the component down under its processor would crash
            // it: leave it to be freed with the processor's references.
            return;
        }
        // SAFETY: COM calls on live objects; nothing is processing.
        unsafe {
            self.deactivate();
            if let Some(c) = &self.controller {
                c.setComponentHandler(std::ptr::null_mut());
            }
            if let Some((a, b)) = self.conns.take() {
                a.disconnect(b.as_ptr());
                b.disconnect(a.as_ptr());
            }
            if let Some(c) = self.controller.take()
                && self.separate
            {
                c.terminate();
            }
            self.component.terminate();
        }
    }
}

pub(crate) struct Vst3Processor {
    audio: ComPtr<IAudioProcessor>,
    changes: ComWrapper<ParamChanges>,
    out_changes: ComWrapper<ParamChanges>,
    changes_ptr: *mut IParameterChanges,
    out_ptr: *mut IParameterChanges,
    in_bufs: Vec<Vec<f32>>,
    out_bufs: Vec<Vec<f32>>,
    /// Pointers to the buffers above, as VST3 wants them.
    in_ptrs: Vec<*mut f32>,
    out_ptrs: Vec<*mut f32>,
    ctx: ProcessContext,
    mode: i32,
    router: Router,
    block: usize,
    latency: usize,
    tail: TailLength,
    processing: bool,
    ends: ProcEnds,
}

// SAFETY: the raw pointers point into this struct's own heap buffers and
// parameter-change objects; the plugin's processor is called from one
// thread at a time, which is all VST3 asks.
unsafe impl Send for Vst3Processor {}

impl Vst3Processor {
    pub fn tail(&self) -> TailLength {
        self.tail
    }

    pub fn latency(&self) -> usize {
        self.latency
    }

    pub fn reset(&mut self) {
        // VST3 has no reset: going out of processing and back in is it.
        if self.processing {
            // SAFETY: a live processor, on the processing thread.
            unsafe {
                self.audio.setProcessing(0);
                self.audio.setProcessing(1);
            }
        }
        self.router.reset();
        self.ctx.projectTimeSamples = 0;
        self.ctx.continousTimeSamples = 0;
    }

    pub fn stop(&mut self) {
        if self.processing {
            // SAFETY: a live processor, on the processing thread.
            unsafe { self.audio.setProcessing(0) };
            self.processing = false;
        }
    }

    pub fn process(&mut self, bufs: &mut [&mut [f32]]) {
        let total = bufs.first().map_or(0, |b| b.len());
        let mut off = 0;
        while off < total {
            let n = (total - off).min(self.block);
            self.block_of(bufs, off, n);
            self.router.delay_extra(bufs, off, n);
            off += n;
        }
    }

    fn block_of(&mut self, bufs: &mut [&mut [f32]], off: usize, n: usize) {
        self.changes.clear();
        while let Ok(c) = self.ends.from_ui.peek() {
            if !self.changes.add(*c) {
                break;
            }
            let _ = self.ends.from_ui.pop();
        }
        if !self.processing {
            // SAFETY: a live, active processor, on the processing thread.
            unsafe { self.audio.setProcessing(1) };
            self.processing = true;
        }
        self.router.feed(bufs, off, n, &mut self.in_bufs);
        self.out_changes.clear();
        let mut inb = AudioBusBuffers {
            numChannels: self.in_ptrs.len() as i32,
            silenceFlags: 0,
            __field0: AudioBusBuffers__type0 { channelBuffers32: self.in_ptrs.as_mut_ptr() },
        };
        let mut outb = AudioBusBuffers {
            numChannels: self.out_ptrs.len() as i32,
            silenceFlags: 0,
            __field0: AudioBusBuffers__type0 { channelBuffers32: self.out_ptrs.as_mut_ptr() },
        };
        let has_in = !self.in_ptrs.is_empty();
        let mut data = ProcessData {
            processMode: self.mode,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            numSamples: n as i32,
            numInputs: has_in as i32,
            numOutputs: 1,
            inputs: if has_in { &mut inb as *mut AudioBusBuffers } else { std::ptr::null_mut() },
            outputs: &mut outb as *mut AudioBusBuffers,
            inputParameterChanges: self.changes_ptr,
            outputParameterChanges: self.out_ptr,
            inputEvents: std::ptr::null_mut(),
            outputEvents: std::ptr::null_mut(),
            processContext: &mut self.ctx,
        };
        // SAFETY: every pointer in `data` is valid for this call.
        let ok = unsafe { self.audio.process(&mut data) } == kResultOk;
        self.ctx.projectTimeSamples += n as i64;
        self.ctx.continousTimeSamples += n as i64;
        if ok {
            // Channels the plugin flags silent may not have been written.
            for (c, b) in self.out_bufs.iter_mut().enumerate() {
                if c < 64 && outb.silenceFlags & (1 << c) != 0 {
                    b[..n].fill(0.0);
                }
            }
            self.router.take(&self.out_bufs, bufs, off, n);
        }
        let to_ui = &mut self.ends.to_ui;
        self.out_changes.for_each(|c| {
            let _ = to_ui.push(c);
        });
    }
}

impl Drop for Vst3Processor {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_ids_round_trip_as_hex() {
        let t: TUID = vst3::uid(0x6E332252, 0x54224A00, 0xAA69301A, 0xF318797D);
        let h = hex(&t);
        assert_eq!(h.len(), 32);
        assert_eq!(from_hex(&h), Some(t));
        assert_eq!(from_hex(&h.to_lowercase()), Some(t));
        assert_eq!(from_hex("12"), None);
    }

    #[test]
    fn instruments_are_left_out() {
        let f = |v: &[&str]| effect_kind(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(f(&["Fx", "Reverb"]), Some(true));
        assert_eq!(f(&["Instrument", "Synth"]), None);
        assert_eq!(f(&["Fx", "Instrument"]), Some(true));
        assert_eq!(f(&[]), Some(false));
    }
}
