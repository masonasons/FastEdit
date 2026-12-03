//! Audio Unit hosting on macOS, through the C API (AudioComponent /
//! AudioUnit, version 2; version 3 extensions come through the system's
//! bridge with `AudioComponentInstanceNew`).
//!
//! One `AudioUnit` instance serves both sides: the UI thread reads and sets
//! parameters, state and presets on it, and the processor renders it with
//! `AudioUnitRender`, pulling its input from a render callback that reads
//! the processor's own buffers. The unit is initialised (stream formats and
//! block size fixed) when it's loaded and stays so; making a processor
//! resets it and sets offline or realtime rendering. Values set while a
//! processor exists reach it through its queue and are set on the unit at
//! the start of its next block (`AudioUnitSetParameter` there), like the
//! other formats. Values are the unit's own (plain) parameter values.
//!
//! Parameter changes the plugin makes itself (its editor, or one setting
//! moving another) arrive through an `AUEventListener` on the main run loop;
//! a property listener reports parameter list and latency changes.

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::cocoa;
use super::ffi::*;
use super::{
    AuId, FLAG_CF_NAME_RELEASE, FLAG_HAS_CF_NAME, FLAG_HAS_CLUMP, FLAG_VALUES_HAVE_STRINGS, UNIT_CUSTOM, UNIT_INDEXED,
    classify, fallback_text, is_effect_type, module_id, module_path, parse_text, preset_keys_match, secs_to_frames,
    split_name, tail_length, type_feature, version_text,
};
use crate::io::{self, ParamChange, ProcEnds, Recent, Router, UiEnds};
use crate::{
    BuiltinPreset, Config, Error, Format, ParamInfo, ParentWindow, PluginDesc, PluginEvents, Preset, PresetKind,
    ProcessMode, TailLength, c_text, failed,
};

// --- small helpers ------------------------------------------------------------

/// Read a fixed-size property.
unsafe fn get_prop<T>(unit: AudioUnit, id: u32, scope: u32, elem: u32, out: &mut T) -> OSStatus {
    let mut size = std::mem::size_of::<T>() as u32;
    // SAFETY: `out` is a valid `T` the size we say.
    unsafe { AudioUnitGetProperty(unit, id, scope, elem, out as *mut T as *mut c_void, &mut size) }
}

/// Set a fixed-size property.
unsafe fn set_prop<T>(unit: AudioUnit, id: u32, scope: u32, elem: u32, v: &T) -> OSStatus {
    // SAFETY: `v` is a valid `T` the size we say.
    unsafe { AudioUnitSetProperty(unit, id, scope, elem, v as *const T as *const c_void, std::mem::size_of::<T>() as u32) }
}

/// A property in seconds (latency, tail); 0 if the unit doesn't say.
fn seconds(unit: AudioUnit, id: u32) -> f64 {
    let mut v = 0f64;
    // SAFETY: a live unit; both properties are a Float64.
    if unsafe { get_prop(unit, id, kAudioUnitScope_Global, 0, &mut v) } == noErr { v } else { 0.0 }
}

fn param_address(unit: AudioUnit, id: u32) -> AudioUnitParameter {
    AudioUnitParameter { mAudioUnit: unit, mParameterID: id, mScope: kAudioUnitScope_Global, mElement: 0 }
}

/// Float, packed, non-interleaved: one buffer per channel.
fn stream_format(rate: f64, channels: u32) -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        mSampleRate: rate,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagIsNonInterleaved,
        mBytesPerPacket: 4,
        mFramesPerPacket: 1,
        mBytesPerFrame: 4,
        mChannelsPerFrame: channels,
        mBitsPerChannel: 32,
        mReserved: 0,
    }
}

/// A property list as bytes (`format`: binary or XML).
fn plist_bytes(plist: CFTypeRef, format: CFIndex) -> Result<Vec<u8>, Error> {
    let mut err: CFErrorRef = null_mut();
    // SAFETY: a live property list; the error is ours to release.
    let data = Cf(unsafe { CFPropertyListCreateData(null(), plist, format, 0, &mut err) });
    let _err = Cf(err as CFTypeRef);
    if data.is_null() {
        return Err(failed("The plugin's settings could not be written out."));
    }
    // SAFETY: a live CFData; the pointer is valid for its length.
    unsafe {
        let n = CFDataGetLength(data.0).max(0) as usize;
        let p = CFDataGetBytePtr(data.0);
        Ok(if p.is_null() || n == 0 { Vec::new() } else { std::slice::from_raw_parts(p, n).to_vec() })
    }
}

/// Bytes (binary or XML) back to a property list, if it is a dictionary.
fn plist_dict(bytes: &[u8]) -> Option<Cf> {
    // SAFETY: CF calls with valid buffers; results owned by `Cf`.
    unsafe {
        let data = Cf(CFDataCreate(null(), bytes.as_ptr(), bytes.len() as CFIndex));
        if data.is_null() {
            return None;
        }
        let plist = Cf(CFPropertyListCreateWithData(null(), data.0, kCFPropertyListImmutable, null_mut(), null_mut()));
        (!plist.is_null() && CFGetTypeID(plist.0) == CFDictionaryGetTypeID()).then_some(plist)
    }
}

/// A number in a dictionary.
fn dict_int(dict: CFDictionaryRef, key: &str) -> Option<i64> {
    let k = cf_string(key);
    // SAFETY: a live dictionary and key; the value is borrowed.
    unsafe {
        let v = CFDictionaryGetValue(dict, k.0);
        if v.is_null() || CFGetTypeID(v) != CFNumberGetTypeID() {
            return None;
        }
        let mut n = 0i64;
        (CFNumberGetValue(v, kCFNumberSInt64Type, &mut n as *mut i64 as *mut c_void) != 0).then_some(n)
    }
}

