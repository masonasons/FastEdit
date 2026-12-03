//! CLAP hosting, through clack-host.
//!
//! CLAP is a plain C ABI: a module exports `clap_entry`, and everything else
//! hangs off structures of function pointers. The host side of the contract
//! is a handful of callbacks; only what a plugin can reasonably expect is
//! implemented, and the rest are answered honestly with null, which the
//! specification allows and plugins are required to cope with.
//!
//! Parameters are events, and events arrive with audio: while a processor
//! exists they go through its queue into the next `process` call; when none
//! does (the plugin inactive), through `params.flush` on the main thread.

use std::ffi::{CStr, CString, c_ulong};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use clack_extensions::audio_ports::{AudioPortFlags, AudioPortInfoBuffer, PluginAudioPorts};
use clack_extensions::gui::{GuiApiType, GuiConfiguration, GuiSize, HostGui, HostGuiImpl, PluginGui, Window};
use clack_extensions::latency::{HostLatency, HostLatencyImpl, PluginLatency};
use clack_extensions::preset_discovery::preset_data::Location;
use clack_extensions::preset_discovery::{HostPresetLoad, HostPresetLoadImpl, PluginPresetLoad};
use clack_extensions::params::{
    HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamInfoBuffer, ParamInfoFlags,
    ParamRescanFlags, PluginParams,
};
use clack_extensions::render::{PluginRender, RenderMode};
use clack_extensions::state::{HostState, HostStateImpl, PluginState};
use clack_extensions::tail::{PluginTail, TailLength as ClapTail};
use clack_host::events::event_types::ParamValueEvent;
use clack_host::events::io::{OutputEventBuffer, TryPushError};
use clack_host::prelude::*;

use crate::clap_presets::{self, LOCATION_FILE, LOCATION_PLUGIN};
use crate::io::{self, ParamChange, ProcEnds, Recent, Router, UiEnds};
use crate::{Config, Error, Format, ParamInfo, ParentWindow, PluginDesc, PluginEvents, ProcessMode, TailLength, c_text, failed};

// --- modules ----------------------------------------------------------------

/// A loaded entry, kept for the life of the process.
struct Entry(PathBuf, PluginEntry);
// SAFETY: entries are only cloned out of this list (an Arc increment); every
// call into the plugin goes through a PluginInstance on its own thread.
unsafe impl Send for Entry {}

/// Modules are loaded once and never unloaded (FastRoute's rule): a plugin
/// that has spun up a worker thread, registered a window class or left a
/// static alive doesn't necessarily survive having its code unmapped, and
/// keeping it costs some address space until FastEdit exits. Holding the
/// entry here means `deinit` never runs and the library stays mapped.
static ENTRIES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

/// Let every loaded module shut down (`clap_entry::deinit`), at exit.
pub(crate) fn shutdown() {
    let list = std::mem::take(&mut *ENTRIES.lock().unwrap_or_else(|e| e.into_inner()));
    drop(list);
}

fn host_info() -> Result<HostInfo, Error> {
    HostInfo::new("FastEdit", "FastEdit", "https://github.com/", env!("CARGO_PKG_VERSION"))
        .map_err(|_| failed("Bad host information."))
}

fn entry_for(path: &Path) -> Result<PluginEntry, Error> {
    let mut list = ENTRIES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = list.iter().find(|e| e.0 == path) {
        return Ok(e.1.clone());
    }
    // SAFETY: loading a plugin runs its code; that's what hosting is.
    let entry = unsafe { PluginEntry::load(path) }
        .map_err(|e| failed(format!("{} could not be loaded as a CLAP plugin: {e}.", path.display())))?;
    list.push(Entry(path.to_path_buf(), entry.clone()));
    Ok(entry)
}

/// Whether a descriptor is something FastEdit can use as an effect: it has
/// to take audio in and give audio back. Returns `None` for instruments and
/// note effects (left out), otherwise whether it says it's an audio effect.
/// A plugin that declares nothing useful gets the benefit of the doubt: the
/// feature list is advisory and some plugins fill it in poorly.
pub(crate) fn effect_kind(features: &[String]) -> Option<bool> {
    let has = |f: &str| features.iter().any(|x| x == f);
    let effect = has("audio-effect");
    let instrument = has("instrument") || has("note-effect");
    if instrument && !effect { None } else { Some(effect) }
}

