//! Hosting CLAP and VST3 effect plugins, and Audio Units on macOS.
//!
//! All formats are reduced to the same few questions (FastRoute's design):
//! what is in this folder ([`scan`]), what parameters does this one have
//! ([`Plugin`]), and process this buffer ([`PluginProcessor`]). Plugins are
//! other people's code running inside FastEdit, so every call into one is
//! treated as able to fail: errors come back as [`Error`] with a sentence a
//! screen reader can speak, never a panic.
//!
//! # Threads
//!
//! - [`Plugin`] lives on the UI thread and is neither `Send` nor `Sync`
//!   (CLAP's main-thread rule; VST3's UI thread). Load it, read and set
//!   parameters, save and load state, show the editor, and call
//!   [`Plugin::poll`] regularly (every 40 ms or so) from there.
//! - [`Plugin::processor`] activates the plugin and returns a
//!   [`PluginProcessor`]: `Send`, realtime-safe, a
//!   [`fastedit_dsp::Processor`]. Hand it to the engine for preview or to a
//!   worker thread for [`fastedit_dsp::apply_processor`]. There is one at a
//!   time per plugin; [`Plugin::processor`] fails with [`Error::InUse`]
//!   while the last one still exists.
//! - Parameter changes made on the UI side ([`Plugin::set_value`]) reach a
//!   live processor through a lock-free queue and are applied at the start
//!   of its next block.
//! - The processor starts processing on its first block and stops in
//!   [`Processor::stop`](fastedit_dsp::Processor::stop), both on the thread
//!   that processes (the engine calls `stop` before retiring a preview
//!   processor; `apply_processor` calls it at the end). Dropping it anywhere
//!   is then fine: it holds nothing that needs the UI thread. The [`Plugin`]
//!   notices it's gone and deactivates the plugin on the UI thread the next
//!   time it's used. Drop every processor before its [`Plugin`] (let the
//!   engine's garbage queue hand it back first); a plugin dropped while its
//!   processor is still out is leaked rather than destroyed under it.
//!
//! # Values
//!
//! Parameter values are in each format's own terms: CLAP's and Audio
//! Units' plain values (the plugin's natural units, between
//! [`ParamInfo::min`] and [`ParamInfo::max`]); VST3's normalised 0–1.
//! Either way
//! [`Plugin::value_text`] gives the plugin's own text for a value ("-6.0
//! dB", "Low pass"), and that's what should be shown and spoken.

mod au;
mod clap;
mod clap_presets;
mod io;
mod presets;
mod scan;
mod vst3;

use std::ffi::c_void;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use fastedit_dsp::Processor;
use serde::{Deserialize, Serialize};

pub use scan::{
    AU_FOLDER, CacheEntry, SCAN_ARG, ScanCache, ScanReport, default_folders, find_modules, load_cache, save_cache,
    scan, scan_child_main, scan_in_child, scan_one, scan_with_command,
};
pub use presets::{
    BuiltinPreset, FePlugin, Preset, PresetKind, VstPreset, canonical_cid, file_name_safe, read_feplugin, read_vstpreset,
    vst3_preset_folders, write_feplugin, write_vstpreset,
};
pub use vst3::module::vst3_binary;

/// Plugin format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Format {
    Clap,
    Vst3,
    /// Audio Unit (macOS).
    Au,
}

impl Format {
    /// "CLAP" / "VST3" / "AU".
    pub fn name(self) -> &'static str {
        match self {
            Format::Clap => "CLAP",
            Format::Vst3 => "VST3",
            Format::Au => "AU",
        }
    }
}

/// One plugin, as found by a scan. `path` and `id` together identify it: a
/// module can hold several plugins, and the index is not stable across
/// versions of the module the way the identifier is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginDesc {
    pub format: Format,
    /// CLAP plugin id ("com.vendor.reverb"), the VST3 class id as 32
    /// upper-case hex digits, or an Audio Unit's type, subtype and
    /// manufacturer codes ("aufx:dely:appl"; a code that isn't plain
    /// letters and digits is written `0x` and 8 hex digits).
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    /// The `.clap` or `.vst3` module (file or bundle folder) on disk; for an
    /// Audio Unit, its pseudo module (`Audio Units/<id>/<name>`).
    pub path: PathBuf,
    /// The plugin says it's an audio effect (CLAP feature `audio-effect`,
    /// VST3 subcategory `Fx`, every Audio Unit FastEdit lists). False means
    /// it said nothing either way: it may still work. Instruments without
    /// an audio input are left out of scans altogether.
    pub is_effect: bool,
    /// CLAP features, VST3 subcategories ("Fx", "Reverb"), or for Audio
    /// Units "Effect" / "Music Effect" (and "AUv3").
    pub features: Vec<String>,
}