/// Whether a ClassInfo / `.aupreset` dictionary is for this component.
fn dict_is_for(dict: CFDictionaryRef, id: &AuId) -> bool {
    match (dict_int(dict, "type"), dict_int(dict, "subtype"), dict_int(dict, "manufacturer")) {
        (Some(k), Some(s), Some(m)) => preset_keys_match(id, k, s, m),
        _ => false,
    }
}

/// Whether the `.aupreset` file at `path` is for the Audio Unit with this
/// id (FastEdit's `aufx:dely:appl`).
pub(crate) fn aupreset_is_for(path: &Path, id: &str) -> bool {
    let Some(id) = AuId::parse(id) else { return false };
    // Presets are small; anything huge isn't one.
    if std::fs::metadata(path).map_or(true, |m| m.len() > 64 << 20) {
        return false;
    }
    std::fs::read(path).ok().and_then(|b| plist_dict(&b)).is_some_and(|d| dict_is_for(d.0, &id))
}

// --- finding components -------------------------------------------------------

fn find(id: &AuId) -> Option<AudioComponent> {
    let d = AudioComponentDescription {
        componentType: id.kind,
        componentSubType: id.sub,
        componentManufacturer: id.manu,
        componentFlags: 0,
        componentFlagsMask: 0,
    };
    // SAFETY: a valid description; components are owned by the system.
    let c = unsafe { AudioComponentFindNext(null_mut(), &d) };
    (!c.is_null()).then_some(c)
}

/// A component's id, full name ("Apple: AUDelay"), version and flags.
fn info(c: AudioComponent) -> Option<(AuId, String, u32, u32)> {
    // SAFETY: a live component and out-pointers of the right types.
    unsafe {
        let mut d = AudioComponentDescription::default();
        if AudioComponentGetDescription(c, &mut d) != noErr {
            return None;
        }
        let id = AuId { kind: d.componentType, sub: d.componentSubType, manu: d.componentManufacturer };
        let mut name: CFStringRef = null();
        let full = if AudioComponentCopyName(c, &mut name) == noErr {
            let n = Cf(name);
            string_of(n.0)
        } else {
            String::new()
        };
        let full = if full.is_empty() { id.text() } else { full };
        let mut version = 0u32;
        if AudioComponentGetVersion(c, &mut version) != noErr {
            version = 0;
        }
        Some((id, full, version, d.componentFlags))
    }
}

fn describe(id: &AuId, full: &str, version: u32, flags: u32) -> PluginDesc {
    let (vendor, name) = split_name(full, id.manu);
    let mut features = vec![type_feature(id.kind).to_string()];
    if flags & kAudioComponentFlag_IsV3AudioUnit != 0 {
        features.push("AUv3".into());
    }
    PluginDesc {
        format: Format::Au,
        id: id.text(),
        name,
        vendor,
        version: version_text(version),
        path: module_path(id, full),
        is_effect: true,
        features,
    }
}

/// Every Audio Unit effect on the system as a pseudo module, each
/// component once. Reads the system's component list only: no plugin code
/// runs.
pub(crate) fn list() -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for kind in [super::TYPE_EFFECT, super::TYPE_MUSIC_EFFECT] {
        let d = AudioComponentDescription { componentType: kind, ..Default::default() };
        let mut c: AudioComponent = null_mut();
        loop {
            // SAFETY: a valid description; the previous component or null.
            c = unsafe { AudioComponentFindNext(c, &d) };
            if c.is_null() {
                break;
            }
            if let Some((id, full, _, _)) = info(c)
                && is_effect_type(id.kind)
                && seen.insert(id)
            {
                out.push(module_path(&id, &full));
            }
        }
    }
    out.sort();
    out
}

/// The cache stamp of a pseudo module: the component's version (it changes
/// when the plugin is updated).
pub(crate) fn stamp(path: &Path) -> (u64, u64) {
    module_id(path).and_then(|id| find(&id)).and_then(info).map_or((0, 0), |(_, _, v, _)| (v as u64, 0))
}

/// Stream formats, block size, initialise. Returns the (input, output)
/// channel counts the unit took: stereo (or mono for mono material) if it
/// can, otherwise the nearest it accepts.
fn prepare(unit: AudioUnit, rate: f64, channels: usize, max_block: usize, name: &str) -> Result<(usize, usize), Error> {
    let tries: &[(u32, u32)] = if channels == 1 { &[(1, 1), (2, 2), (1, 2)] } else { &[(2, 2), (1, 2), (1, 1)] };
    let mut chosen = None;
    for &(i, o) in tries {
        // SAFETY: a live, uninitialised unit and a valid format.
        let ok = unsafe {
            set_prop(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 0, &stream_format(rate, i)) == noErr
                && set_prop(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 0, &stream_format(rate, o))
                    == noErr
        };
        if ok {
            chosen = Some((i as usize, o as usize));
            break;
        }
    }
    let chans = chosen.ok_or_else(|| failed(format!("{name} can't process mono or stereo audio at {rate} Hz.")))?;
    let max = max_block as u32;
    // SAFETY: as above. Not every unit has the property; that's fine.
    unsafe {
        let _ = set_prop(unit, kAudioUnitProperty_MaximumFramesPerSlice, kAudioUnitScope_Global, 0, &max);
        let st = AudioUnitInitialize(unit);
        if st != noErr {
            return Err(failed(format!("{name} would not start (error {st}).")));
        }
    }
    Ok(chans)
}