/// Everything in one `.clap` module.
pub(crate) fn scan(path: &Path) -> Result<Vec<PluginDesc>, Error> {
    let entry = entry_for(path)?;
    let factory = entry
        .get_plugin_factory()
        .ok_or_else(|| failed(format!("{} has no CLAP plugin factory.", path.display())))?;
    let text = |s: Option<&std::ffi::CStr>| s.map(|s| s.to_string_lossy().trim().to_string()).unwrap_or_default();
    let mut out = Vec::new();
    for d in factory.plugin_descriptors() {
        let id = text(d.id());
        if id.is_empty() {
            continue;
        }
        let features: Vec<String> = d.features().map(|f| f.to_string_lossy().into_owned()).collect();
        let Some(is_effect) = effect_kind(&features) else { continue };
        let name = text(d.name());
        out.push(PluginDesc {
            format: Format::Clap,
            name: if name.is_empty() { id.clone() } else { name },
            id,
            vendor: text(d.vendor()),
            version: text(d.version()),
            path: path.to_path_buf(),
            is_effect,
            features,
        });
    }
    Ok(out)
}

// --- the host side of the contract -----------------------------------------

/// What the plugin asked for from any thread, picked up by `poll`.
#[derive(Default)]
struct Flags {
    callback: AtomicBool,
    restart: AtomicBool,
    flush: AtomicBool,
    rescan_info: AtomicBool,
    rescan_values: AtomicBool,
    /// `latency.changed`: normal during activation (cleared then, since the
    /// latency is read straight after); a restart request any other time.
    latency: AtomicBool,
    /// Width << 32 | height, plus one, of a pending editor resize (0 = none).
    resize: AtomicU64,
    /// What the plugin said went wrong loading a preset
    /// (`preset_load.on_error`), while one is being loaded.
    preset_error: Mutex<Option<String>>,
}

struct FeHost;

impl HostHandlers for FeHost {
    type Shared<'a> = FeShared;
    type MainThread<'a> = FeMain;
    type AudioProcessor<'a> = ();

    fn declare_extensions(builder: &mut HostExtensions<Self>, _shared: &Self::Shared<'_>) {
        builder
            .register::<HostParams>()
            .register::<HostLatency>()
            .register::<HostState>()
            .register::<HostGui>()
            .register::<HostPresetLoad>();
    }
}

struct FeShared {
    flags: Arc<Flags>,
}

impl<'a> SharedHandler<'a> for FeShared {
    fn request_restart(&self) {
        self.flags.restart.store(true, Ordering::Release);
    }
    fn request_process(&self) {
        // FastEdit decides when to process (playback, rendering).
    }
    fn request_callback(&self) {
        self.flags.callback.store(true, Ordering::Release);
    }
}

impl HostParamsImplShared for FeShared {
    fn request_flush(&self) {
        self.flags.flush.store(true, Ordering::Release);
    }
}

impl HostGuiImpl for FeShared {
    fn resize_hints_changed(&self) {}
    fn request_resize(&self, size: GuiSize) -> Result<(), HostError> {
        let packed = ((size.width as u64) << 32 | size.height as u64).wrapping_add(1);
        self.flags.resize.store(packed, Ordering::Release);
        Ok(())
    }
    fn request_show(&self) -> Result<(), HostError> {
        Ok(())
    }
    fn request_hide(&self) -> Result<(), HostError> {
        Ok(())
    }
    fn closed(&self, _was_destroyed: bool) {}
}

struct FeMain {
    flags: Arc<Flags>,
}

impl<'a> MainThreadHandler<'a> for FeMain {}

impl HostParamsImplMainThread for FeMain {
    fn rescan(&self, flags: ParamRescanFlags) {
        if flags.intersects(ParamRescanFlags::INFO | ParamRescanFlags::TEXT | ParamRescanFlags::ALL) {
            self.flags.rescan_info.store(true, Ordering::Release);
        }
        if flags.intersects(ParamRescanFlags::VALUES | ParamRescanFlags::ALL) {
            self.flags.rescan_values.store(true, Ordering::Release);
        }
    }
    fn clear(&self, _param_id: ClapId, _flags: ParamClearFlags) {}
}

