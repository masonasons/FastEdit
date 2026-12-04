//! User settings: model, persistence, and the Settings dialog (Ctrl+Comma).
//!
//! Stored as plain `key = value` lines in the platform config directory so
//! the file is easy to read and edit by hand.

use std::ops::Range;
use std::path::PathBuf;

use fastedit_core::Document;
use fastedit_core::io::SaveFormat;
use fastedit_core::time::{self, DEFAULT_ZOOM, TimeFormat, ZOOM_LEVELS};
use fastedit_engine::DeviceConfig;
use wxdragon::prelude::*;

use crate::state::with;
use crate::updates::Channel;
use fastedit_engine::ChannelPlayback;

/// Range for the seek audio length, in milliseconds.
pub const SEEK_MS: (u32, u32) = (20, 2000);

/// What a play key does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayMode {
    Selection,
    FromCursor,
    All,
    LoopSelection,
    FromStartMarker,
    FromFinishMarker,
    PrerollToCursor,
    AroundCursor,
}

impl PlayMode {
    pub const ALL: [PlayMode; 8] = [
        PlayMode::Selection,
        PlayMode::FromCursor,
        PlayMode::All,
        PlayMode::LoopSelection,
        PlayMode::FromStartMarker,
        PlayMode::FromFinishMarker,
        PlayMode::PrerollToCursor,
        PlayMode::AroundCursor,
    ];

    pub fn label(self) -> &'static str {
        match self {
            PlayMode::Selection => "Selection (from cursor if nothing is selected)",
            PlayMode::FromCursor => "From cursor to end",
            PlayMode::All => "Whole sound from the beginning",
            PlayMode::LoopSelection => "Loop selection",
            PlayMode::FromStartMarker => "From start marker to end",
            PlayMode::FromFinishMarker => "From finish marker to end",
            PlayMode::PrerollToCursor => "Pre-roll up to cursor",
            PlayMode::AroundCursor => "Pre-roll and post-roll around cursor",
        }
    }

    fn key(self) -> &'static str {
        match self {
            PlayMode::Selection => "selection",
            PlayMode::FromCursor => "from_cursor",
            PlayMode::All => "all",
            PlayMode::LoopSelection => "loop_selection",
            PlayMode::FromStartMarker => "from_start",
            PlayMode::FromFinishMarker => "from_finish",
            PlayMode::PrerollToCursor => "preroll",
            PlayMode::AroundCursor => "around_cursor",
        }
    }

    fn from_key(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.key() == s)
    }

    /// Resolve to `(start position, region, loop)` for the given document.
    /// `roll` is the pre/post-roll length in frames.
    pub fn resolve(self, doc: &Document, roll: usize) -> (usize, Range<usize>, bool) {
        let len = doc.len();
        let sel = doc.selection();
        let cur = doc.cursor();
        match self {
            PlayMode::Selection if !sel.is_empty() => (sel.start, sel.range(), false),
            PlayMode::Selection | PlayMode::FromCursor => (cur, cur..len, false),
            PlayMode::All => (0, 0..len, false),
            PlayMode::LoopSelection if !sel.is_empty() => (sel.start, sel.range(), true),
            PlayMode::LoopSelection => (0, 0..len, true),
            PlayMode::FromStartMarker => (sel.start, sel.start..len, false),
            PlayMode::FromFinishMarker => (sel.end, sel.end..len, false),
            PlayMode::PrerollToCursor => {
                let s = cur.saturating_sub(roll);
                (s, s..cur, false)
            }
            PlayMode::AroundCursor => {
                let s = cur.saturating_sub(roll);
                (s, s..(cur + roll).min(len), false)
            }
        }
    }
}

const TIME_FORMATS: [(TimeFormat, &str, &str); 4] = [
    (TimeFormat::Clock, "clock", "Minutes and seconds (1:23.456)"),
    (TimeFormat::Seconds, "seconds", "Seconds (83.456 s)"),
    (TimeFormat::Samples, "samples", "Samples"),
    (TimeFormat::FollowZoom, "follow_zoom", "Follow the zoom step (samples when zoomed to samples)"),
];