/// Open the component a pseudo module names to check it works (the scan
/// child's job: this runs the plugin's code).
pub(crate) fn scan(path: &Path) -> Result<Vec<PluginDesc>, Error> {
    let id = module_id(path).ok_or_else(|| failed(format!("{} is not an Audio Unit.", path.display())))?;
    let comp = find(&id).ok_or_else(|| failed(format!("The Audio Unit {} is not installed any more.", id.text())))?;
    let (_, full, version, flags) = info(comp).ok_or_else(|| failed(format!("The Audio Unit {} can't be read.", id.text())))?;
    let desc = describe(&id, &full, version, flags);
    let mut unit: AudioUnit = null_mut();
    // SAFETY: a live component.
    let st = unsafe { AudioComponentInstanceNew(comp, &mut unit) };
    if st != noErr || unit.is_null() {
        let why = if flags & kAudioComponentFlag_RequiresAsyncInstantiation != 0 {
            " It can only be opened asynchronously, which FastEdit doesn't do yet."
        } else {
            ""
        };
        return Err(failed(format!("{full} would not open (error {st}).{why}")));
    }
    let r = prepare(unit, 44_100.0, 2, 1024, &full);
    // SAFETY: the instance made above, done with.
    unsafe {
        if r.is_ok() {
            AudioUnitUninitialize(unit);
        }
        AudioComponentInstanceDispose(unit);
    }
    r.map(|_| vec![desc])
}

// --- listeners -----------------------------------------------------------------

/// What the plugin did, from its listeners, for `poll`.
#[derive(Default)]
struct Shared {
    /// Parameters it changed (main run loop).
    changed: Mutex<Vec<u32>>,
    /// "Every parameter changed" (a preset, say).
    all: AtomicBool,
    params_changed: AtomicBool,
    latency_changed: AtomicBool,
}

unsafe extern "C" fn on_event(refcon: *mut c_void, _obj: *mut c_void, ev: *const AudioUnitEvent, _t: u64, _v: f32) {
    if refcon.is_null() || ev.is_null() {
        return;
    }
    // SAFETY: refcon is the plugin's `Shared`, alive until the listener is
    // disposed of; the event is valid for this call.
    let (s, ev) = unsafe { (&*(refcon as *const Shared), &*ev) };
    if ev.mEventType != kAudioUnitEvent_ParameterValueChange {
        return;
    }
    // SAFETY: a parameter event carries a parameter.
    let id = unsafe { ev.mArgument.mParameter.mParameterID };
    if id == kAUParameterListener_AnyParameter {
        s.all.store(true, Ordering::Release);
        return;
    }
    let mut c = s.changed.lock().unwrap_or_else(|e| e.into_inner());
    if c.len() < io::QUEUE {
        c.push(id);
    } else {
        s.all.store(true, Ordering::Release);
    }
}

unsafe extern "C" fn on_property(refcon: *mut c_void, _unit: AudioUnit, id: u32, _scope: u32, _elem: u32) {
    if refcon.is_null() {
        return;
    }
    // SAFETY: as for `on_event`; may be any thread, so atomics only.
    let s = unsafe { &*(refcon as *const Shared) };
    if id == kAudioUnitProperty_ParameterList {
        s.params_changed.store(true, Ordering::Release);
    } else if id == kAudioUnitProperty_Latency {
        s.latency_changed.store(true, Ordering::Release);
    }
}

const WATCHED: [u32; 2] = [kAudioUnitProperty_ParameterList, kAudioUnitProperty_Latency];

// --- the plugin (UI thread) ----------------------------------------------------

/// What `ParamInfo` doesn't hold but the text conversions need.
struct Extra {
    unit: u32,
    unit_text: String,
    flags: u32,
    /// Value strings of an indexed parameter.
    strings: Vec<String>,
}

pub(crate) struct AuPlugin {
    unit: AudioUnit,
    id: AuId,
    name: String,
    cfg: Config,
    in_ch: usize,
    out_ch: usize,
    params: Vec<ParamInfo>,
    extra: HashMap<u32, Extra>,
    ui: Option<UiEnds>,
    recent: Recent,
    changed: Vec<u32>,
    /// Values set here, for the plugin's own editor to hear about at the
    /// next poll (once a processor has set them on the unit).
    notify: Vec<u32>,
    shared: Arc<Shared>,
    /// The listeners' reference to `shared` (`Arc::into_raw`), or null.
    shared_raw: *const Shared,
    listener: AUEventListenerRef,
    initialized: bool,
    /// The offline-render setting last given.
    offline: Option<bool>,
    latency: usize,
    tail: TailLength,
    editor: Option<(cocoa::View, (u32, u32))>,
}