impl HostLatencyImpl for FeMain {
    fn changed(&self) {
        // Allowed while activating or after a restart request; either way a
        // new processor picks the new value up.
        self.flags.latency.store(true, Ordering::Release);
    }
}

impl HostStateImpl for FeMain {
    fn mark_dirty(&self) {}
}

impl HostPresetLoadImpl for FeMain {
    fn on_error(&self, _location: Location, _load_key: Option<&CStr>, os_error: i32, message: Option<&CStr>) {
        let text = match message.map(|m| m.to_string_lossy().trim().to_string()).filter(|m| !m.is_empty()) {
            Some(m) => m,
            None if os_error != 0 => std::io::Error::from_raw_os_error(os_error).to_string(),
            None => "it gave no reason".to_string(),
        };
        let mut e = self.flags.preset_error.lock().unwrap_or_else(|e| e.into_inner());
        e.get_or_insert(text);
    }

    fn loaded(&self, _location: Location, _load_key: Option<&CStr>) {
        // Every value is re-read after a load anyway.
    }
}

/// The plugin's output parameter events, sent on to the UI side.
struct ToUi<'a>(&'a mut rtrb::Producer<ParamChange>);

impl OutputEventBuffer for ToUi<'_> {
    fn try_push(&mut self, event: &UnknownEvent) -> Result<(), TryPushError> {
        if let Some(e) = event.as_event::<ParamValueEvent>()
            && let Some(id) = e.param_id()
        {
            let _ = self.0.push(ParamChange { id: id.get(), value: e.value() });
        }
        // Gestures and anything else are accepted and dropped.
        Ok(())
    }
}

/// The same, on the main thread (flush while inactive).
struct Collect<'a>(&'a mut Vec<ParamChange>);

impl OutputEventBuffer for Collect<'_> {
    fn try_push(&mut self, event: &UnknownEvent) -> Result<(), TryPushError> {
        if let Some(e) = event.as_event::<ParamValueEvent>()
            && let Some(id) = e.param_id()
        {
            self.0.push(ParamChange { id: id.get(), value: e.value() });
        }
        Ok(())
    }
}

fn event(c: ParamChange) -> Option<ParamValueEvent> {
    // No cookie: the specification lets the host send none, and one kept
    // across a parameter rescan would point at freed memory.
    Some(ParamValueEvent::new(0, ClapId::from_raw(c.id)?, Pckn::match_all(), c.value))
}

// --- the plugin (main thread) ----------------------------------------------

#[derive(Clone, Copy, Default)]
struct Exts {
    params: Option<PluginParams>,
    state: Option<PluginState>,
    latency: Option<PluginLatency>,
    tail: Option<PluginTail>,
    gui: Option<PluginGui>,
    ports: Option<PluginAudioPorts>,
    render: Option<PluginRender>,
    preset_load: Option<PluginPresetLoad>,
}

/// Channel counts of every audio port, and which is the main one.
#[derive(Clone, Debug)]
struct Ports {
    inputs: Vec<usize>,
    outputs: Vec<usize>,
    main_in: Option<usize>,
    main_out: Option<usize>,
}

pub(crate) struct ClapPlugin {
    instance: PluginInstance<FeHost>,
    /// The module and plugin id (for preset discovery).
    path: PathBuf,
    id: String,
    flags: Arc<Flags>,
    cfg: Config,
    ext: Exts,
    params: Vec<ParamInfo>,
    ports: Ports,
    /// The live processor's queues, while it exists.
    ui: Option<UiEnds>,
    recent: Recent,
    /// Parameters the plugin changed itself, for the next `poll`.
    changed: Vec<u32>,
    latency: usize,
    tail: TailLength,
    editor_open: bool,
}