const BUFFERS_MS: [u32; 6] = [0, 5, 10, 20, 50, 100];
const SCAN_SPEEDS: [f64; 5] = [2.0, 4.0, 8.0, 12.0, 16.0];

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// F2, F3, F4.
    pub play: [PlayMode; 3],
    pub scan_speed: f64,
    pub roll_secs: f64,
    pub stop_moves_cursor: bool,
    /// Off: Space pauses/resumes. On: Space plays/stops and Enter
    /// pauses/resumes.
    pub space_stops: bool,
    pub device: DeviceConfig,
    pub speech_enabled: bool,
    /// Prism backend name; `None` = automatic.
    pub speech_backend: Option<String>,
    pub speak_while_seeking: bool,
    /// Speak the position when Escape or F8 stops playback.
    pub speak_on_stop: bool,
    /// Speak the marker time when nudging a marker with Shift+arrows.
    pub speak_marker_nudge: bool,
    /// Say "Paused" when Space or F7 pauses playback.
    pub speak_on_pause: bool,
    /// Say the new playback speed when varispeed changes it.
    pub speak_speed: bool,
    pub time_format: TimeFormat,
    pub undo_limit: usize,
    pub save_format: SaveFormat,
    pub default_zoom: usize,
    /// Look for an update in the background when FastEdit starts.
    pub check_updates: bool,
    pub update_channel: Channel,
    /// How channels outside the channel selection play.
    pub channel_playback: ChannelPlayback,
    /// Hear the audio when moving while stopped (toggled with Slash).
    pub seek_audio: bool,
    /// Also when moving the start and finish markers.
    pub seek_audio_markers: bool,
    pub seek_audio_mode: SeekAudio,
    /// How long that audio lasts.
    pub seek_audio_ms: u32,
    /// Effect dialogs open with the settings last used (off: defaults).
    pub remember_effect_settings: bool,
    /// Effect dialogs put the Presets list (and Add / Remove) first.
    pub presets_first: bool,
    /// Stopping (or reaching the end) puts varispeed back to normal.
    pub reset_speed_on_stop: bool,
    /// Where sound data is kept (for sounds opened or edited after a
    /// change).
    pub storage: Storage,
    /// Folder for the disk cache; `None` = `FastEdit` in the system's
    /// temporary folder.
    pub cache_dir: Option<PathBuf>,
    /// Folders searched for VST3 and CLAP plugins besides the standard ones.
    pub plugin_folders: Vec<PathBuf>,
    /// What a plugin effect opens with.
    pub plugin_view: PluginView,
    /// Varispeed's slowest and fastest speeds (percent of normal) and how far
    /// each press moves it.
    pub speed_min_pct: f64,
    pub speed_max_pct: f64,
    pub speed_step: f64,
    pub speed_step_unit: SpeedUnit,
    /// Where Open and Save As start (None: the system's choice).
    pub open_dir: Option<PathBuf>,
    pub save_dir: Option<PathBuf>,
    /// Start in the folder last opened from / saved to instead.
    pub remember_dirs: bool,
    /// Those folders (kept in settings.ini, not shown in the dialog).
    pub last_open_dir: Option<PathBuf>,
    pub last_save_dir: Option<PathBuf>,
    /// What F9 records from (`fastedit_record::SourceId` strings), set in
    /// Recording Setup (Shift+F9).
    pub record_sources: Vec<String>,
    /// Rate and channels of a recording that starts a new sound (one that
    /// goes into an open sound takes that sound's).
    pub record_rate: u32,
    pub record_channels: usize,
}

/// The folder a file dialog starts in: the one used last (when
/// remembering, and it's still there), else the chosen default (if it's
/// there), else None for the system's choice.
pub fn start_dir(remember: bool, last: Option<&std::path::Path>, default: Option<&std::path::Path>) -> Option<PathBuf> {
    let usable = |p: Option<&std::path::Path>| p.filter(|p| p.is_dir()).map(std::path::Path::to_path_buf);
    if remember && let Some(d) = usable(last) {
        return Some(d);
    }
    usable(default)
}

/// What varispeed's step is counted in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpeedUnit {
    /// Musical: each step multiplies the speed (tape-like pitch steps).
    #[default]
    Semitones,
    /// Each step adds or takes away this many percent of normal speed.
    Percent,
}

impl SpeedUnit {
    pub const ALL: [SpeedUnit; 2] = [SpeedUnit::Semitones, SpeedUnit::Percent];
    fn key(self) -> &'static str {
        match self {
            SpeedUnit::Semitones => "semitones",
            SpeedUnit::Percent => "percent",
        }
    }
    fn label(self) -> &'static str {
        match self {
            SpeedUnit::Semitones => "Semitones",
            SpeedUnit::Percent => "Percent of normal speed",
        }
    }
}

/// Limits for the varispeed settings (percent).
pub const SPEED_PCT: (f64, f64) = (5.0, 1600.0);

/// What a plugin effect's dialog shows first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PluginView {
    /// FastEdit's parameter list (slider and edit box).
    #[default]
    List,
    /// The plugin's own window (the list is still there behind it).
    Window,
}

impl PluginView {
    pub const ALL: [PluginView; 2] = [PluginView::List, PluginView::Window];
    fn key(self) -> &'static str {
        match self {
            PluginView::List => "list",
            PluginView::Window => "window",
        }
    }
    fn label(self) -> &'static str {
        match self {
            PluginView::List => "FastEdit's parameter list",
            PluginView::Window => "The plugin's own window",
        }
    }
}

/// Where sound data is kept (GoldWave's RAM or disk storage).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Storage {
    /// In memory: fastest.
    #[default]
    Ram,
    /// In a disk cache the system can page out: for long sounds and many
    /// undo steps on a machine short of memory.
    Disk,
}

impl Storage {
    pub const ALL: [Storage; 2] = [Storage::Ram, Storage::Disk];
    fn key(self) -> &'static str {
        match self {
            Storage::Ram => "ram",
            Storage::Disk => "disk",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Storage::Ram => "Keep sounds in memory (RAM)",
            Storage::Disk => "Keep sounds in a disk cache (uses less memory)",
        }
    }
}

/// The disk cache folder these settings choose.
pub fn cache_dir(s: &Settings) -> PathBuf {
    s.cache_dir.clone().unwrap_or_else(fastedit_core::storage::default_cache_dir)
}

/// Put the storage setting into effect (at startup and when it changes)
/// and remove disk cache files left by FastEdit runs that have ended. An
/// error says why the disk cache can't be used (sounds then stay in RAM).
pub fn apply_storage(s: &Settings) -> Result<(), String> {
    use fastedit_core::storage;
    let dir = cache_dir(s);
    let result = match s.storage {
        Storage::Ram => storage::set_disk_cache(None),
        Storage::Disk => storage::set_disk_cache(Some(&dir)),
    };
    storage::remove_stale(&dir);
    storage::remove_stale(&storage::default_cache_dir());
    result.map_err(|e| format!("Could not use the disk cache folder {}: {e}. Sounds are kept in memory.", dir.display()))
}

/// What moving while stopped lets you hear (when `seek_audio` is on).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SeekAudio {
    /// A short piece starting at the new position.
    #[default]
    Snippet,
    /// The audio you moved across, played quickly (backwards when moving
    /// back), like scrubbing tape.
    Scrub,
}