impl PluginDesc {
    /// What a list shows: "TAL Reverb 4 (VST3)".
    pub fn label(&self) -> String {
        format!("{} ({})", self.name, self.format.name())
    }
}

/// One parameter a plugin exposes.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamInfo {
    /// CLAP `clap_id` or VST3 `ParamID`.
    pub id: u32,
    pub name: String,
    /// VST3's unit label ("dB"); CLAP has none (its value text carries it).
    pub unit: String,
    /// CLAP module path ("Filter/Envelope") or VST3 unit name; may be empty.
    pub group: String,
    /// Range and default: plain values for CLAP, 0–1 for VST3.
    pub min: f64,
    pub max: f64,
    pub default: f64,
    /// Number of steps above the first, when the value is stepped (a
    /// choice or switch); 0 for continuous. Step `k` is `min + k` for CLAP,
    /// `k / steps` for VST3.
    pub steps: u32,
    /// A list of named choices (CLAP `IS_ENUM`, VST3 `kIsList`): give it a
    /// list or combo box whose entries come from [`Plugin::value_text`].
    pub is_enum: bool,
    /// Not meant to be shown (CLAP `IS_HIDDEN`, VST3 `kIsHidden` or a
    /// program-change parameter).
    pub hidden: bool,
    pub read_only: bool,
    /// The plugin's own bypass switch.
    pub bypass: bool,
}

impl ParamInfo {
    /// The value of step `k` (for stepped parameters).
    pub fn step_value(&self, k: u32) -> f64 {
        if self.steps == 0 {
            return self.min;
        }
        let k = k.min(self.steps) as f64;
        self.min + (self.max - self.min) * k / self.steps as f64
    }
}

/// Realtime (preview, live playback) or offline (rendering a selection,
/// where the plugin may take its time and use its best quality).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcessMode {
    #[default]
    Realtime,
    Offline,
}

/// How long a plugin keeps sounding after its input stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailLength {
    Frames(usize),
    /// Forever, or the plugin can't say: render a capped tail.
    Infinite,
}

impl TailLength {
    /// Frames, with an infinite tail capped at `cap`.
    pub fn frames_or(self, cap: usize) -> usize {
        match self {
            TailLength::Frames(n) => n.min(cap),
            TailLength::Infinite => cap,
        }
    }
}

/// A native window to put a plugin's editor in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentWindow {
    /// Windows `HWND`.
    Win32(*mut c_void),
    /// macOS `NSView*`.
    Cocoa(*mut c_void),
    /// X11 window id.
    X11(u64),
}

/// Something a plugin did, for [`Plugin::poll`] to report.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PluginEvents {
    /// Parameters the plugin changed itself (its editor, or one setting
    /// moving another): re-read them with [`Plugin::value`].
    pub changed: Vec<u32>,
    /// The parameter list itself changed (names, ranges, count): it has
    /// been re-read; call [`Plugin::params`] again.
    pub params_changed: bool,
    /// The plugin wants to be restarted (e.g. its latency or channel layout
    /// changed): drop the processor and make a new one when convenient.
    pub restart: bool,
    /// The editor asked to be this size (in pixels; logical on macOS).
    pub editor_resize: Option<(u32, u32)>,
}