impl ClapPlugin {
    pub fn load(desc: &PluginDesc, cfg: Config) -> Result<Self, Error> {
        let entry = entry_for(&desc.path)?;
        let host = host_info()?;
        let id = CString::new(desc.id.as_str()).map_err(|_| failed(format!("{} has a bad plugin id.", desc.name)))?;
        let flags = Arc::new(Flags::default());
        let (f1, f2) = (flags.clone(), flags.clone());
        let instance = PluginInstance::<FeHost>::new(
            move |_| FeShared { flags: f1 },
            move |_| FeMain { flags: f2 },
            &entry,
            &id,
            &host,
        )
        .map_err(|e| match e {
            PluginInstanceError::PluginNotFound => failed(format!(
                "{} is not in {} any more. Scan the plugin folders again.",
                desc.name,
                desc.path.display()
            )),
            _ => failed(format!("{} refused to initialise: {e}.", desc.name)),
        })?;
        let mut p = ClapPlugin {
            instance,
            path: desc.path.clone(),
            id: desc.id.clone(),
            flags,
            cfg,
            ext: Exts::default(),
            params: Vec::new(),
            ports: Ports { inputs: vec![2], outputs: vec![2], main_in: Some(0), main_out: Some(0) },
            ui: None,
            recent: Recent::default(),
            changed: Vec::new(),
            latency: 0,
            tail: TailLength::Frames(0),
            editor_open: false,
        };
        {
            let h = p.instance.plugin_handle();
            p.ext = Exts {
                params: h.get_extension(),
                state: h.get_extension(),
                latency: h.get_extension(),
                tail: h.get_extension(),
                gui: h.get_extension(),
                ports: h.get_extension(),
                render: h.get_extension(),
                preset_load: h.get_extension(),
            };
        }
        p.read_ports();
        p.read_params();
        Ok(p)
    }

    fn read_ports(&mut self) {
        let Some(ext) = self.ext.ports else { return };
        let h = self.instance.plugin_handle();
        let mut buf = AudioPortInfoBuffer::new();
        let mut read = |is_input: bool| {
            let mut chans = Vec::new();
            let mut main = None;
            for i in 0..ext.count(&h, is_input) {
                match ext.get(&h, i, is_input, &mut buf) {
                    Some(info) => {
                        if main.is_none() && info.flags.contains(AudioPortFlags::IS_MAIN) {
                            main = Some(chans.len());
                        }
                        chans.push(info.channel_count as usize);
                    }
                    None => chans.push(0),
                }
            }
            if main.is_none() && !chans.is_empty() {
                main = Some(0);
            }
            (chans, main)
        };
        let (inputs, main_in) = read(true);
        let (outputs, main_out) = read(false);
        self.ports = Ports { inputs, outputs, main_in, main_out };
    }

    fn read_params(&mut self) {
        self.params.clear();
        let Some(ext) = self.ext.params else { return };
        let h = self.instance.plugin_handle();
        let mut buf = ParamInfoBuffer::new();
        for i in 0..ext.count(&h) {
            let Some(info) = ext.get_info(&h, i, &mut buf) else { continue };
            let f = info.flags;
            let stepped = f.contains(ParamInfoFlags::IS_STEPPED);
            let span = info.max_value - info.min_value;
            let name = c_text(info.name);
            self.params.push(ParamInfo {
                id: info.id.get(),
                name: if name.is_empty() { format!("Parameter {}", i + 1) } else { name },
                unit: String::new(),
                group: c_text(info.module),
                min: info.min_value,
                max: info.max_value,
                default: info.default_value,
                steps: if stepped && span.is_finite() && span > 0.0 { span.round().min(1e6) as u32 } else { 0 },
                is_enum: f.contains(ParamInfoFlags::IS_ENUM),
                hidden: f.contains(ParamInfoFlags::IS_HIDDEN),
                read_only: f.contains(ParamInfoFlags::IS_READONLY),
                bypass: f.contains(ParamInfoFlags::IS_BYPASS),
            });
        }
    }

    pub fn params(&self) -> &[ParamInfo] {
        &self.params
    }

    pub fn processor_in_use(&self) -> bool {
        self.ui.as_ref().is_some_and(UiEnds::alive)
    }