impl SeekAudio {
    pub const ALL: [SeekAudio; 2] = [SeekAudio::Snippet, SeekAudio::Scrub];
    fn key(self) -> &'static str {
        match self {
            SeekAudio::Snippet => "snippet",
            SeekAudio::Scrub => "scrub",
        }
    }
    fn label(self) -> &'static str {
        match self {
            SeekAudio::Snippet => "A short piece at the new position",
            SeekAudio::Scrub => "Scrub: the audio you moved across, sped up",
        }
    }
}

const CHANNEL_PLAYBACK: [(ChannelPlayback, &str, &str); 3] = [
    (ChannelPlayback::MuteUnselected, "mute", "Mute them"),
    (ChannelPlayback::All, "all", "Play them as usual"),
    (ChannelPlayback::Solo, "solo", "Play only the selected channels, in every speaker"),
];

impl Default for Settings {
    fn default() -> Self {
        Settings {
            play: [PlayMode::Selection, PlayMode::FromCursor, PlayMode::All],
            scan_speed: 4.0,
            roll_secs: 2.0,
            stop_moves_cursor: true,
            space_stops: false,
            device: DeviceConfig::default(),
            speech_enabled: true,
            speech_backend: None,
            speak_while_seeking: true,
            speak_on_stop: false,
            speak_marker_nudge: false,
            speak_on_pause: false,
            speak_speed: false,
            time_format: TimeFormat::Clock,
            undo_limit: 200,
            save_format: SaveFormat::default(),
            default_zoom: DEFAULT_ZOOM,
            check_updates: true,
            // Only the rolling development build is published so far.
            update_channel: Channel::Development,
            // You hear what you've selected (as in GoldWave).
            channel_playback: ChannelPlayback::MuteUnselected,
            seek_audio: false,
            seek_audio_markers: false,
            seek_audio_mode: SeekAudio::Snippet,
            seek_audio_ms: 150,
            remember_effect_settings: true,
            presets_first: false,
            reset_speed_on_stop: false,
            // RAM is faster and writes nothing to disk; the cache is for
            // long sounds on machines short of memory.
            storage: Storage::Ram,
            cache_dir: None,
            plugin_folders: Vec::new(),
            plugin_view: PluginView::List,
            // As it always was: a semitone a press, a quarter to four times.
            speed_min_pct: 25.0,
            speed_max_pct: 400.0,
            speed_step: 1.0,
            speed_step_unit: SpeedUnit::Semitones,
            open_dir: None,
            save_dir: None,
            // Linux file dialogs don't remember; this does, everywhere.
            remember_dirs: true,
            last_open_dir: None,
            last_save_dir: None,
            record_sources: Vec::new(),
            record_rate: 44100,
            record_channels: 2,
        }
    }
}

/// FastEdit's folder for settings, shortcuts and presets.
pub fn config_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    if cfg!(windows) {
        env("APPDATA").map(|p| p.join("FastEdit"))
    } else if cfg!(target_os = "macos") {
        env("HOME").map(|p| p.join("Library/Application Support/FastEdit"))
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config"))).map(|p| p.join("fastedit"))
    }
}

pub fn settings_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("settings.ini"))
}

fn opt(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_string())
}