/// Why something failed, as a sentence that can be shown or spoken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The plugin's processor from the last [`Plugin::processor`] still
    /// exists (perhaps still on its way back from the engine). Try again
    /// once it has been dropped.
    InUse,
    /// The plugin (or this platform) can't do that.
    NotSupported(String),
    /// It failed.
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::InUse => f.write_str("The plugin is still busy processing."),
            Error::NotSupported(s) | Error::Failed(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for Error {}

pub(crate) fn failed(s: impl Into<String>) -> Error {
    Error::Failed(s.into())
}

/// A loaded plugin, on the UI thread. See the [crate docs](crate) for the
/// threading rules.
pub struct Plugin {
    inner: Inner,
    desc: PluginDesc,
    /// UI thread only.
    /// Values set since the plugin last processed: its processing side
    /// (which a VST3 saves its state from) hasn't seen them yet.
    pending: bool,
    _not_send: PhantomData<*const ()>,
}

enum Inner {
    Clap(Box<clap::ClapPlugin>),
    Vst3(Box<vst3::Vst3Plugin>),
    #[cfg(target_os = "macos")]
    Au(Box<au::AuPlugin>),
}

macro_rules! each {
    ($self:expr, $p:ident => $e:expr) => {
        match &mut $self.inner {
            Inner::Clap($p) => $e,
            Inner::Vst3($p) => $e,
            #[cfg(target_os = "macos")]
            Inner::Au($p) => $e,
        }
    };
}

impl Plugin {
    /// Load the plugin `desc` describes and get it ready to process at
    /// `rate`, in blocks of at most `max_block` frames, `channels` channels
    /// (the material's count; see [`PluginProcessor`] for how they map).
    /// Not active yet: [`processor`](Self::processor) does that.
    pub fn load(desc: &PluginDesc, rate: f64, max_block: usize, channels: usize) -> Result<Plugin, Error> {
        if rate.is_nan() || rate <= 0.0 || max_block == 0 {
            return Err(failed("The sample rate and block size must be above zero."));
        }
        let cfg = Config { rate, max_block, channels: channels.max(1) };
        let inner = match desc.format {
            Format::Clap => Inner::Clap(Box::new(clap::ClapPlugin::load(desc, cfg)?)),
            Format::Vst3 => Inner::Vst3(Box::new(vst3::Vst3Plugin::load(desc, cfg)?)),
            #[cfg(target_os = "macos")]
            Format::Au => Inner::Au(Box::new(au::AuPlugin::load(desc, cfg)?)),
            #[cfg(not(target_os = "macos"))]
            Format::Au => return Err(Error::NotSupported("Audio Units are only available on macOS.".into())),
        };
        Ok(Plugin { inner, desc: desc.clone(), pending: false, _not_send: PhantomData })
    }

    pub fn desc(&self) -> &PluginDesc {
        &self.desc
    }

    /// Every parameter, in the plugin's order (hidden ones included and
    /// marked).
    pub fn params(&self) -> &[ParamInfo] {
        match &self.inner {
            Inner::Clap(p) => p.params(),
            Inner::Vst3(p) => p.params(),
            #[cfg(target_os = "macos")]
            Inner::Au(p) => p.params(),
        }
    }

    /// The current value (see the [crate docs](crate) for units).
    pub fn value(&mut self, id: u32) -> f64 {
        each!(self, p => p.value(id))
    }

    /// Set a parameter. Takes effect in a live processor at its next block,
    /// or at once when there is none. Clamped into the parameter's range.
    pub fn set_value(&mut self, id: u32, value: f64) {
        let v = match self.params().iter().find(|p| p.id == id) {
            Some(p) if value.is_finite() => value.clamp(p.min.min(p.max), p.max.max(p.min)),
            Some(p) => p.default,
            None => return,
        };
        each!(self, p => p.set_value(id, v));
        if !self.processor_in_use() {
            self.pending = true;
        }
    }

    /// The plugin's own text for `value` of parameter `id` ("-6.0 dB"); the
    /// number itself if it has nothing to say.
    pub fn value_text(&mut self, id: u32, value: f64) -> String {
        each!(self, p => p.value_text(id, value)).unwrap_or_else(|| format_number(value))
    }

    /// Parse text typed for parameter `id` the plugin's way; `None` if it
    /// doesn't understand it.
    pub fn text_to_value(&mut self, id: u32, text: &str) -> Option<f64> {
        each!(self, p => p.text_to_value(id, text))
    }

    /// Frames the output lags the input, as of the last activation (0 if
    /// never activated). [`PluginProcessor`] reports the same through
    /// [`Processor::latency`].
    pub fn latency(&mut self) -> usize {
        each!(self, p => p.latency())
    }

    /// The plugin's tail, as of the last activation.
    pub fn tail(&mut self) -> TailLength {
        each!(self, p => p.tail())
    }

    /// The plugin's whole state (settings and anything else it keeps), to
    /// store and later [`load_state`](Self::load_state).
    pub fn save_state(&mut self) -> Result<Vec<u8>, Error> {
        // Values set while nothing was processing haven't reached a VST3's
        // component, which is where its state comes from.
        if self.pending {
            self.absorb();
        }
        each!(self, p => p.save_state())
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), Error> {
        each!(self, p => p.load_state(data))?;
        // Some VST3 controllers (Native Instruments') only learn the new
        // values from what the component reports while processing: one
        // short block brings them (and so the shown values) up to date.
        if self.desc.format == Format::Vst3 {
            self.absorb();
        }
        Ok(())
    }

    pub fn has_editor(&mut self) -> bool {
        each!(self, p => p.has_editor())
    }

    /// Show the plugin's own editor inside `parent` (which must stay alive
    /// until [`close_editor`](Self::close_editor)). Returns its size in
    /// pixels (logical on macOS). Implemented and checked on Windows; the
    /// macOS and Linux paths pass the native handle the same way but are
    /// untested (VST3 editors on Linux need a run loop from the host, which
    /// isn't provided, so they report "not supported").
    pub fn open_editor(&mut self, parent: ParentWindow) -> Result<(u32, u32), Error> {
        each!(self, p => p.open_editor(parent))
    }

    /// The editor's current size, if it's open.
    pub fn editor_size(&mut self) -> Option<(u32, u32)> {
        each!(self, p => p.editor_size())
    }

    pub fn close_editor(&mut self) {
        each!(self, p => p.close_editor())
    }

    /// Activate the plugin for `mode` and hand out its processor. Fails with
    /// [`Error::InUse`] while the previous one still exists.
    pub fn processor(&mut self, mode: ProcessMode) -> Result<PluginProcessor, Error> {
        // A new processor is handed everything set so far.
        self.pending = false;
        let inner = match &mut self.inner {
            Inner::Clap(p) => ProcInner::Clap(Box::new(p.processor(mode)?)),
            Inner::Vst3(p) => ProcInner::Vst3(Box::new(p.processor(mode)?)),
            #[cfg(target_os = "macos")]
            Inner::Au(p) => ProcInner::Au(Box::new(p.processor(mode)?)),
        };
        Ok(PluginProcessor { inner })
    }

    /// Whether the last processor still exists.
    pub fn processor_in_use(&self) -> bool {
        match &self.inner {
            Inner::Clap(p) => p.processor_in_use(),
            Inner::Vst3(p) => p.processor_in_use(),
            #[cfg(target_os = "macos")]
            Inner::Au(p) => p.processor_in_use(),
        }
    }

    /// Do the plugin's UI-thread housekeeping (CLAP's main-thread callback,
    /// deactivating once a processor has gone) and report what it did.
    pub fn poll(&mut self) -> PluginEvents {
        each!(self, p => p.poll())
    }

    /// The plugin's own presets (VST3 programs, CLAP presets, AU factory
    /// presets), then preset files for it: `.vstpreset` in the standard
    /// VST3 folders, `.aupreset` in the standard Audio Unit folders, and
    /// `.feplugin` (and `.vstpreset` / `.aupreset`) in `extra`.
    pub fn presets(&mut self, extra: &[PathBuf]) -> Vec<Preset> {
        let mut v = each!(self, p => p.builtin_presets());
        v.extend(presets::find_files(&self.desc, extra));
        v
    }

    /// Load a preset from [`presets`](Self::presets). Values the plugin
    /// changed are reported by the next [`poll`](Self::poll).
    pub fn load_preset(&mut self, preset: &Preset) -> Result<(), Error> {
        match &preset.kind {
            PresetKind::Builtin(b) => {
                each!(self, p => p.load_builtin(b))?;
                self.absorb();
                Ok(())
            }
            PresetKind::File(path) => self.load_preset_file(path),
        }
    }

    /// Load a preset file: `.vstpreset` (VST3), `.aupreset` (Audio Unit),
    /// `.feplugin` (FastEdit's, any format).
    pub fn load_preset_file(&mut self, path: &Path) -> Result<(), Error> {
        let bytes = std::fs::read(path).map_err(|e| failed(format!("{} could not be read: {e}.", path.display())))?;
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let wrong = || failed(format!("That preset isn't for {}.", self.desc.name));
        match ext.as_str() {
            presets::FEPLUGIN_EXT => {
                let f = read_feplugin(&bytes).ok_or_else(|| failed("That isn't a FastEdit plugin preset."))?;
                if !presets::feplugin_is_for(&f, &self.desc) {
                    return Err(wrong());
                }
                self.load_state(&f.state)
            }
            presets::VSTPRESET_EXT if self.desc.format == Format::Vst3 => {
                let v = read_vstpreset(&bytes).ok_or_else(|| failed("That isn't a VST3 preset file."))?;
                let ids = [canonical_cid(&self.desc.id), Some(self.desc.id.to_ascii_uppercase())];
                if !ids.iter().flatten().any(|c| *c == v.cid) {
                    return Err(wrong());
                }
                self.load_state(&presets::fev3(&v.comp, &v.cont))
            }
            #[cfg(target_os = "macos")]
            presets::AUPRESET_EXT if self.desc.format == Format::Au => match &mut self.inner {
                Inner::Au(p) => p.load_aupreset(&bytes),
                _ => Err(wrong()),
            },
            _ => Err(Error::NotSupported(format!("{} can't load {} files.", self.desc.name, ext))),
        }
    }

    /// Where [`save_preset`](Self::save_preset) puts presets when given no
    /// folder: the standard folder for the format's own preset files
    /// (VST3; Audio Units: `~/Library/Audio/Presets/<vendor>/<name>`), or
    /// `None` when the format has none (CLAP: the app chooses).
    /// The extension [`save_preset`](Self::save_preset) gives the files it
    /// writes (without the dot).
    pub fn preset_extension(&self) -> &'static str {
        match self.desc.format {
            Format::Vst3 => presets::VSTPRESET_EXT,
            Format::Au => presets::AUPRESET_EXT,
            Format::Clap => presets::FEPLUGIN_EXT,
        }
    }

    pub fn user_preset_folder(&self) -> Option<PathBuf> {
        match self.desc.format {
            Format::Vst3 => vst3_preset_folders(&self.desc.vendor, &self.desc.name).into_iter().next(),
            Format::Au => au::preset_folders(&self.desc.vendor, &self.desc.name).into_iter().next(),
            Format::Clap => None,
        }
    }

    /// Save the current settings as preset `name` in `dir` (or
    /// [`user_preset_folder`](Self::user_preset_folder)): a `.vstpreset`
    /// for VST3, an `.aupreset` for an Audio Unit, otherwise a `.feplugin`.
    /// Returns the file.
    pub fn save_preset(&mut self, dir: Option<&Path>, name: &str) -> Result<PathBuf, Error> {
        let dir = dir
            .map(Path::to_path_buf)
            .or_else(|| self.user_preset_folder())
            .ok_or_else(|| failed("There's no folder to save the preset in."))?;
        let (ext, bytes) = match self.desc.format {
            Format::Vst3 => {
                let state = self.save_state()?;
                let (comp, cont) = presets::split_fev3(&state).ok_or_else(|| failed("The plugin's settings are unreadable."))?;
                let cid = canonical_cid(&self.desc.id).ok_or_else(|| failed("The plugin has no usable class id."))?;
                (presets::VSTPRESET_EXT, write_vstpreset(&cid, &comp, &cont))
            }
            #[cfg(target_os = "macos")]
            Format::Au => match &mut self.inner {
                Inner::Au(p) => (presets::AUPRESET_EXT, p.aupreset_bytes(name)?),
                _ => return Err(failed("The plugin's settings are unreadable.")),
            },
            _ => {
                let state = self.save_state()?;
                (presets::FEPLUGIN_EXT, write_feplugin(&self.desc, name, &state))
            }
        };
        std::fs::create_dir_all(&dir).map_err(|e| failed(format!("{} could not be made: {e}.", dir.display())))?;
        let path = dir.join(format!("{}.{ext}", file_name_safe(name)));
        let tmp = path.with_extension(format!("{ext}.tmp"));
        std::fs::write(&tmp, &bytes)
            .and_then(|_| std::fs::rename(&tmp, &path))
            .map_err(|e| failed(format!("{} could not be saved: {e}.", path.display())))?;
        Ok(path)
    }

    /// Let a change made through a parameter (a VST3 program change) or a
    /// preset the plugin loads on its audio thread (Surge XT's CLAP preset
    /// load takes effect after about 600 frames of processing) reach the
    /// plugin's processing side now, when no processor is running to take
    /// it: run a few silent blocks, so the values read and the state saved
    /// afterwards include it.
    fn absorb(&mut self) {
        if !self.processor_in_use()
            && let Ok(mut p) = self.processor(ProcessMode::Offline)
        {
            let mut bufs = [[0f32; 512]; 2];
            p.reset();
            for k in 0..8 {
                let mut refs: Vec<&mut [f32]> = bufs.iter_mut().map(|b| &mut b[..]).collect();
                p.process(k * 512, &mut refs);
            }
            p.stop();
            drop(p);
        }
    }
}