    /// Once the processor has gone: pick up what it sent, deactivate, and
    /// deliver (by flush) any values it may never have processed.
    fn settle(&mut self) {
        let Some(ui) = &mut self.ui else { return };
        while let Ok(c) = ui.from_proc.pop() {
            // The plugin said it: its own value is the one to read (and
            // nothing of ours for it needs delivering).
            self.recent.remove(c.id);
            self.changed.push(c.id);
        }
        if ui.alive() {
            return;
        }
        if self.instance.is_active() && self.instance.try_deactivate().is_err() {
            // Its last reference is still being dropped; try again later.
            return;
        }
        self.ui = None;
        let values: Vec<ParamChange> = self.recent.iter().collect();
        self.recent.clear();
        self.flush(&values);
    }

    /// Deliver `changes` on the main thread (only while inactive).
    fn flush(&mut self, changes: &[ParamChange]) {
        let Some(ext) = self.ext.params else { return };
        let events: Vec<ParamValueEvent> = changes.iter().filter_map(|&c| event(c)).collect();
        let mut back = Vec::new();
        if let Some(mut h) = self.instance.inactive_plugin_handle() {
            let input = InputEvents::from_buffer(&events);
            let mut sink = Collect(&mut back);
            let mut output = OutputEvents::from_buffer(&mut sink);
            ext.flush(&mut h, &input, &mut output);
        }
        self.changed.extend(back.iter().map(|c| c.id));
    }

    pub fn value(&mut self, id: u32) -> f64 {
        self.settle();
        if let Some(v) = self.recent.get(id) {
            return v;
        }
        let default = self.params.iter().find(|p| p.id == id).map_or(0.0, |p| p.default);
        let (Some(ext), Some(cid)) = (self.ext.params, ClapId::from_raw(id)) else { return default };
        ext.get_value(&self.instance.plugin_handle(), cid).unwrap_or(default)
    }

    pub fn set_value(&mut self, id: u32, value: f64) {
        self.settle();
        let change = ParamChange { id, value };
        match &mut self.ui {
            Some(ui) => {
                let _ = ui.to_proc.push(change);
                self.recent.set(id, value);
            }
            None => self.flush(&[change]),
        }
    }

    pub fn value_text(&mut self, id: u32, value: f64) -> Option<String> {
        let ext = self.ext.params?;
        let cid = ClapId::from_raw(id)?;
        let mut buf = [0u8; 256];
        let text = ext.value_to_text(&self.instance.plugin_handle(), cid, value, &mut buf).ok()?;
        let s = String::from_utf8_lossy(text).trim().to_string();
        (!s.is_empty()).then_some(s)
    }

    pub fn text_to_value(&mut self, id: u32, text: &str) -> Option<f64> {
        let ext = self.ext.params?;
        let cid = ClapId::from_raw(id)?;
        let text = CString::new(text.trim()).ok()?;
        ext.text_to_value(&self.instance.plugin_handle(), cid, &text).filter(|v| v.is_finite())
    }

    pub fn latency(&mut self) -> usize {
        self.latency
    }

    pub fn tail(&mut self) -> TailLength {
        self.tail
    }

    pub fn save_state(&mut self) -> Result<Vec<u8>, Error> {
        self.settle();
        let ext = self.ext.state.ok_or_else(|| Error::NotSupported("This plugin can't save its settings.".into()))?;
        let mut out = Vec::new();
        ext.save(&self.instance.plugin_handle(), &mut out)
            .map_err(|_| failed("The plugin could not save its settings."))?;
        // Host-set values on their way through a processor are part of it.
        Ok(out)
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), Error> {
        self.settle();
        let ext = self.ext.state.ok_or_else(|| Error::NotSupported("This plugin can't load settings.".into()))?;
        let mut r = data;
        ext.load(&self.instance.plugin_handle(), &mut r)
            .map_err(|_| failed("The plugin could not load those settings."))?;
        self.recent.clear();
        Ok(())
    }

    pub fn has_editor(&mut self) -> bool {
        self.ext.gui.is_some()
    }