impl Settings {
    pub fn load() -> Self {
        let mut s = Settings::default();
        let Some(text) = settings_path().and_then(|p| std::fs::read_to_string(p).ok()) else { return s };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            match k {
                "play1" | "play2" | "play3" => {
                    if let Some(m) = PlayMode::from_key(v) {
                        s.play[(k.as_bytes()[4] - b'1') as usize] = m;
                    }
                }
                "scan_speed" => s.scan_speed = v.parse().unwrap_or(s.scan_speed),
                "roll_seconds" => s.roll_secs = v.parse().unwrap_or(s.roll_secs),
                "stop_moves_cursor" => s.stop_moves_cursor = v == "true",
                "space_stops" => s.space_stops = v == "true",
                "audio_host" => s.device.host = opt(v),
                "audio_device" => s.device.device = opt(v),
                "buffer_ms" => s.device.buffer_ms = v.parse().unwrap_or(0),
                "speech" => s.speech_enabled = v == "true",
                "speech_backend" => s.speech_backend = opt(v),
                "speak_while_seeking" => s.speak_while_seeking = v == "true",
                "speak_on_stop" => s.speak_on_stop = v == "true",
                "speak_marker_nudge" => s.speak_marker_nudge = v == "true",
                "speak_on_pause" => s.speak_on_pause = v == "true",
                "speak_speed" => s.speak_speed = v == "true",
                "time_format" => {
                    if let Some(t) = TIME_FORMATS.iter().find(|t| t.1 == v) {
                        s.time_format = t.0;
                    }
                }
                "undo_limit" => s.undo_limit = v.parse().unwrap_or(s.undo_limit),
                "save_format" => {
                    if let Some(f) = SaveFormat::from_key(v) {
                        s.save_format = f;
                    }
                }
                "default_zoom" => s.default_zoom = v.parse::<usize>().unwrap_or(DEFAULT_ZOOM).min(ZOOM_LEVELS.len() - 1),
                "check_updates" => s.check_updates = v == "true",
                "update_channel" => s.update_channel = Channel::from_key(v).unwrap_or_default(),
                "channel_playback" => {
                    if let Some(c) = CHANNEL_PLAYBACK.iter().find(|c| c.1 == v) {
                        s.channel_playback = c.0;
                    }
                }
                "seek_audio" => s.seek_audio = v == "true",
                "seek_audio_markers" => s.seek_audio_markers = v == "true",
                "remember_effect_settings" => s.remember_effect_settings = v == "true",
                "presets_first" => s.presets_first = v == "true",
                "reset_speed_on_stop" => s.reset_speed_on_stop = v == "true",
                "seek_audio_mode" => {
                    s.seek_audio_mode = SeekAudio::ALL.into_iter().find(|m| m.key() == v).unwrap_or_default();
                }
                "seek_audio_ms" => s.seek_audio_ms = v.parse::<u32>().unwrap_or(150).clamp(SEEK_MS.0, SEEK_MS.1),
                "storage" => s.storage = Storage::ALL.into_iter().find(|m| m.key() == v).unwrap_or_default(),
                "cache_folder" => s.cache_dir = opt(v).map(PathBuf::from),
                "plugin_folder" => {
                    if let Some(f) = opt(v) {
                        s.plugin_folders.push(PathBuf::from(f));
                    }
                }
                "speed_min_percent" => s.speed_min_pct = v.parse::<f64>().unwrap_or(25.0).clamp(SPEED_PCT.0, 100.0),
                "speed_max_percent" => s.speed_max_pct = v.parse::<f64>().unwrap_or(400.0).clamp(100.0, SPEED_PCT.1),
                "speed_step" => s.speed_step = v.parse::<f64>().unwrap_or(1.0).clamp(0.01, 100.0),
                "speed_step_unit" => s.speed_step_unit = SpeedUnit::ALL.into_iter().find(|u| u.key() == v).unwrap_or_default(),
                "record_source" => {
                    if let Some(id) = opt(v) {
                        s.record_sources.push(id);
                    }
                }
                "record_rate" => s.record_rate = v.parse::<u32>().unwrap_or(44100).clamp(8000, 192_000),
                "record_channels" => s.record_channels = v.parse::<usize>().unwrap_or(2).clamp(1, 2),
                "open_folder" => s.open_dir = opt(v).map(PathBuf::from),
                "save_folder" => s.save_dir = opt(v).map(PathBuf::from),
                "remember_folders" => s.remember_dirs = v == "true",
                "last_open_folder" => s.last_open_dir = opt(v).map(PathBuf::from),
                "last_save_folder" => s.last_save_dir = opt(v).map(PathBuf::from),
                "plugin_view" => s.plugin_view = PluginView::ALL.into_iter().find(|m| m.key() == v).unwrap_or_default(),
                _ => {}
            }
        }
        s
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = settings_path().ok_or_else(|| std::io::Error::other("no config directory"))?;
        std::fs::create_dir_all(path.parent().unwrap())?;
        let tf = TIME_FORMATS.iter().find(|t| t.0 == self.time_format).map_or("clock", |t| t.1);
        let wf = self.save_format.key();
        let mut text = format!(
            "# FastEdit settings\n\
             play1 = {}\nplay2 = {}\nplay3 = {}\n\
             scan_speed = {}\nroll_seconds = {}\nstop_moves_cursor = {}\nspace_stops = {}\n\
             audio_host = {}\naudio_device = {}\nbuffer_ms = {}\n\
             speech = {}\nspeech_backend = {}\nspeak_while_seeking = {}\nspeak_on_stop = {}\nspeak_marker_nudge = {}\nspeak_on_pause = {}\nspeak_speed = {}\ntime_format = {tf}\n\
             undo_limit = {}\nsave_format = {wf}\ndefault_zoom = {}\n\
             check_updates = {}\nupdate_channel = {}\n\
             channel_playback = {}\nseek_audio = {}\nseek_audio_markers = {}\nseek_audio_mode = {}\nseek_audio_ms = {}\n\
             remember_effect_settings = {}\npresets_first = {}\nreset_speed_on_stop = {}\n\
             storage = {}\ncache_folder = {}\n",
            self.play[0].key(),
            self.play[1].key(),
            self.play[2].key(),
            self.scan_speed,
            self.roll_secs,
            self.stop_moves_cursor,
            self.space_stops,
            self.device.host.as_deref().unwrap_or(""),
            self.device.device.as_deref().unwrap_or(""),
            self.device.buffer_ms,
            self.speech_enabled,
            self.speech_backend.as_deref().unwrap_or(""),
            self.speak_while_seeking,
            self.speak_on_stop,
            self.speak_marker_nudge,
            self.speak_on_pause,
            self.speak_speed,
            self.undo_limit,
            self.default_zoom,
            self.check_updates,
            self.update_channel.key(),
            CHANNEL_PLAYBACK.iter().find(|c| c.0 == self.channel_playback).map_or("all", |c| c.1),
            self.seek_audio,
            self.seek_audio_markers,
            self.seek_audio_mode.key(),
            self.seek_audio_ms,
            self.remember_effect_settings,
            self.presets_first,
            self.reset_speed_on_stop,
            self.storage.key(),
            self.cache_dir.as_deref().map(|p| p.display().to_string()).unwrap_or_default(),
        );
        text.push_str(&format!("plugin_view = {}\n", self.plugin_view.key()));
        text.push_str(&format!(
            "speed_min_percent = {}\nspeed_max_percent = {}\nspeed_step = {}\nspeed_step_unit = {}\n",
            self.speed_min_pct,
            self.speed_max_pct,
            self.speed_step,
            self.speed_step_unit.key()
        ));
        let dir = |d: &Option<PathBuf>| d.as_deref().map(|p| p.display().to_string()).unwrap_or_default();
        text.push_str(&format!(
            "open_folder = {}\nsave_folder = {}\nremember_folders = {}\nlast_open_folder = {}\nlast_save_folder = {}\n",
            dir(&self.open_dir),
            dir(&self.save_dir),
            self.remember_dirs,
            dir(&self.last_open_dir),
            dir(&self.last_save_dir)
        ));
        text.push_str(&format!("record_rate = {}\nrecord_channels = {}\n", self.record_rate, self.record_channels));
        for id in &self.record_sources {
            text.push_str(&format!("record_source = {id}\n"));
        }
        for f in &self.plugin_folders {
            text.push_str(&format!("plugin_folder = {}\n", f.display()));
        }
        std::fs::write(path, text)
    }
}

// ------------------------------------------------------------------- dialog