impl AuPlugin {
    pub fn load(desc: &PluginDesc, cfg: Config) -> Result<Self, Error> {
        let id = AuId::parse(&desc.id).ok_or_else(|| failed(format!("{} has no usable Audio Unit id.", desc.name)))?;
        let comp = find(&id).ok_or_else(|| {
            failed(format!("{} is not installed any more. Scan for plugins again.", desc.name))
        })?;
        let mut unit: AudioUnit = null_mut();
        // SAFETY: a live component.
        let st = unsafe { AudioComponentInstanceNew(comp, &mut unit) };
        if st != noErr || unit.is_null() {
            return Err(failed(format!("{} would not open (error {st}).", desc.name)));
        }
        // From here on, dropping `p` disposes of the instance.
        let mut p = AuPlugin {
            unit,
            id,
            name: desc.name.clone(),
            cfg,
            in_ch: 2,
            out_ch: 2,
            params: Vec::new(),
            extra: HashMap::new(),
            ui: None,
            recent: Recent::default(),
            changed: Vec::new(),
            notify: Vec::new(),
            shared: Arc::new(Shared::default()),
            shared_raw: null(),
            listener: null_mut(),
            initialized: false,
            offline: None,
            latency: 0,
            tail: TailLength::Frames(0),
            editor: None,
        };
        let (i, o) = prepare(unit, cfg.rate, cfg.channels, cfg.max_block, &desc.name)?;
        p.initialized = true;
        p.in_ch = i;
        p.out_ch = o;
        p.shared_raw = Arc::into_raw(p.shared.clone());
        for prop in WATCHED {
            // SAFETY: a live unit; `shared_raw` lives until the unit is gone.
            unsafe { AudioUnitAddPropertyListener(unit, prop, on_property, p.shared_raw as *mut c_void) };
        }
        p.read_params();
        p.make_listener();
        p.latency = secs_to_frames(seconds(unit, kAudioUnitProperty_Latency), cfg.rate);
        p.tail = tail_length(seconds(unit, kAudioUnitProperty_TailTime), cfg.rate);
        Ok(p)
    }

    fn read_params(&mut self) {
        self.params.clear();
        self.extra.clear();
        let unit = self.unit;
        let mut size = 0u32;
        let mut writable = 0u8;
        // SAFETY: a live unit and out-pointers of the right types.
        let st = unsafe {
            AudioUnitGetPropertyInfo(unit, kAudioUnitProperty_ParameterList, kAudioUnitScope_Global, 0, &mut size, &mut writable)
        };
        if st != noErr || size < 4 {
            return;
        }
        let mut ids = vec![0u32; size as usize / 4];
        let mut got = (ids.len() * 4) as u32;
        // SAFETY: a buffer of `got` bytes.
        let st = unsafe {
            AudioUnitGetProperty(
                unit,
                kAudioUnitProperty_ParameterList,
                kAudioUnitScope_Global,
                0,
                ids.as_mut_ptr() as *mut c_void,
                &mut got,
            )
        };
        if st != noErr {
            return;
        }
        ids.truncate(got as usize / 4);
        let mut clumps: HashMap<u32, String> = HashMap::new();
        for (i, &pid) in ids.iter().enumerate() {
            // SAFETY: a plain C struct; zero is a valid empty one.
            let mut info: AudioUnitParameterInfo = unsafe { std::mem::zeroed() };
            // SAFETY: a live unit; the element is the parameter id.
            if unsafe { get_prop(unit, kAudioUnitProperty_ParameterInfo, kAudioUnitScope_Global, pid, &mut info) } != noErr {
                continue;
            }
            let mut name = String::new();
            if info.flags & FLAG_HAS_CF_NAME != 0 && !info.cfNameString.is_null() {
                // SAFETY: a CFString the unit gave us, ours to release when it says so.
                unsafe {
                    name = string_of(info.cfNameString);
                    if info.flags & FLAG_CF_NAME_RELEASE != 0 {
                        CFRelease(info.cfNameString);
                    }
                }
            }
            if name.is_empty() {
                let bytes: Vec<u8> = info.name.iter().map(|&c| c as u8).collect();
                name = c_text(&bytes);
            }
            // A custom unit's name is borrowed (left alone: releasing a
            // string we don't own would be worse than keeping one).
            let unit_text = if info.unit == UNIT_CUSTOM && !info.unitName.is_null() {
                // SAFETY: a live CFString.
                unsafe { string_of(info.unitName) }
            } else {
                super::unit_name(info.unit).to_string()
            };
            let group = if info.flags & FLAG_HAS_CLUMP != 0 {
                clumps.entry(info.clumpID).or_insert_with(|| clump_name(unit, info.clumpID)).clone()
            } else {
                String::new()
            };
            let (min, max, default) = (info.minValue as f64, info.maxValue as f64, info.defaultValue as f64);
            let strings = if info.unit == UNIT_INDEXED { value_strings(unit, pid) } else { Vec::new() };
            let (steps, is_enum, read_only) = classify(info.unit, info.flags, min, max);
            self.params.push(ParamInfo {
                id: pid,
                name: if name.is_empty() { format!("Parameter {}", i + 1) } else { name },
                unit: unit_text.clone(),
                group,
                min,
                max,
                default: if default.is_finite() { default.clamp(min.min(max), max.max(min)) } else { min },
                steps,
                is_enum,
                hidden: false,
                read_only,
                bypass: false,
            });
            self.extra.insert(pid, Extra { unit: info.unit, unit_text, flags: info.flags, strings });
        }
    }

    /// (Re)make the listener for the plugin's own parameter changes.
    fn make_listener(&mut self) {
        // SAFETY: our own listener, made on this (main) thread.
        unsafe {
            if !self.listener.is_null() {
                AUListenerDispose(self.listener);
                self.listener = null_mut();
            }
            if self.shared_raw.is_null() {
                return;
            }
            let mut l: AUEventListenerRef = null_mut();
            let st = AUEventListenerCreate(
                on_event,
                self.shared_raw as *mut c_void,
                CFRunLoopGetMain(),
                kCFRunLoopCommonModes,
                0.03,
                0.03,
                &mut l,
            );
            if st != noErr || l.is_null() {
                return;
            }
            for p in &self.params {
                let ev = AudioUnitEvent {
                    mEventType: kAudioUnitEvent_ParameterValueChange,
                    mArgument: AudioUnitEventArgument { mParameter: param_address(self.unit, p.id) },
                };
                AUEventListenerAddEventType(l, null_mut(), &ev);
            }
            self.listener = l;
        }
    }