/// Let every plugin module loaded in this process shut itself down (VST3
/// `ExitDll` / `ModuleExit` / `bundleExit`, CLAP `deinit`). Some plugins
/// crash as the process exits without it. Call once, at exit, after every
/// [`Plugin`] has been dropped; nothing may be loaded afterwards.
pub fn shutdown() {
    vst3::module::shutdown();
    clap::shutdown();
}

/// A number as text when a plugin has none of its own.
fn format_number(v: f64) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".to_string() } else { s.to_string() }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Config {
    pub rate: f64,
    pub max_block: usize,
    pub channels: usize,
}

/// A plugin's audio side: a realtime-safe [`Processor`] for the engine or an
/// offline render. Processes planar buffers of any length (split into the
/// block size given to [`Plugin::load`]) and any channel count: channels 0
/// and 1 are the plugin's stereo pair (mono material feeds a stereo plugin
/// on both sides and takes the average back; a mono plugin gets stereo
/// mixed down and its output on both); channels from 2 up pass through,
/// delayed to stay in line. If the plugin fails a block, that block passes
/// through unchanged.
///
/// [`set_params`](Processor::set_params) does nothing: plugin parameters
/// come from [`Plugin::set_value`] through the processor's own queue.
pub struct PluginProcessor {
    inner: ProcInner,
}