/// Two-column labelled grid on a notebook page.
struct Page {
    panel: Panel,
    grid: FlexGridSizer,
}

impl Page {
    fn new(book: &Notebook, title: &str) -> Self {
        let panel = Panel::builder(book).build();
        let grid = FlexGridSizer::builder(0, 2).with_gap(Size::new(8, 8)).build();
        grid.add_growable_col(1, 1);
        book.add_page(&panel, title, false, None);
        Page { panel, grid }
    }

    fn label(&self, text: &str) {
        let l = StaticText::builder(&self.panel).with_label(&format!("{text}:")).build();
        self.grid.add(&l, 0, SizerFlag::AlignCenterVertical, 0);
    }

    fn choice(&self, label: &str, options: &[String], selected: usize) -> Choice {
        self.label(label);
        let c = Choice::builder(&self.panel).with_choices(options.to_vec()).build();
        if !options.is_empty() {
            c.set_selection(selected.min(options.len() - 1) as u32);
        }
        c.set_accessibility_label(label);
        self.grid.add(&c, 1, SizerFlag::Expand, 0);
        c
    }

    fn number(&self, label: &str, min: f64, max: f64, value: f64, step: f64, digits: u32) -> crate::number::NumberField {
        self.label(label);
        let n = crate::number::NumberField::new(&self.panel, label, min, max, value, step, digits);
        self.grid.add(&n.text, 1, SizerFlag::Expand, 0);
        n
    }

    fn text(&self, label: &str, value: &str) -> TextCtrl {
        self.label(label);
        let t = TextCtrl::builder(&self.panel).with_value(value).build();
        t.set_accessibility_label(label);
        self.grid.add(&t, 1, SizerFlag::Expand, 0);
        t
    }

    fn list(&self, label: &str) -> ListBox {
        self.label(label);
        let l = ListBox::builder(&self.panel).with_size(Size::new(420, 120)).build();
        l.set_accessibility_label(label);
        self.grid.add(&l, 1, SizerFlag::Expand, 0);
        l
    }

    /// A button in the control column (its text is its label).
    fn button(&self, label: &str) -> Button {
        self.grid.add_spacer(0);
        let b = Button::builder(&self.panel).with_label(label).build();
        self.grid.add(&b, 1, SizerFlag::Left, 0);
        b
    }

    fn checkbox(&self, label: &str, value: bool) -> CheckBox {
        self.grid.add_spacer(0);
        let c = CheckBox::builder(&self.panel).with_label(label).build();
        c.set_value(value);
        self.grid.add(&c, 1, SizerFlag::Expand, 0);
        c
    }

    fn finish(&self) {
        let outer = BoxSizer::builder(Orientation::Vertical).build();
        outer.add_sizer(&self.grid, 1, SizerFlag::Expand | SizerFlag::All, 12);
        self.panel.set_sizer(outer, true);
    }
}

fn strings<I: IntoIterator<Item = S>, S: Into<String>>(i: I) -> Vec<String> {
    i.into_iter().map(Into::into).collect()
}