    pub fn open_editor(&mut self, parent: ParentWindow) -> Result<(u32, u32), Error> {
        let gui = self.ext.gui.ok_or_else(|| Error::NotSupported("This plugin has no editor.".into()))?;
        if self.editor_open {
            return Ok(self.editor_size().unwrap_or((640, 400)));
        }
        let (api, window) = match parent {
            ParentWindow::Win32(hwnd) => (GuiApiType::WIN32, Window::from_generic_ptr(GuiApiType::WIN32, hwnd)),
            ParentWindow::Cocoa(view) => (GuiApiType::COCOA, Window::from_generic_ptr(GuiApiType::COCOA, view)),
            ParentWindow::X11(id) => (GuiApiType::X11, Window::from_x11_handle(id as c_ulong)),
        };
        let config = GuiConfiguration { api_type: api, is_floating: false };
        let h = self.instance.plugin_handle();
        if !gui.is_api_supported(&h, config) {
            return Err(Error::NotSupported("This plugin's editor can't be shown in a FastEdit window.".into()));
        }
        gui.create(&h, config).map_err(|_| failed("The plugin's editor would not open."))?;
        if api == GuiApiType::WIN32 {
            // FastRoute's choice: physical pixels at 1:1.
            let _ = gui.set_scale(&h, 1.0);
        }
        let size = gui.get_size(&h).map_or((640, 400), |s| (s.width, s.height));
        // SAFETY: the caller keeps the parent window alive until close_editor.
        if unsafe { gui.set_parent(&h, window) }.is_err() {
            gui.destroy(&h);
            return Err(failed("The plugin's editor would not attach to its window."));
        }
        let _ = gui.show(&h);
        self.editor_open = true;
        Ok(size)
    }

    pub fn editor_size(&mut self) -> Option<(u32, u32)> {
        if !self.editor_open {
            return None;
        }
        let gui = self.ext.gui?;
        gui.get_size(&self.instance.plugin_handle()).map(|s| (s.width, s.height))
    }

    pub fn close_editor(&mut self) {
        if !self.editor_open {
            return;
        }
        if let Some(gui) = self.ext.gui {
            let h = self.instance.plugin_handle();
            let _ = gui.hide(&h);
            gui.destroy(&h);
        }
        self.editor_open = false;
    }

    pub fn processor(&mut self, mode: ProcessMode) -> Result<ClapProcessor, Error> {
        self.settle();
        if self.ui.is_some() {
            return Err(Error::InUse);
        }
        if let Some(render) = self.ext.render {
            let m = match mode {
                ProcessMode::Realtime => RenderMode::Realtime,
                ProcessMode::Offline => RenderMode::Offline,
            };
            let _ = render.set(&self.instance.plugin_handle(), m);
        }
        let config = PluginAudioConfiguration {
            sample_rate: self.cfg.rate,
            min_frames_count: 1,
            max_frames_count: self.cfg.max_block as u32,
        };
        let mut stopped = self.instance.activate(|_, _| (), config).map_err(|_| {
            failed(format!("The plugin would not run at {} Hz.", self.cfg.rate))
        })?;
        self.latency = match self.ext.latency {
            Some(l) => l.get(&self.instance.plugin_handle()) as usize,
            None => 0,
        };
        self.flags.latency.store(false, Ordering::Release);
        // An audio-thread call; nothing is processing yet, so this thread
        // is the audio thread for now.
        self.tail = match self.ext.tail.map(|t| t.get(&stopped.plugin_handle())) {
            None => TailLength::Frames(0),
            Some(ClapTail::Finite(n)) => TailLength::Frames(n as usize),
            Some(ClapTail::Infinite) => TailLength::Infinite,
        };
        let (ui, ends) = io::queues();
        let p = &self.ports;
        let block = self.cfg.max_block;
        let alloc = |chans: &[usize]| -> Vec<Vec<Vec<f32>>> {
            chans.iter().map(|&c| vec![vec![0.0f32; block]; c]).collect()
        };
        let total = |chans: &[usize]| chans.iter().sum::<usize>();
        let proc = ClapProcessor {
            proc: PluginAudioProcessor::from(stopped),
            in_ports: AudioPorts::with_capacity(total(&p.inputs), p.inputs.len()),
            out_ports: AudioPorts::with_capacity(total(&p.outputs), p.outputs.len()),
            in_bufs: alloc(&p.inputs),
            out_bufs: alloc(&p.outputs),
            main_in: p.main_in,
            main_out: p.main_out,
            events: Vec::with_capacity(256),
            router: Router::new(self.cfg.channels, self.latency),
            block,
            latency: self.latency,
            tail: self.tail,
            steady: 0,
            broken: false,
            ends,
        };
        self.ui = Some(ui);
        Ok(proc)
    }