    /// Tell the plugin's own editor (and anything else listening) that
    /// parameter `id` (or every one) changed. Our own listener is the
    /// sender, so it doesn't hear it.
    fn tell(&self, id: u32) {
        let p = param_address(self.unit, id);
        // SAFETY: a live unit and listener (or null, allowed).
        unsafe { AUParameterListenerNotify(self.listener, null_mut(), &p) };
    }

    /// After a preset or state load: every value may be new.
    fn reloaded(&mut self) {
        self.recent.clear();
        self.tell(kAUParameterListener_AnyParameter);
        self.changed.extend(self.params.iter().map(|p| p.id));
    }

    pub fn params(&self) -> &[ParamInfo] {
        &self.params
    }

    pub fn processor_in_use(&self) -> bool {
        self.ui.as_ref().is_some_and(UiEnds::alive)
    }

    /// Once the processor has gone: detach its input and set values that
    /// were on their way through it.
    fn settle(&mut self) {
        let Some(ui) = &mut self.ui else { return };
        while ui.from_proc.pop().is_ok() {}
        if ui.alive() {
            return;
        }
        self.ui = None;
        let none = AURenderCallbackStruct { inputProc: None, inputProcRefCon: null_mut() };
        // SAFETY: a live unit; nothing is rendering any more.
        unsafe {
            let _ = set_prop(self.unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, 0, &none);
            for c in self.recent.iter() {
                AudioUnitSetParameter(self.unit, c.id, kAudioUnitScope_Global, 0, c.value as f32, 0);
            }
        }
        self.recent.clear();
    }

    pub fn value(&mut self, id: u32) -> f64 {
        self.settle();
        if let Some(v) = self.recent.get(id) {
            return v;
        }
        let default = self.params.iter().find(|p| p.id == id).map_or(0.0, |p| p.default);
        let mut v = 0f32;
        // SAFETY: a live unit.
        let st = unsafe { AudioUnitGetParameter(self.unit, id, kAudioUnitScope_Global, 0, &mut v) };
        if st == noErr && v.is_finite() { v as f64 } else { default }
    }

    pub fn set_value(&mut self, id: u32, value: f64) {
        self.settle();
        match &mut self.ui {
            Some(ui) => {
                let _ = ui.to_proc.push(ParamChange { id, value });
                self.recent.set(id, value);
            }
            None => {
                // SAFETY: a live unit.
                unsafe { AudioUnitSetParameter(self.unit, id, kAudioUnitScope_Global, 0, value as f32, 0) };
            }
        }
        self.notify.push(id);
    }

    pub fn value_text(&mut self, id: u32, value: f64) -> Option<String> {
        let min = self.params.iter().find(|p| p.id == id)?.min;
        let e = self.extra.get(&id)?;
        if e.strings.is_empty() && e.flags & FLAG_VALUES_HAVE_STRINGS != 0 {
            let v = value as f32;
            let mut q = AudioUnitParameterStringFromValue { inParamID: id, inValue: &v, outString: null() };
            // SAFETY: a live unit; the string, if any, is ours to release.
            let st = unsafe {
                get_prop(self.unit, kAudioUnitProperty_ParameterStringFromValue, kAudioUnitScope_Global, 0, &mut q)
            };
            if st == noErr && !q.outString.is_null() {
                let s = Cf(q.outString);
                // SAFETY: a live CFString.
                let t = unsafe { string_of(s.0) };
                if !t.trim().is_empty() {
                    // A bare number gets the unit after it.
                    let t = t.trim().to_string();
                    return Some(if t.parse::<f64>().is_ok() && !e.unit_text.is_empty() {
                        format!("{t} {}", e.unit_text)
                    } else {
                        t
                    });
                }
            }
        }
        Some(fallback_text(value, min, e.unit, &e.unit_text, &e.strings))
    }

    pub fn text_to_value(&mut self, id: u32, text: &str) -> Option<f64> {
        let min = self.params.iter().find(|p| p.id == id)?.min;
        let e = self.extra.get(&id)?;
        if let Some(i) = e.strings.iter().position(|s| s.trim().eq_ignore_ascii_case(text.trim())) {
            return Some(min + i as f64);
        }
        if e.flags & FLAG_VALUES_HAVE_STRINGS != 0 {
            let s = cf_string(text.trim());
            let mut q = AudioUnitParameterValueFromString { inParamID: id, inString: s.0, outValue: 0.0 };
            // SAFETY: a live unit and string.
            let st = unsafe {
                get_prop(self.unit, kAudioUnitProperty_ParameterValueFromString, kAudioUnitScope_Global, 0, &mut q)
            };
            if st == noErr && q.outValue.is_finite() {
                return Some(q.outValue as f64);
            }
        }
        parse_text(text, min, e.unit, &e.unit_text, &e.strings)
    }

    pub fn latency(&mut self) -> usize {
        self.latency
    }

    pub fn tail(&mut self) -> TailLength {
        self.tail
    }

    /// The unit's ClassInfo (a dictionary), owned.
    fn class_info(&mut self) -> Result<Cf, Error> {
        self.settle();
        let mut plist: CFTypeRef = null();
        // SAFETY: a live unit; the property list is ours to release.
        let st = unsafe { get_prop(self.unit, kAudioUnitProperty_ClassInfo, kAudioUnitScope_Global, 0, &mut plist) };
        let plist = Cf(plist);
        if st != noErr || plist.is_null() {
            return Err(Error::NotSupported("This plugin can't save its settings.".into()));
        }
        Ok(plist)
    }