/// Show the Settings dialog; on OK apply and save.
pub fn show() {
    let Some((frame, cur, backends)) = with(|s| (s.frame, s.settings.clone(), s.speech.backends())) else { return };

    let dlg = Dialog::builder(&frame, "Settings").with_style(DialogStyle::DefaultDialogStyle).build();
    let book = Notebook::builder(&dlg).build();
    book.set_accessibility_label("Settings categories");

    // --- Playback
    let p = Page::new(&book, "Playback");
    let modes = strings(PlayMode::ALL.iter().map(|m| m.label()));
    let idx = |m: PlayMode| PlayMode::ALL.iter().position(|x| *x == m).unwrap_or(0);
    let play: Vec<Choice> = ["F2 plays", "F3 plays", "F4 plays"]
        .iter()
        .zip(cur.play)
        .map(|(l, m)| p.choice(l, &modes, idx(m)))
        .collect();
    let scan_labels = strings(SCAN_SPEEDS.iter().map(|s| format!("{s} times normal speed")));
    let scan = p.choice(
        "Rewind and fast forward speed",
        &scan_labels,
        SCAN_SPEEDS.iter().position(|s| *s == cur.scan_speed).unwrap_or(1),
    );
    let roll = p.number("Pre-roll and post-roll length (seconds)", 0.1, 30.0, cur.roll_secs, 0.5, 1);
    p.finish();

    // --- Behavior
    let p = Page::new(&book, "Behavior");
    let stop_moves = p.checkbox("Stopping moves the cursor to the playback position", cur.stop_moves_cursor);
    let reset_speed = p.checkbox("Stopping playback resets the varispeed to normal", cur.reset_speed_on_stop);
    let space_mode = p.choice(
        "Space and Enter keys",
        &[
            "Space pauses and resumes".to_string(),
            "Space plays and stops, Enter pauses and resumes".to_string(),
        ],
        // The keymap is the truth (Space/Enter can also be set there).
        with(|s| s.keymap.space_stops()).unwrap_or(cur.space_stops) as usize,
    );
    let chan_labels = strings(CHANNEL_PLAYBACK.iter().map(|c| c.2));
    let chan_play = p.choice(
        "Channels that aren't selected, during playback",
        &chan_labels,
        CHANNEL_PLAYBACK.iter().position(|c| c.0 == cur.channel_playback).unwrap_or(0),
    );
    let seek_audio = p.checkbox("Hear the audio when moving while stopped", cur.seek_audio);
    let seek_markers =
        p.checkbox("Also when moving the start and finish markers", cur.seek_audio_markers);
    let seek_labels = strings(SeekAudio::ALL.iter().map(|m| m.label()));
    let seek_mode = p.choice(
        "When moving while stopped, play",
        &seek_labels,
        SeekAudio::ALL.iter().position(|m| *m == cur.seek_audio_mode).unwrap_or(0),
    );
    let seek_ms = p.number(
        "Length of what you hear when moving (milliseconds)",
        SEEK_MS.0 as f64,
        SEEK_MS.1 as f64,
        cur.seek_audio_ms as f64,
        10.0,
        0,
    );
    let speed_min = p.number("Slowest varispeed (percent of normal speed)", SPEED_PCT.0, 100.0, cur.speed_min_pct, 5.0, 0);
    let speed_max = p.number("Fastest varispeed (percent of normal speed)", 100.0, SPEED_PCT.1, cur.speed_max_pct, 25.0, 0);
    let speed_step = p.number("Varispeed step", 0.01, 100.0, cur.speed_step, 0.5, 2);
    let unit_labels = strings(SpeedUnit::ALL.iter().map(|u| u.label()));
    let speed_unit = p.choice(
        "Varispeed step is in",
        &unit_labels,
        SpeedUnit::ALL.iter().position(|u| *u == cur.speed_step_unit).unwrap_or(0),
    );
    let presets_first = p.checkbox("Put the Presets list first in effect dialogs", cur.presets_first);
    p.finish();

    // --- Audio device
    let p = Page::new(&book, "Audio Device");
    let hosts = fastedit_engine::hosts();
    let mut host_names = vec!["System default".to_string()];
    host_names.extend(hosts.iter().map(|h| h.1.clone()));
    let host_sel = cur.device.host.as_ref().and_then(|h| hosts.iter().position(|x| &x.0 == h)).map_or(0, |i| i + 1);
    let host = p.choice("Audio system", &host_names, host_sel);
    let device = p.choice("Output device", &[], 0);
    let buf_labels =
        strings(BUFFERS_MS.iter().map(|ms| if *ms == 0 { "Device default".into() } else { format!("{ms} milliseconds") }));
    let buffer =
        p.choice("Buffer size", &buf_labels, BUFFERS_MS.iter().position(|b| *b == cur.device.buffer_ms).unwrap_or(0));
    p.finish();

    // Device list depends on the audio system; refill when it changes.
    let devices: std::rc::Rc<std::cell::RefCell<Vec<(String, String)>>> = Default::default();
    let fill_devices = {
        let (devices, hosts) = (devices.clone(), hosts.clone());
        move |host_index: usize, select: Option<&str>| {
            let host_id = host_index.checked_sub(1).and_then(|i| hosts.get(i)).map(|h| h.0.as_str());
            let list = fastedit_engine::output_devices(host_id);
            device.clear();
            device.append("System default");
            for (_, name) in &list {
                device.append(name);
            }
            let pos = select.and_then(|id| list.iter().position(|d| d.0 == id)).map_or(0, |i| i + 1);
            device.set_selection(pos as u32);
            *devices.borrow_mut() = list;
        }
    };
    fill_devices(host_sel, cur.device.device.as_deref());
    {
        let fill = fill_devices.clone();
        host.on_selection_changed(move |_| fill(host.get_selection().unwrap_or(0) as usize, None));
    }

    // --- Speech
    let p = Page::new(&book, "Speech");
    let speech_on = p.checkbox("Speak announcements", cur.speech_enabled);
    let mut backend_names = vec!["Automatic (best available)".to_string()];
    backend_names.extend(backends.iter().cloned());
    let backend_sel =
        cur.speech_backend.as_ref().and_then(|b| backends.iter().position(|x| x == b)).map_or(0, |i| i + 1);
    let backend = p.choice("Speech output", &backend_names, backend_sel);
    let speak_seek = p.checkbox("Speak the position when moving with the arrow keys", cur.speak_while_seeking);
    let speak_stop = p.checkbox("Speak the position when stopping with Escape or F8", cur.speak_on_stop);
    let speak_nudge =
        p.checkbox("Speak marker times when moving markers or extending the selection by key", cur.speak_marker_nudge);
    let speak_pause = p.checkbox("Say \"Paused\" when pausing with Space or F7", cur.speak_on_pause);
    let speak_speed = p.checkbox("Speak the playback speed when changing it (varispeed)", cur.speak_speed);
    let tf_labels = strings(TIME_FORMATS.iter().map(|t| t.2));
    let tf = p.choice(
        "Time format",
        &tf_labels,
        TIME_FORMATS.iter().position(|t| t.0 == cur.time_format).unwrap_or(0),
    );
    p.finish();

    // --- Editing
    let p = Page::new(&book, "Editing");
    let undo = p.number("Undo levels", 1.0, 10000.0, cur.undo_limit as f64, 10.0, 0);
    let fmt_labels: Vec<String> = SaveFormat::ALL.iter().map(|f| f.label()).collect();
    let save_fmt =
        p.choice("Default save format", &fmt_labels, SaveFormat::ALL.iter().position(|f| *f == cur.save_format).unwrap_or(1));
    let zoom_labels = strings(ZOOM_LEVELS.iter().map(|z| time::describe_step(*z)));
    let zoom = p.choice("Starting zoom step", &zoom_labels, cur.default_zoom);
    let remember_fx =
        p.checkbox("Effects open with the settings you last used (otherwise their defaults)", cur.remember_effect_settings);
    let show_dir = |d: &Option<PathBuf>| d.as_deref().map(|p| p.display().to_string()).unwrap_or_default();
    let open_dir = p.text("Open files from (blank for the system's choice)", &show_dir(&cur.open_dir));
    let browse_open = p.button("Browse for the open folder...");
    let save_dir = p.text("Save files to (blank for the system's choice)", &show_dir(&cur.save_dir));
    let browse_save = p.button("Browse for the save folder...");
    let remember_dirs = p.checkbox("Start in the folder last opened from or saved to", cur.remember_dirs);
    p.finish();
    for (button, field, title) in [
        (browse_open, open_dir, "Choose the folder to open files from"),
        (browse_save, save_dir, "Choose the folder to save files to"),
    ] {
        button.on_click(move |_| {
            let start = opt(&field.get_value()).unwrap_or_default();
            let d = DirDialog::builder(&dlg, title, &start).build();
            if d.show_modal() == ID_OK
                && let Some(path) = d.get_path()
            {
                field.set_value(&path);
            }
            field.set_focus();
        });
    }

    // --- Updates
    let p = Page::new(&book, "Updates");
    let check_updates = p.checkbox("Check for updates when FastEdit starts", cur.check_updates);
    let channel_labels = strings(Channel::ALL.iter().map(|c| c.label()));
    let channel =
        p.choice("Update channel", &channel_labels, Channel::ALL.iter().position(|c| *c == cur.update_channel).unwrap_or(0));
    p.finish();

    // --- Plugins
    let p = Page::new(&book, "Plugins");
    let folder_list = p.list("Plugin folders (the standard ones are always searched)");
    let add_folder = p.button("&Add Folder...");
    let remove_folder = p.button("&Remove Folder");
    let view_labels = strings(PluginView::ALL.iter().map(|m| m.label()));
    let plugin_view = p.choice(
        "Plugin effects open with",
        &view_labels,
        PluginView::ALL.iter().position(|m| *m == cur.plugin_view).unwrap_or(0),
    );
    p.finish();
    // Your folders, then the standard ones (marked, and not removable).
    let user_folders: std::rc::Rc<std::cell::RefCell<Vec<PathBuf>>> =
        std::rc::Rc::new(std::cell::RefCell::new(cur.plugin_folders.clone()));
    let standard = fastedit_plugins::default_folders();
    let fill_folders = {
        let (user_folders, standard) = (user_folders.clone(), standard.clone());
        move |select: usize| {
            let mut items: Vec<String> = user_folders.borrow().iter().map(|f| f.display().to_string()).collect();
            items.extend(standard.iter().map(|f| format!("{} (standard)", f.display())));
            let refs: Vec<&str> = items.iter().map(String::as_str).collect();
            folder_list.set_items(&refs);
            if !items.is_empty() {
                folder_list.set_selection(select.min(items.len() - 1) as u32, true);
            }
        }
    };
    fill_folders(0);
    {
        let (user_folders, fill) = (user_folders.clone(), fill_folders.clone());
        add_folder.on_click(move |_| {
            let d = DirDialog::builder(&dlg, "Choose a folder with plugins in it", "").build();
            if d.show_modal() == ID_OK
                && let Some(path) = d.get_path()
            {
                let path = PathBuf::from(path);
                let mut f = user_folders.borrow_mut();
                if !f.contains(&path) {
                    f.push(path);
                }
                let at = f.len() - 1;
                drop(f);
                fill(at);
            }
            folder_list.set_focus();
        });
    }
    {
        let (user_folders, fill) = (user_folders.clone(), fill_folders.clone());
        remove_folder.on_click(move |_| {
            let Some(i) = folder_list.get_selection().map(|i| i as usize) else { return };
            let n = user_folders.borrow().len();
            if i < n {
                let gone = user_folders.borrow_mut().remove(i);
                fill(i);
                with(|s| s.say(&format!("Removed {}", gone.display())));
            } else {
                with(|s| s.say("The standard plugin folders are always searched"));
            }
            folder_list.set_focus();
        });
    }

    // --- Advanced
    let p = Page::new(&book, "Advanced");
    let storage_labels = strings(Storage::ALL.iter().map(|m| m.label()));
    let storage = p.choice(
        "Sound data (applies to sounds opened or edited from now on)",
        &storage_labels,
        Storage::ALL.iter().position(|m| *m == cur.storage).unwrap_or(0),
    );
    let cache_folder = p.text(
        &format!("Disk cache folder (blank for {})", fastedit_core::storage::default_cache_dir().display()),
        &cur.cache_dir.as_deref().map(|d| d.display().to_string()).unwrap_or_default(),
    );
    let browse = p.button("Browse for the disk cache folder...");
    p.finish();
    browse.on_click(move |_| {
        let start = opt(&cache_folder.get_value())
            .map(PathBuf::from)
            .unwrap_or_else(fastedit_core::storage::default_cache_dir);
        let d = DirDialog::builder(&dlg, "Choose the disk cache folder", &start.display().to_string()).build();
        if d.show_modal() == ID_OK
            && let Some(path) = d.get_path()
        {
            cache_folder.set_value(&path);
        }
        cache_folder.set_focus();
    });

    // --- Buttons
    let root = BoxSizer::builder(Orientation::Vertical).build();
    root.add(&book, 1, SizerFlag::Expand | SizerFlag::All, 8);
    let row = BoxSizer::builder(Orientation::Horizontal).build();
    row.add_stretch_spacer(1);
    let ok = Button::builder(&dlg).with_id(ID_OK).with_label("OK").build();
    let cancel = Button::builder(&dlg).with_id(ID_CANCEL).with_label("Cancel").build();
    ok.set_default();
    row.add(&ok, 0, SizerFlag::Left, 4);
    row.add(&cancel, 0, SizerFlag::Left, 4);
    root.add_sizer(&row, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Bottom, 8);
    dlg.set_sizer_and_fit(root, true);
    dlg.centre();
    book.set_selection(0);
    play[0].set_focus();

    let accepted = dlg.show_modal() == ID_OK;
    if accepted {
        let sel = |c: &Choice| c.get_selection().unwrap_or(0) as usize;
        let host_i = sel(&host);
        let dev_i = sel(&device);
        let new = Settings {
            play: [0, 1, 2].map(|i| PlayMode::ALL[sel(&play[i])]),
            scan_speed: SCAN_SPEEDS[sel(&scan)],
            roll_secs: roll.value(),
            stop_moves_cursor: stop_moves.is_checked(),
            space_stops: sel(&space_mode) == 1,
            device: DeviceConfig {
                host: host_i.checked_sub(1).and_then(|i| hosts.get(i)).map(|h| h.0.clone()),
                device: dev_i.checked_sub(1).and_then(|i| devices.borrow().get(i).map(|d| d.0.clone())),
                buffer_ms: BUFFERS_MS[sel(&buffer)],
            },
            speech_enabled: speech_on.is_checked(),
            speech_backend: sel(&backend).checked_sub(1).and_then(|i| backends.get(i).cloned()),
            speak_while_seeking: speak_seek.is_checked(),
            speak_on_stop: speak_stop.is_checked(),
            speak_marker_nudge: speak_nudge.is_checked(),
            speak_on_pause: speak_pause.is_checked(),
            speak_speed: speak_speed.is_checked(),
            time_format: TIME_FORMATS[sel(&tf)].0,
            undo_limit: undo.value().round().max(1.0) as usize,
            save_format: SaveFormat::ALL[sel(&save_fmt)],
            default_zoom: sel(&zoom),
            check_updates: check_updates.is_checked(),
            update_channel: Channel::ALL[sel(&channel)],
            channel_playback: CHANNEL_PLAYBACK[sel(&chan_play)].0,
            seek_audio: seek_audio.is_checked(),
            seek_audio_markers: seek_markers.is_checked(),
            seek_audio_mode: SeekAudio::ALL[sel(&seek_mode)],
            seek_audio_ms: (seek_ms.value().round() as u32).clamp(SEEK_MS.0, SEEK_MS.1),
            remember_effect_settings: remember_fx.is_checked(),
            presets_first: presets_first.is_checked(),
            reset_speed_on_stop: reset_speed.is_checked(),
            storage: Storage::ALL[sel(&storage)],
            cache_dir: opt(&cache_folder.get_value()).map(PathBuf::from),
            plugin_folders: user_folders.borrow().clone(),
            plugin_view: PluginView::ALL[sel(&plugin_view)],
            speed_min_pct: speed_min.value().clamp(SPEED_PCT.0, 100.0),
            speed_max_pct: speed_max.value().clamp(100.0, SPEED_PCT.1),
            speed_step: speed_step.value().clamp(0.01, 100.0),
            speed_step_unit: SpeedUnit::ALL[sel(&speed_unit)],
            open_dir: opt(&open_dir.get_value()).map(PathBuf::from),
            save_dir: opt(&save_dir.get_value()).map(PathBuf::from),
            remember_dirs: remember_dirs.is_checked(),
            // Not in the dialog: kept as they were.
            last_open_dir: cur.last_open_dir.clone(),
            last_save_dir: cur.last_save_dir.clone(),
            record_sources: cur.record_sources.clone(),
            record_rate: cur.record_rate,
            record_channels: cur.record_channels,
        };
        dlg.destroy();
        let folders_changed = new.plugin_folders != cur.plugin_folders;
        with(|s| s.apply_settings(new));
        // New plugin folders: look in them now.
        if folders_changed {
            crate::plugins::scan_now(false);
        }
    } else {
        dlg.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fastedit_core::Audio;

    #[test]
    fn selected_channels_are_all_you_hear_by_default() {
        assert_eq!(Settings::default().channel_playback, ChannelPlayback::MuteUnselected);
    }

    #[test]
    fn file_dialogs_start_where_they_should() {
        let here = std::env::temp_dir();
        let gone = here.join("fastedit-no-such-folder-xyz");
        // Remembering, with a last folder that's there: that one.
        assert_eq!(start_dir(true, Some(&here), Some(&gone)), Some(here.clone()));
        // Not remembering: the default, if it exists; else the system's.
        assert_eq!(start_dir(false, Some(&gone), Some(&here)), Some(here.clone()));
        assert_eq!(start_dir(true, Some(&gone), Some(&gone)), None);
        assert_eq!(start_dir(true, None, None), None);
        assert!(Settings::default().remember_dirs);
    }

    #[test]
    fn marker_seek_audio_is_off_by_default() {
        assert!(!Settings::default().seek_audio_markers);
        assert!(!Settings::default().presets_first, "presets come last unless asked");
        assert!(!Settings::default().reset_speed_on_stop);
    }

    #[test]
    fn play_modes_resolve() {
        let mut d = Document::new(Audio::silence(1000, 1, 10_000), None);
        d.set_selection(2000, 4000);
        d.set_cursor(5000);
        assert_eq!(PlayMode::Selection.resolve(&d, 500), (2000, 2000..4000, false));
        assert_eq!(PlayMode::LoopSelection.resolve(&d, 500).2, true);
        assert_eq!(PlayMode::FromFinishMarker.resolve(&d, 500).1, 4000..10_000);
        assert_eq!(PlayMode::PrerollToCursor.resolve(&d, 500).1, 4500..5000);
        assert_eq!(PlayMode::AroundCursor.resolve(&d, 500).1, 4500..5500);
        d.set_selection(0, 0);
        assert_eq!(PlayMode::Selection.resolve(&d, 500).1, 5000..10_000);
    }

    #[test]
    fn sounds_stay_in_ram_by_default() {
        let s = Settings::default();
        assert_eq!(s.storage, Storage::Ram);
        assert_eq!(s.cache_dir, None);
        assert_eq!(cache_dir(&s), fastedit_core::storage::default_cache_dir());
        for m in Storage::ALL {
            assert_eq!(Storage::ALL.into_iter().find(|x| x.key() == m.key()), Some(m));
        }
    }

    #[test]
    fn play_mode_keys_roundtrip() {
        for m in PlayMode::ALL {
            assert_eq!(PlayMode::from_key(m.key()), Some(m));
        }
    }
}