enum ProcInner {
    Clap(Box<clap::ClapProcessor>),
    Vst3(Box<vst3::Vst3Processor>),
    #[cfg(target_os = "macos")]
    Au(Box<au::AuProcessor>),
}

macro_rules! each_proc {
    ($inner:expr, $p:ident => $e:expr) => {
        match $inner {
            ProcInner::Clap($p) => $e,
            ProcInner::Vst3($p) => $e,
            #[cfg(target_os = "macos")]
            ProcInner::Au($p) => $e,
        }
    };
}

impl PluginProcessor {
    /// The plugin's tail as of activation.
    pub fn tail(&self) -> TailLength {
        each_proc!(&self.inner, p => p.tail())
    }
}

impl Processor for PluginProcessor {
    fn set_params(&mut self, _params: &[f32]) {}

    fn reset(&mut self) {
        each_proc!(&mut self.inner, p => p.reset())
    }

    fn process(&mut self, _pos: u64, bufs: &mut [&mut [f32]]) {
        each_proc!(&mut self.inner, p => p.process(bufs))
    }

    fn latency(&self) -> usize {
        each_proc!(&self.inner, p => p.latency())
    }

    fn stop(&mut self) {
        each_proc!(&mut self.inner, p => p.stop())
    }
}

/// Text from a fixed-size, NUL-terminated byte array.
pub(crate) fn c_text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_without_plugin_text() {
        assert_eq!(format_number(0.5), "0.5");
        assert_eq!(format_number(2.0), "2");
        assert_eq!(format_number(-0.0001), "0");
        assert_eq!(format_number(1.23456), "1.235");
    }

    #[test]
    fn step_values() {
        let p = ParamInfo {
            id: 0,
            name: String::new(),
            unit: String::new(),
            group: String::new(),
            min: 0.0,
            max: 1.0,
            default: 0.0,
            steps: 4,
            is_enum: true,
            hidden: false,
            read_only: false,
            bypass: false,
        };
        assert_eq!(p.step_value(1), 0.25);
        assert_eq!(p.step_value(9), 1.0);
    }

    #[test]
    fn processor_is_send() {
        fn send<T: Send>() {}
        send::<PluginProcessor>();
    }
}