    /// The plugin's own presets, from its module's preset discovery
    /// providers (see `clap_presets`). Only offered when the plugin can
    /// load them (`preset-load`). Bounded: a huge library gives the first
    /// few thousand.
    pub fn builtin_presets(&mut self) -> Vec<crate::Preset> {
        if self.ext.preset_load.is_none() {
            return Vec::new();
        }
        let (Ok(entry), Ok(host)) = (entry_for(&self.path), host_info()) else { return Vec::new() };
        let sole = entry.get_plugin_factory().is_some_and(|f| f.plugin_descriptors().count() == 1);
        clap_presets::discover(&entry, &host, &self.id, sole, clap_presets::Limits::default())
    }

    /// `preset_load.from_location`, on the main thread. A failure the
    /// plugin reports through `on_error` counts even if it then says it
    /// succeeded. Every parameter is reported changed by the next `poll`.
    pub fn load_builtin(&mut self, b: &crate::BuiltinPreset) -> Result<(), Error> {
        let crate::BuiltinPreset::Clap { location_kind, location, load_key } = b else {
            return Err(Error::NotSupported("That preset isn't a CLAP preset.".into()));
        };
        let ext = self
            .ext
            .preset_load
            .ok_or_else(|| Error::NotSupported("This plugin can't load its own presets.".into()))?;
        self.settle();
        let c = |s: &Option<String>| {
            s.as_deref().map(CString::new).transpose().map_err(|_| failed("That preset has a bad name."))
        };
        let (path, key) = (c(location)?, c(load_key)?);
        let location = match (*location_kind, &path) {
            (LOCATION_PLUGIN, _) => Location::Plugin,
            (LOCATION_FILE, Some(p)) => Location::File { path: p.as_c_str() },
            _ => return Err(failed("That preset's location is unknown.")),
        };
        let flags = self.flags.clone();
        let lock = || flags.preset_error.lock().unwrap_or_else(|e| e.into_inner());
        *lock() = None;
        let r = ext.load_from_location(&self.instance.plugin_handle(), location, key.as_deref());
        let said = lock().take();
        match (r, said) {
            (Ok(()), None) => {}
            (_, Some(why)) => return Err(failed(format!("The plugin could not load that preset: {why}."))),
            (Err(_), None) => return Err(failed("The plugin could not load that preset.")),
        }
        self.recent.clear();
        self.changed.extend(self.params.iter().map(|p| p.id));
        Ok(())
    }

    pub fn poll(&mut self) -> PluginEvents {
        let mut ev = PluginEvents::default();
        if self.flags.callback.swap(false, Ordering::AcqRel) {
            self.instance.call_on_main_thread_callback();
        }
        self.settle();
        if self.flags.flush.swap(false, Ordering::AcqRel) && self.ui.is_none() {
            // The plugin has something to say: an empty flush lets it.
            self.flush(&[]);
        }
        if self.flags.rescan_info.swap(false, Ordering::AcqRel) {
            self.read_params();
            ev.params_changed = true;
        }
        if self.flags.rescan_values.swap(false, Ordering::AcqRel) {
            self.recent.clear();
            self.changed.extend(self.params.iter().map(|p| p.id));
        }
        // A latency change matters only to a processor already out; the
        // next one reads it afresh.
        let latency = self.flags.latency.swap(false, Ordering::AcqRel) && self.ui.is_some();
        ev.restart = self.flags.restart.swap(false, Ordering::AcqRel) || latency;
        let r = self.flags.resize.swap(0, Ordering::AcqRel);
        if r != 0 {
            let r = r.wrapping_sub(1);
            ev.editor_resize = Some(((r >> 32) as u32, r as u32));
        }
        self.changed.sort_unstable();
        self.changed.dedup();
        ev.changed = std::mem::take(&mut self.changed);
        ev
    }
}