    fn set_class_info(&mut self, plist: &Cf) -> Result<(), Error> {
        self.settle();
        let p = plist.0;
        // SAFETY: a live unit and dictionary.
        let st = unsafe { set_prop(self.unit, kAudioUnitProperty_ClassInfo, kAudioUnitScope_Global, 0, &p) };
        if st != noErr {
            return Err(failed(format!("The plugin could not load those settings (error {st}).")));
        }
        self.reloaded();
        Ok(())
    }

    /// The unit's ClassInfo as a binary property list.
    pub fn save_state(&mut self) -> Result<Vec<u8>, Error> {
        let plist = self.class_info()?;
        plist_bytes(plist.0, kCFPropertyListBinaryFormat_v1_0)
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), Error> {
        let plist = plist_dict(data).ok_or_else(|| failed("Those settings aren't for an Audio Unit."))?;
        self.set_class_info(&plist)
    }

    /// The current settings as an `.aupreset` file named `name` (XML).
    pub fn aupreset_bytes(&mut self, name: &str) -> Result<Vec<u8>, Error> {
        let plist = self.class_info()?;
        // SAFETY: a live dictionary; the copy and strings are ours.
        unsafe {
            if CFGetTypeID(plist.0) != CFDictionaryGetTypeID() {
                return Err(failed("The plugin's settings are unreadable."));
            }
            let copy = Cf(CFDictionaryCreateMutableCopy(null(), 0, plist.0) as CFTypeRef);
            if copy.is_null() {
                return Err(failed("The plugin's settings are unreadable."));
            }
            let (k, v) = (cf_string("name"), cf_string(name));
            CFDictionarySetValue(copy.0 as CFMutableDictionaryRef, k.0, v.0);
            plist_bytes(copy.0, kCFPropertyListXMLFormat_v1_0)
        }
    }

    /// Load an `.aupreset` file's contents (checked to be for this unit).
    pub fn load_aupreset(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let plist = plist_dict(bytes).ok_or_else(|| failed("That isn't an Audio Unit preset file."))?;
        if !dict_is_for(plist.0, &self.id) {
            return Err(failed(format!("That preset isn't for {}.", self.name)));
        }
        self.set_class_info(&plist)
    }

    /// The unit's factory presets (owned array of `AUPreset*`).
    fn factory(&self) -> Option<Cf> {
        let mut arr: CFArrayRef = null();
        // SAFETY: a live unit; the array is ours to release.
        let st = unsafe { get_prop(self.unit, kAudioUnitProperty_FactoryPresets, kAudioUnitScope_Global, 0, &mut arr) };
        let arr = Cf(arr);
        (st == noErr && !arr.is_null()).then_some(arr)
    }

    /// (number, name pointer) of each factory preset in `arr`.
    fn factory_entries(arr: &Cf) -> Vec<(i32, CFStringRef)> {
        // SAFETY: an array of AUPreset pointers, alive with `arr`.
        unsafe {
            if CFGetTypeID(arr.0) != CFArrayGetTypeID() {
                return Vec::new();
            }
            (0..CFArrayGetCount(arr.0))
                .filter_map(|i| {
                    let p = CFArrayGetValueAtIndex(arr.0, i) as *const AUPreset;
                    (!p.is_null()).then(|| ((*p).presetNumber, (*p).presetName))
                })
                .collect()
        }
    }

    pub fn builtin_presets(&mut self) -> Vec<Preset> {
        let Some(arr) = self.factory() else { return Vec::new() };
        Self::factory_entries(&arr)
            .into_iter()
            .map(|(number, name)| {
                // SAFETY: a live CFString (or null) from the array.
                let n = unsafe { string_of(name) };
                Preset {
                    name: if n.trim().is_empty() { format!("Preset {}", number + 1) } else { n.trim().to_string() },
                    category: String::new(),
                    kind: PresetKind::Builtin(BuiltinPreset::Au { number }),
                }
            })
            .collect()
    }

    pub fn load_builtin(&mut self, b: &BuiltinPreset) -> Result<(), Error> {
        let BuiltinPreset::Au { number } = *b else {
            return Err(Error::NotSupported("That preset isn't an Audio Unit factory preset.".into()));
        };
        self.settle();
        let arr = self.factory();
        let name = arr
            .as_ref()
            .and_then(|a| Self::factory_entries(a).into_iter().find(|(n, _)| *n == number))
            .map_or(null(), |(_, s)| s);
        let preset = AUPreset { presetNumber: number, presetName: name };
        // SAFETY: a live unit; the name stays alive with `arr` until after.
        let st = unsafe {
            let st = set_prop(self.unit, kAudioUnitProperty_PresentPreset, kAudioUnitScope_Global, 0, &preset);
            if st == noErr {
                st
            } else {
                set_prop(self.unit, kAudioUnitProperty_CurrentPreset, kAudioUnitScope_Global, 0, &preset)
            }
        };
        drop(arr);
        if st != noErr {
            return Err(failed(format!("The plugin would not load that preset (error {st}).")));
        }
        self.reloaded();
        Ok(())
    }

    pub fn has_editor(&mut self) -> bool {
        cocoa::has_view(self.unit)
    }

    pub fn open_editor(&mut self, parent: ParentWindow) -> Result<(u32, u32), Error> {
        if let Some((_, size)) = &self.editor {
            return Ok(*size);
        }
        let ParentWindow::Cocoa(view) = parent else {
            return Err(Error::NotSupported("Audio Unit editors need a macOS window.".into()));
        };
        // SAFETY: a live unit; the caller keeps `view` alive until close_editor.
        let (v, size) = unsafe { cocoa::open(self.unit, view)? };
        self.editor = Some((v, size));
        Ok(size)
    }

    pub fn editor_size(&mut self) -> Option<(u32, u32)> {
        self.editor.as_ref().map(|(v, _)| cocoa::size(v))
    }

    pub fn close_editor(&mut self) {
        if let Some((v, _)) = self.editor.take() {
            cocoa::close(v);
        }
    }

    pub fn processor(&mut self, mode: ProcessMode) -> Result<AuProcessor, Error> {
        self.settle();
        if self.ui.is_some() {
            return Err(Error::InUse);
        }
        let offline = mode == ProcessMode::Offline;
        let unit = self.unit;
        // SAFETY: a live unit; nothing is rendering.
        unsafe {
            if self.offline != Some(offline) {
                let v = offline as u32;
                // Not every unit has it; rendering works either way.
                let _ = set_prop(unit, kAudioUnitProperty_OfflineRender, kAudioUnitScope_Global, 0, &v);
                self.offline = Some(offline);
            }
            AudioUnitReset(unit, kAudioUnitScope_Global, 0);
        }
        self.latency = secs_to_frames(seconds(unit, kAudioUnitProperty_Latency), self.cfg.rate);
        self.tail = tail_length(seconds(unit, kAudioUnitProperty_TailTime), self.cfg.rate);
        self.shared.latency_changed.store(false, Ordering::Release);
        let block = self.cfg.max_block;
        let mut input = Box::new(Input { bufs: vec![vec![0.0f32; block]; self.in_ch], frames: 0 });
        let cb = AURenderCallbackStruct {
            inputProc: Some(render_input),
            inputProcRefCon: &mut *input as *mut Input as *mut c_void,
        };
        // SAFETY: a live unit; `input` lives in the processor, which detaches
        // it (settle) before another is made.
        let st = unsafe { set_prop(unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, 0, &cb) };
        if st != noErr {
            return Err(failed(format!("The plugin would not take audio (error {st}).")));
        }
        let (ui, ends) = io::queues();
        let empty = AudioBuffer { mNumberChannels: 1, mDataByteSize: 0, mData: null_mut() };
        let proc = AuProcessor {
            unit,
            input,
            out_bufs: vec![vec![0.0f32; block]; self.out_ch],
            list: Box::new(AudioBufferList2 { mNumberBuffers: 0, mBuffers: [empty; 2] }),
            stamp: AudioTimeStamp { mFlags: kAudioTimeStampSampleTimeValid, ..Default::default() },
            router: Router::new(self.cfg.channels, self.latency),
            block,
            latency: self.latency,
            tail: self.tail,
            ends,
        };
        self.ui = Some(ui);
        Ok(proc)
    }

    pub fn poll(&mut self) -> PluginEvents {
        let mut ev = PluginEvents::default();
        self.settle();
        if self.shared.params_changed.swap(false, Ordering::AcqRel) {
            self.read_params();
            self.make_listener();
            ev.params_changed = true;
        }
        let theirs: Vec<u32> = std::mem::take(&mut *self.shared.changed.lock().unwrap_or_else(|e| e.into_inner()));
        for &id in &theirs {
            // The plugin's own value is the one to read now.
            self.recent.remove(id);
        }
        self.changed.extend(theirs);
        if self.shared.all.swap(false, Ordering::AcqRel) {
            self.recent.clear();
            self.changed.extend(self.params.iter().map(|p| p.id));
        }
        ev.restart = self.shared.latency_changed.swap(false, Ordering::AcqRel) && self.ui.is_some();
        let mut notify = std::mem::take(&mut self.notify);
        notify.sort_unstable();
        notify.dedup();
        for id in notify {
            self.tell(id);
        }
        if let Some((v, size)) = &mut self.editor {
            let now = cocoa::size(v);
            if now != *size {
                *size = now;
                ev.editor_resize = Some(now);
            }
        }
        self.changed.sort_unstable();
        self.changed.dedup();
        ev.changed = std::mem::take(&mut self.changed);
        ev
    }
}

impl Drop for AuPlugin {
    fn drop(&mut self) {
        self.close_editor();
        self.settle();
        if self.processor_in_use() {
            // Disposing of the unit under its processor would crash it:
            // leave the unit, its listeners and what they point at.
            return;
        }
        // SAFETY: our own unit and listeners; nothing is rendering.
        unsafe {
            if !self.listener.is_null() {
                AUListenerDispose(self.listener);
            }
            if !self.shared_raw.is_null() {
                for prop in WATCHED {
                    AudioUnitRemovePropertyListenerWithUserData(self.unit, prop, on_property, self.shared_raw as *mut c_void);
                }
            }
            if self.initialized {
                AudioUnitUninitialize(self.unit);
            }
            AudioComponentInstanceDispose(self.unit);
            if !self.shared_raw.is_null() {
                drop(Arc::from_raw(self.shared_raw));
            }
        }
    }
}

fn clump_name(unit: AudioUnit, clump: u32) -> String {
    // kAudioUnitParameterName_Full = -1.
    let mut q = AudioUnitParameterNameInfo { inID: clump, inDesiredLength: -1, outName: null() };
    // SAFETY: a live unit; the name is ours to release.
    let st = unsafe { get_prop(unit, kAudioUnitProperty_ParameterClumpName, kAudioUnitScope_Global, 0, &mut q) };
    let s = Cf(q.outName);
    // SAFETY: a live CFString or null.
    if st == noErr { unsafe { string_of(s.0) } } else { String::new() }
}