impl Drop for ClapPlugin {
    fn drop(&mut self) {
        self.close_editor();
        self.settle();
        // If the processor still exists, clack leaks the instance rather
        // than destroy it under the processor.
    }
}

// --- the processor (audio thread) ------------------------------------------

pub(crate) struct ClapProcessor {
    /// First, so it's dropped (letting go of the instance) before `ends`
    /// tells the UI side it's gone.
    proc: PluginAudioProcessor<FeHost>,
    in_ports: AudioPorts,
    out_ports: AudioPorts,
    /// Per port, per channel, `block` frames.
    in_bufs: Vec<Vec<Vec<f32>>>,
    out_bufs: Vec<Vec<Vec<f32>>>,
    main_in: Option<usize>,
    main_out: Option<usize>,
    /// Parameter events for one block; never grows past its capacity.
    events: Vec<ParamValueEvent>,
    router: Router,
    block: usize,
    latency: usize,
    tail: TailLength,
    steady: u64,
    /// Processing could not start: pass audio through.
    broken: bool,
    ends: ProcEnds,
}

// SAFETY: the raw pointers inside AudioPorts only ever point into this
// struct's own buffers and are rewritten before every process call; the
// clack processor itself is Send. Used from one thread at a time.
unsafe impl Send for ClapProcessor {}

impl ClapProcessor {
    pub fn tail(&self) -> TailLength {
        self.tail
    }

    pub fn latency(&self) -> usize {
        self.latency
    }

    pub fn reset(&mut self) {
        self.proc.reset();
        self.router.reset();
    }

    pub fn stop(&mut self) {
        if self.proc.is_started() {
            self.proc.ensure_processing_stopped();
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
        if self.broken {
            return;
        }
        self.events.clear();
        while self.events.len() < self.events.capacity() {
            let Ok(c) = self.ends.from_ui.pop() else { break };
            if let Some(e) = event(c) {
                self.events.push(e);
            }
        }
        for (i, port) in self.in_bufs.iter_mut().enumerate() {
            if Some(i) == self.main_in {
                self.router.feed(bufs, off, n, port);
            } else {
                for c in port.iter_mut() {
                    c[..n].fill(0.0);
                }
            }
        }
        let started = match self.proc.ensure_processing_started() {
            Ok(s) => s,
            Err(_) => {
                self.broken = true;
                return;
            }
        };
        let input = self.in_ports.with_input_buffers(self.in_bufs.iter_mut().map(|port| AudioPortBuffer {
            latency: 0,
            channels: AudioPortBufferType::f32_input_only(port.iter_mut().map(|c| InputChannel::variable(&mut c[..n]))),
        }));
        let mut output = self.out_ports.with_output_buffers(self.out_bufs.iter_mut().map(|port| AudioPortBuffer {
            latency: 0,
            channels: AudioPortBufferType::f32_output_only(port.iter_mut().map(|c| &mut c[..n])),
        }));
        let ev_in = InputEvents::from_buffer(&self.events);
        let mut sink = ToUi(&mut self.ends.to_ui);
        let mut ev_out = OutputEvents::from_buffer(&mut sink);
        let ok = started.process(&input, &mut output, &ev_in, &mut ev_out, Some(self.steady), None).is_ok();
        self.steady += n as u64;
        // On an error the audio is left as it was rather than passing on
        // whatever the plugin left in the buffer.
        if ok && let Some(mo) = self.main_out {
            self.router.take(&self.out_bufs[mo], bufs, off, n);
        }
    }
}

impl Drop for ClapProcessor {
    fn drop(&mut self) {
        // Normally already stopped on the audio thread (Processor::stop);
        // if not, no one is processing any more, so do it here.
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruments_are_left_out() {
        let f = |v: &[&str]| effect_kind(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(f(&["audio-effect", "stereo"]), Some(true));
        assert_eq!(f(&["instrument", "synthesizer"]), None);
        assert_eq!(f(&["note-effect"]), None);
        assert_eq!(f(&["instrument", "audio-effect"]), Some(true));
        assert_eq!(f(&[]), Some(false));
    }
}