fn value_strings(unit: AudioUnit, id: u32) -> Vec<String> {
    let mut arr: CFArrayRef = null();
    // SAFETY: a live unit; the array is ours to release.
    let st = unsafe { get_prop(unit, kAudioUnitProperty_ParameterValueStrings, kAudioUnitScope_Global, id, &mut arr) };
    let arr = Cf(arr);
    if st != noErr || arr.is_null() {
        return Vec::new();
    }
    // SAFETY: a live array of CFStrings.
    unsafe {
        if CFGetTypeID(arr.0) != CFArrayGetTypeID() {
            return Vec::new();
        }
        (0..CFArrayGetCount(arr.0)).map(|i| string_of(CFArrayGetValueAtIndex(arr.0, i))).collect()
    }
}

// --- the processor (audio thread) --------------------------------------------

/// The input the unit pulls through its render callback: one buffer per
/// channel of its input, `frames` of them filled for the block being
/// rendered.
struct Input {
    bufs: Vec<Vec<f32>>,
    frames: usize,
}

unsafe extern "C" fn render_input(
    refcon: *mut c_void,
    _flags: *mut u32,
    _stamp: *const AudioTimeStamp,
    _bus: u32,
    frames: u32,
    data: *mut AudioBufferList,
) -> OSStatus {
    if refcon.is_null() || data.is_null() {
        return -50; // paramErr
    }
    // SAFETY: refcon is the processor's `Input`, only read here, inside its
    // own AudioUnitRender call; `data` holds `mNumberBuffers` buffers.
    unsafe {
        let input = &*(refcon as *const Input);
        let count = (*data).mNumberBuffers as usize;
        let first = std::ptr::addr_of_mut!((*data).mBuffers) as *mut AudioBuffer;
        let want = frames as usize;
        for i in 0..count {
            let b = &mut *first.add(i);
            let Some(src) = input.bufs.get(i).or(input.bufs.last()) else { continue };
            let have = input.frames.min(want).min(src.len());
            if b.mData.is_null() {
                // No buffer given: lend ours (read only, by convention).
                if have == want {
                    b.mData = src.as_ptr() as *mut c_void;
                    b.mDataByteSize = (want * 4) as u32;
                }
                continue;
            }
            let room = (b.mDataByteSize as usize / 4).min(want);
            let dst = b.mData as *mut f32;
            let n = have.min(room);
            std::ptr::copy_nonoverlapping(src.as_ptr(), dst, n);
            if room > n {
                std::ptr::write_bytes(dst.add(n), 0, room - n);
            }
        }
    }
    noErr
}

pub(crate) struct AuProcessor {
    unit: AudioUnit,
    /// Boxed: the render callback holds its address.
    input: Box<Input>,
    out_bufs: Vec<Vec<f32>>,
    list: Box<AudioBufferList2>,
    stamp: AudioTimeStamp,
    router: Router,
    block: usize,
    latency: usize,
    tail: TailLength,
    /// Last, so the UI side hears it's gone only once the rest has.
    ends: ProcEnds,
}

// SAFETY: the unit is rendered from one thread at a time (whichever holds
// the processor), which is all Audio Units ask; the other pointers are into
// this struct's own heap buffers.
unsafe impl Send for AuProcessor {}

impl AuProcessor {
    pub fn tail(&self) -> TailLength {
        self.tail
    }

    pub fn latency(&self) -> usize {
        self.latency
    }

    pub fn reset(&mut self) {
        // SAFETY: a live unit, on the processing thread.
        unsafe { AudioUnitReset(self.unit, kAudioUnitScope_Global, 0) };
        self.router.reset();
        self.stamp.mSampleTime = 0.0;
    }

    /// Audio Units have no processing state to leave.
    pub fn stop(&mut self) {}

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
        while let Ok(c) = self.ends.from_ui.pop() {
            // SAFETY: a live unit, on the processing thread.
            unsafe { AudioUnitSetParameter(self.unit, c.id, kAudioUnitScope_Global, 0, c.value as f32, 0) };
        }
        self.router.feed(bufs, off, n, &mut self.input.bufs);
        self.input.frames = n;
        let count = self.out_bufs.len().min(2);
        self.list.mNumberBuffers = count as u32;
        for (b, out) in self.list.mBuffers.iter_mut().zip(self.out_bufs.iter_mut()) {
            *b = AudioBuffer { mNumberChannels: 1, mDataByteSize: (n * 4) as u32, mData: out.as_mut_ptr() as *mut c_void };
        }
        let mut flags = 0u32;
        // SAFETY: every pointer is valid for the call; the render callback
        // reads `input`, which nothing else touches meanwhile.
        let st = unsafe {
            AudioUnitRender(
                self.unit,
                &mut flags,
                &self.stamp,
                0,
                n as u32,
                &mut *self.list as *mut AudioBufferList2 as *mut AudioBufferList,
            )
        };
        self.stamp.mSampleTime += n as f64;
        if st != noErr {
            // Left as it was, rather than passing on a half-written block.
            return;
        }
        for (b, out) in self.list.mBuffers.iter().zip(self.out_bufs.iter_mut()).take(count) {
            if flags & kAudioUnitRenderAction_OutputIsSilence != 0 {
                out[..n].fill(0.0);
            } else if b.mData.is_null() {
                return;
            } else if b.mData as *const f32 != out.as_ptr() {
                // The unit answered with a buffer of its own.
                let have = (b.mDataByteSize as usize / 4).min(n);
                // SAFETY: the unit's buffer holds `have` frames until its next render.
                unsafe { std::ptr::copy_nonoverlapping(b.mData as *const f32, out.as_mut_ptr(), have) };
                out[have..n].fill(0.0);
            }
        }
        self.router.take(&self.out_bufs, bufs, off, n);
    }
}
