//! Editable keyboard map: every command (including each effect and Tools
//! item) has a stable id and can have any number of shortcuts. Presets:
//! GoldWave (FastEdit's default) and Sound Forge. Saved to `keys.ini` next to
//! `settings.ini`.
//!
//! All shortcuts are handled from the main window's char hook; menu items
//! show their shortcut in the label but are not wx accelerators, so a
//! remapped key can never also fire its old menu command.

use std::collections::HashMap;
use std::path::PathBuf;

use wxdragon::event::KeyboardEvent;
use wxdragon::prelude::*;

use crate::ids;

// ------------------------------------------------------------------ combos

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Combo {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// wx key code; letters are upper-case ASCII.
    pub key: i32,
}

/// Named keys: (name in files and menus, wx code, spoken name).
const NAMED: &[(&str, i32, &str)] = &[
    ("Left", WXK_LEFT, "Left arrow"),
    ("Right", WXK_RIGHT, "Right arrow"),
    ("Up", WXK_UP, "Up arrow"),
    ("Down", WXK_DOWN, "Down arrow"),
    ("Home", WXK_HOME, "Home"),
    ("End", WXK_END, "End"),
    ("PageUp", WXK_PAGEUP, "Page up"),
    ("PageDown", WXK_PAGEDOWN, "Page down"),
    ("Insert", WXK_INSERT, "Insert"),
    ("Delete", WXK_DELETE, "Delete"),
    ("Backspace", WXK_BACK, "Backspace"),
    ("Tab", WXK_TAB, "Tab"),
    ("Enter", WXK_RETURN, "Enter"),
    ("Space", WXK_SPACE, "Space"),
    ("Escape", WXK_ESCAPE, "Escape"),
    ("NumEnter", WXK_NUMPAD_ENTER, "Number pad Enter"),
    ("NumPlus", WXK_NUMPAD_ADD, "Number pad plus"),
    ("NumMinus", WXK_NUMPAD_SUBTRACT, "Number pad minus"),
    ("NumMultiply", WXK_NUMPAD_MULTIPLY, "Number pad star"),
    ("NumDivide", WXK_NUMPAD_DIVIDE, "Number pad slash"),
    ("NumDecimal", WXK_NUMPAD_DECIMAL, "Number pad decimal"),
];

/// Punctuation keys (by unshifted character) and their spoken names.
const PUNCT: &[(char, &str)] = &[
    ('[', "Left bracket"),
    (']', "Right bracket"),
    (',', "Comma"),
    ('.', "Period"),
    ('/', "Slash"),
    (';', "Semicolon"),
    ('\'', "Apostrophe"),
    ('-', "Minus"),
    ('=', "Equals"),
    ('`', "Grave"),
    ('\\', "Backslash"),
];

/// The number pad's navigation keys (Num Lock off) act as the ordinary
/// ones, so its arrows, Home/End, Page Up/Down, Insert and Delete work in
/// FastEdit; its 5 ("Begin" with Num Lock off) acts as Num5.
pub fn normalize_key(code: i32) -> i32 {
    match code {
        WXK_NUMPAD_LEFT => WXK_LEFT,
        WXK_NUMPAD_RIGHT => WXK_RIGHT,
        WXK_NUMPAD_UP => WXK_UP,
        WXK_NUMPAD_DOWN => WXK_DOWN,
        WXK_NUMPAD_HOME => WXK_HOME,
        WXK_NUMPAD_END => WXK_END,
        WXK_NUMPAD_PAGEUP => WXK_PAGEUP,
        WXK_NUMPAD_PAGEDOWN => WXK_PAGEDOWN,
        WXK_NUMPAD_INSERT => WXK_INSERT,
        WXK_NUMPAD_DELETE => WXK_DELETE,
        WXK_NUMPAD_BEGIN => WXK_NUMPAD5,
        other => other,
    }
}

fn is_modifier(code: i32) -> bool {
    // (WXK_RAW_CONTROL equals WXK_CONTROL except on macOS.)
    [WXK_SHIFT, WXK_CONTROL, WXK_RAW_CONTROL, WXK_ALT, WXK_WINDOWS_LEFT, WXK_WINDOWS_RIGHT, WXK_MENU].contains(&code)
}

impl Combo {
    pub fn new(ctrl: bool, alt: bool, shift: bool, key: i32) -> Self {
        let key = if (b'a' as i32..=b'z' as i32).contains(&key) { key - 32 } else { key };
        Self { ctrl, alt, shift, key }
    }

    /// The combo for a key-down event; `None` for a bare modifier key.
    pub fn from_event(k: &KeyboardEvent) -> Option<Self> {
        let code = normalize_key(k.get_key_code().unwrap_or(0));
        if code == 0 || is_modifier(code) {
            return None;
        }
        Some(Self::new(k.control_down(), k.alt_down(), k.shift_down(), code))
    }

    fn key_name(&self) -> Option<String> {
        let k = self.key;
        if let Some(n) = NAMED.iter().find(|n| n.1 == k) {
            return Some(n.0.to_string());
        }
        if (WXK_F1..=WXK_F24).contains(&k) {
            return Some(format!("F{}", k - WXK_F1 + 1));
        }
        if (WXK_NUMPAD0..=WXK_NUMPAD9).contains(&k) {
            return Some(format!("Num{}", k - WXK_NUMPAD0));
        }
        let c = char::from_u32(k as u32)?;
        (c.is_ascii_uppercase() || c.is_ascii_digit() || PUNCT.iter().any(|p| p.0 == c)).then(|| c.to_string())
    }

    /// "Ctrl+Shift+Left": the form used in keys.ini and menus.
    pub fn display(&self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s.push_str("Ctrl+");
        }
        if self.alt {
            s.push_str("Alt+");
        }
        if self.shift {
            s.push_str("Shift+");
        }
        s.push_str(&self.key_name().unwrap_or_else(|| format!("Key{}", self.key)));
        s
    }

    /// "Control+Shift+Left arrow": for speech.
    pub fn spoken(&self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s.push_str("Control+");
        }
        if self.alt {
            s.push_str("Alt+");
        }
        if self.shift {
            s.push_str("Shift+");
        }
        let k = self.key;
        let name = NAMED
            .iter()
            .find(|n| n.1 == k)
            .map(|n| n.2.to_string())
            .or_else(|| char::from_u32(k as u32).and_then(|c| PUNCT.iter().find(|p| p.0 == c)).map(|p| p.1.to_string()))
            .or_else(|| (WXK_NUMPAD0..=WXK_NUMPAD9).contains(&k).then(|| format!("Number pad {}", k - WXK_NUMPAD0)))
            .unwrap_or_else(|| self.display().rsplit('+').next().unwrap_or_default().to_string());
        s.push_str(&name);
        s
    }

    /// Parse "Ctrl+Shift+Left", "F2", "[", "Ctrl++"... (case-insensitive
    /// modifiers and named keys).
    pub fn parse(text: &str) -> Option<Self> {
        let t = text.trim();
        if t.is_empty() {
            return None;
        }
        let (mut ctrl, mut alt, mut shift) = (false, false, false);
        let mut rest = t;
        loop {
            let lower = rest.to_ascii_lowercase();
            let take = |p: &str| lower.starts_with(p) && rest.len() > p.len();
            if take("ctrl+") {
                ctrl = true;
                rest = &rest[5..];
            } else if take("control+") {
                ctrl = true;
                rest = &rest[8..];
            } else if take("alt+") {
                alt = true;
                rest = &rest[4..];
            } else if take("shift+") {
                shift = true;
                rest = &rest[6..];
            } else {
                break;
            }
        }
        let lower = rest.to_ascii_lowercase();
        let key = if let Some(n) = NAMED.iter().find(|n| n.0.eq_ignore_ascii_case(rest)) {
            n.1
        } else if let Some(n) = lower.strip_prefix("num").and_then(|d| d.parse::<i32>().ok()).filter(|d| (0..=9).contains(d)) {
            WXK_NUMPAD0 + n
        } else if let Some(n) = lower.strip_prefix('f').and_then(|d| d.parse::<i32>().ok()).filter(|d| (1..=24).contains(d)) {
            WXK_F1 + n - 1
        } else {
            let mut cs = rest.chars();
            let c = cs.next()?;
            if cs.next().is_some() {
                return None;
            }
            let c = c.to_ascii_uppercase();
            if !(c.is_ascii_uppercase() || c.is_ascii_digit() || PUNCT.iter().any(|p| p.0 == c)) {
                return None;
            }
            c as i32
        };
        Some(Self::new(ctrl, alt, shift, key))
    }
}

// ---------------------------------------------------------------- commands

/// What a command does when its key is pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Same as choosing this menu item.
    Menu(Id),
    /// Handled directly by `keys::run_key_action`.
    Key(KeyAction),
}

/// How far a move or selection extension goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Amount {
    /// Zoom steps (negative = back).
    Steps(i32),
    /// Samples (negative = back).
    Samples(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    /// Move the cursor (or playback) by an amount.
    Seek(Amount),
    /// Extend the selection from the cursor by an amount.
    Extend(Amount),
    SelectToStart,
    SelectToEnd,
    HalveSelection,
    DoubleSelection,
    ShiftSelectionBack,
    ShiftSelectionForward,
    ToggleSelection,
    CursorOtherEnd,
    SpeedUp,
    SpeedDown,
    PlayPreroll,
    /// Toggle play/stop using play button N (0-2), GoldWave's Ctrl/Shift+Space.
    PlayToggle(u8),
    /// Play a few seconds (the pre-roll length) up to the start / finish marker.
    PlayUpToStart,
    PlayUpToFinish,
    PlayFromFinish,
    /// Move the start / finish marker by this many steps.
    NudgeStartBy(i32),
    NudgeEndBy(i32),
    StartToBeginning,
    StartToFinish,
    FinishToStart,
    FinishToEnd,
    StoreSelection,
    RecallSelection,
    PasteAtBeginning,
    PasteAtEnd,
    PasteAtFinish,
    Overwrite,
    ReplaceSelection,
    PlaySel,
    PlayCursor,
    PlayAll,
    PlayLoop,
    PlayPause,
    PlayStop,
    ScanBack,
    ScanForward,
    NormalPlay,
    SeekBack,
    SeekForward,
    CursorHome,
    CursorEnd,
    CursorSelStart,
    CursorSelEnd,
    NudgeStartBack,
    NudgeStartForward,
    NudgeEndBack,
    NudgeEndForward,
}

#[derive(Debug, Clone)]
pub struct Command {
    pub id: String,
    /// Plain name, for speech and the shortcuts editor.
    pub name: String,
    pub category: &'static str,
    pub action: Action,
}

/// (id, name, category, action) for the fixed commands, in editor order.
fn fixed() -> Vec<(&'static str, &'static str, &'static str, Action)> {
    use Action::{Key, Menu};
    use KeyAction::*;
    vec![
        ("new", "New sound", "File", Menu(ids::NEW)),
        ("open", "Open", "File", Menu(ids::OPEN)),
        ("save", "Save", "File", Menu(ids::SAVE)),
        ("save_as", "Save as", "File", Menu(ids::SAVE_AS)),
        ("save_selection_as", "Save selection as", "File", Menu(ids::SAVE_SELECTION_AS)),
        ("close", "Close the sound", "File", Menu(ids::CLOSE)),
        ("close_all", "Close all sounds", "File", Menu(ids::CLOSE_ALL)),
        ("exit", "Exit", "File", Menu(ids::EXIT)),
        ("undo", "Undo", "Edit", Menu(ids::UNDO)),
        ("redo", "Redo", "Edit", Menu(ids::REDO)),
        ("cut", "Cut", "Edit", Menu(ids::CUT)),
        ("copy", "Copy", "Edit", Menu(ids::COPY)),
        ("paste", "Paste", "Edit", Menu(ids::PASTE)),
        ("mix_paste", "Mix paste", "Edit", Menu(ids::MIX_PASTE)),
        ("paste_new", "Paste as a new sound", "Edit", Menu(ids::PASTE_NEW)),
        ("crossfade", "Crossfade with the clipboard", "Edit", Menu(ids::CROSSFADE)),
        ("playback_rate", "Change the playback rate", "Effects", Menu(ids::PLAYBACK_RATE)),
        ("resample", "Resample", "Effects", Menu(ids::RESAMPLE)),
        ("paste_at_beginning", "Paste at the beginning", "Edit", Key(PasteAtBeginning)),
        ("paste_at_end", "Paste at the end", "Edit", Key(PasteAtEnd)),
        ("paste_at_finish", "Paste at the finish marker", "Edit", Key(PasteAtFinish)),
        ("overwrite", "Overwrite from the start marker with the clipboard", "Edit", Key(Overwrite)),
        ("replace", "Replace the selection with the clipboard", "Edit", Key(ReplaceSelection)),
        ("delete", "Delete the selection", "Edit", Menu(ids::DELETE)),
        ("trim", "Trim to selection", "Edit", Menu(ids::TRIM)),
        ("select_all", "Select all", "Edit", Menu(ids::SELECT_ALL)),
        ("select_none", "Select none", "Edit", Menu(ids::SELECT_NONE)),
        ("mark_start", "Set start marker", "Edit", Menu(ids::MARK_START)),
        ("mark_end", "Set finish marker", "Edit", Menu(ids::MARK_END)),
        ("set_markers", "Set markers", "Edit", Menu(ids::SET_MARKERS)),
        ("extend_back", "Extend selection back one step", "Selection", Key(Extend(Amount::Steps(-1)))),
        ("extend_forward", "Extend selection forward one step", "Selection", Key(Extend(Amount::Steps(1)))),
        ("extend_back_big", "Extend selection back ten steps", "Selection", Key(Extend(Amount::Steps(-10)))),
        ("extend_forward_big", "Extend selection forward ten steps", "Selection", Key(Extend(Amount::Steps(10)))),
        ("extend_back_far", "Extend selection back a hundred steps", "Selection", Key(Extend(Amount::Steps(-100)))),
        ("extend_forward_far", "Extend selection forward a hundred steps", "Selection", Key(Extend(Amount::Steps(100)))),
        ("extend_sample_back", "Extend selection back one sample", "Selection", Key(Extend(Amount::Samples(-1)))),
        ("extend_sample_forward", "Extend selection forward one sample", "Selection", Key(Extend(Amount::Samples(1)))),
        ("extend10_back", "Extend selection back ten samples", "Selection", Key(Extend(Amount::Samples(-10)))),
        ("extend10_forward", "Extend selection forward ten samples", "Selection", Key(Extend(Amount::Samples(10)))),
        ("select_to_start", "Select from the cursor to the start", "Selection", Key(SelectToStart)),
        ("select_to_end", "Select from the cursor to the end", "Selection", Key(SelectToEnd)),
        ("sel_halve", "Halve the selection", "Selection", Key(HalveSelection)),
        ("sel_double", "Double the selection", "Selection", Key(DoubleSelection)),
        ("sel_shift_back", "Move the selection back by its length", "Selection", Key(ShiftSelectionBack)),
        ("sel_shift_forward", "Move the selection forward by its length", "Selection", Key(ShiftSelectionForward)),
        ("select_toggle", "Clear or restore the selection", "Selection", Key(ToggleSelection)),
        ("store_selection", "Store the selection", "Selection", Key(StoreSelection)),
        ("recall_selection", "Recall the stored selection", "Selection", Key(RecallSelection)),
        ("insert_silence", "Insert silence", "Edit", Menu(ids::INSERT_SILENCE)),
        ("next_channel", "Select the next channel", "Channels", Menu(ids::NEXT_CHANNEL)),
        ("prev_channel", "Select the previous channel", "Channels", Menu(ids::PREV_CHANNEL)),
        ("all_channels", "Select all channels", "Channels", Menu(ids::ALL_CHANNELS)),
        ("select_channels", "Choose channels", "Channels", Menu(ids::SELECT_CHANNELS)),
        ("loop_set", "Set the loop points to the selection", "Loop points", Menu(ids::LOOP_SET)),
        ("loop_select", "Select the loop", "Loop points", Menu(ids::LOOP_SELECT)),
        ("loop_remove", "Remove the loop points", "Loop points", Menu(ids::LOOP_REMOVE)),
        ("play1", "Play button 1 (set in Settings)", "Playback", Menu(ids::PLAY1)),
        ("play2", "Play button 2 (set in Settings)", "Playback", Menu(ids::PLAY2)),
        ("play3", "Play button 3 (set in Settings)", "Playback", Menu(ids::PLAY3)),
        ("play_sel", "Play the selection", "Playback", Key(PlaySel)),
        ("play_cursor", "Play from the cursor", "Playback", Key(PlayCursor)),
        ("play_all", "Play the whole sound", "Playback", Key(PlayAll)),
        ("play_loop", "Loop the selection", "Playback", Key(PlayLoop)),
        ("play_pause", "Play or pause", "Playback", Key(PlayPause)),
        ("play_stop", "Play or stop", "Playback", Key(PlayStop)),
        ("pause", "Pause", "Playback", Menu(ids::PAUSE)),
        ("stop", "Stop", "Playback", Menu(ids::STOP)),
        ("record_new", "Record into a new sound, or stop recording", "Recording", Menu(ids::RECORD_NEW)),
        ("record", "Record into this sound at the cursor, or stop recording", "Recording", Menu(ids::RECORD)),
        ("record_stop", "Stop recording", "Recording", Menu(ids::RECORD_STOP)),
        ("record_pause", "Pause or resume recording", "Recording", Menu(ids::RECORD_PAUSE)),
        ("record_time", "Speak the recording time", "Recording", Menu(ids::RECORD_TIME)),
        ("record_setup", "Recording setup", "Recording", Menu(ids::RECORD_SETUP)),
        ("scan_back", "Rewind (hold)", "Playback", Key(ScanBack)),
        ("scan_forward", "Fast forward (hold)", "Playback", Key(ScanForward)),
        ("normal_play", "Normal speed play", "Playback", Key(NormalPlay)),
        ("play_preroll", "Play up to the cursor with pre-roll", "Playback", Key(PlayPreroll)),
        ("play_toggle1", "Play or stop with play button 1", "Playback", Key(PlayToggle(0))),
        ("play_toggle2", "Play or stop with play button 2", "Playback", Key(PlayToggle(1))),
        ("play_toggle3", "Play or stop with play button 3", "Playback", Key(PlayToggle(2))),
        ("play_to_start", "Play up to the start marker", "Playback", Key(PlayUpToStart)),
        ("play_to_finish", "Play up to the finish marker", "Playback", Key(PlayUpToFinish)),
        ("play_from_finish", "Play from the finish marker to the end", "Playback", Key(PlayFromFinish)),
        ("speed_up", "Varispeed faster", "Playback", Key(SpeedUp)),
        ("speed_down", "Varispeed slower", "Playback", Key(SpeedDown)),
        ("goto", "Go to time", "Navigation", Menu(ids::GOTO)),
        ("seek_audio", "Hear the audio when moving while stopped, on or off", "Navigation", Menu(ids::SEEK_AUDIO)),
        ("seek_back", "Move back one step", "Navigation", Key(SeekBack)),
        ("seek_forward", "Move forward one step", "Navigation", Key(SeekForward)),
        ("seek_back_big", "Move back ten steps", "Navigation", Key(Seek(Amount::Steps(-10)))),
        ("seek_forward_big", "Move forward ten steps", "Navigation", Key(Seek(Amount::Steps(10)))),
        ("seek_back_far", "Move back a hundred steps", "Navigation", Key(Seek(Amount::Steps(-100)))),
        ("seek_forward_far", "Move forward a hundred steps", "Navigation", Key(Seek(Amount::Steps(100)))),
        ("sample_back", "Move back one sample", "Navigation", Key(Seek(Amount::Samples(-1)))),
        ("sample_forward", "Move forward one sample", "Navigation", Key(Seek(Amount::Samples(1)))),
        ("samples10_back", "Move back ten samples", "Navigation", Key(Seek(Amount::Samples(-10)))),
        ("samples10_forward", "Move forward ten samples", "Navigation", Key(Seek(Amount::Samples(10)))),
        ("cursor_home", "Go to the start of the sound", "Navigation", Key(CursorHome)),
        ("cursor_end", "Go to the end of the sound", "Navigation", Key(CursorEnd)),
        ("cursor_sel_start", "Go to the start marker", "Navigation", Key(CursorSelStart)),
        ("cursor_sel_end", "Go to the finish marker", "Navigation", Key(CursorSelEnd)),
        ("cursor_sel_other", "Go to the other end of the selection", "Navigation", Key(CursorOtherEnd)),
        ("nudge_start_back", "Move the start marker back one step", "Navigation", Key(NudgeStartBack)),
        ("nudge_start_back_page", "Move the start marker back ten steps", "Navigation", Key(NudgeStartBy(-10))),
        ("nudge_start_forward_page", "Move the start marker forward ten steps", "Navigation", Key(NudgeStartBy(10))),
        ("nudge_end_back_page", "Move the finish marker back ten steps", "Navigation", Key(NudgeEndBy(-10))),
        ("nudge_end_forward_page", "Move the finish marker forward ten steps", "Navigation", Key(NudgeEndBy(10))),
        ("start_to_beginning", "Start marker to the beginning", "Navigation", Key(StartToBeginning)),
        ("start_to_finish", "Start marker to the finish marker", "Navigation", Key(StartToFinish)),
        ("finish_to_start", "Finish marker to the start marker", "Navigation", Key(FinishToStart)),
        ("finish_to_end", "Finish marker to the end", "Navigation", Key(FinishToEnd)),
        ("nudge_start_forward", "Move the start marker forward one step", "Navigation", Key(NudgeStartForward)),
        ("nudge_end_back", "Move the finish marker back one step", "Navigation", Key(NudgeEndBack)),
        ("nudge_end_forward", "Move the finish marker forward one step", "Navigation", Key(NudgeEndForward)),
        ("zoom_in", "Smaller step (zoom in)", "Navigation", Menu(ids::ZOOM_IN)),
        ("zoom_out", "Larger step (zoom out)", "Navigation", Menu(ids::ZOOM_OUT)),
        ("speak_position", "Speak position", "Information", Menu(ids::SPEAK_POSITION)),
        ("speak_start", "Speak start marker", "Information", Menu(ids::SPEAK_START)),
        ("speak_finish", "Speak finish marker", "Information", Menu(ids::SPEAK_END)),
        ("speak_length", "Speak selection length", "Information", Menu(ids::SPEAK_LENGTH)),
        ("speak_info", "Speak sound information", "Information", Menu(ids::SPEAK_INFO)),
        ("speak_peak", "Speak selection peak level", "Information", Menu(ids::SPEAK_PEAK)),
        ("repeat_effect", "Repeat last effect", "Effects", Menu(ids::REPEAT_EFFECT)),
        ("reopen_effect", "Reopen last effect", "Effects", Menu(ids::REOPEN_EFFECT)),
        ("settings", "Settings", "Options", Menu(ids::SETTINGS)),
        ("keymap", "Keyboard shortcuts", "Options", Menu(ids::KEYMAP)),
        ("next_sound", "Next sound", "Window", Menu(ids::NEXT_SOUND)),
        ("prev_sound", "Previous sound", "Window", Menu(ids::PREV_SOUND)),
        ("sound1", "Switch to sound 1", "Window", Menu(ids::SOUND_BASE)),
        ("sound2", "Switch to sound 2", "Window", Menu(ids::SOUND_BASE + 1)),
        ("sound3", "Switch to sound 3", "Window", Menu(ids::SOUND_BASE + 2)),
        ("sound4", "Switch to sound 4", "Window", Menu(ids::SOUND_BASE + 3)),
        ("sound5", "Switch to sound 5", "Window", Menu(ids::SOUND_BASE + 4)),
        ("sound6", "Switch to sound 6", "Window", Menu(ids::SOUND_BASE + 5)),
        ("sound7", "Switch to sound 7", "Window", Menu(ids::SOUND_BASE + 6)),
        ("sound8", "Switch to sound 8", "Window", Menu(ids::SOUND_BASE + 7)),
        ("sound9", "Switch to sound 9", "Window", Menu(ids::SOUND_BASE + 8)),
        ("keys_help", "Keyboard help", "Help", Menu(ids::KEYS_HELP)),
        ("check_updates", "Check for updates", "Help", Menu(ids::CHECK_UPDATES)),
        ("about", "About FastEdit", "Help", Menu(ids::ABOUT)),
    ]
}

/// Commands that are keys rather than menu items (`Action::Key`), each of
/// which also gets a menu item at `ids::KEY_CMD_BASE` + its index here.
/// Hold-to-scan is left out: it ends when its key comes up, which a menu
/// can't do.
pub fn key_commands() -> Vec<(&'static str, KeyAction)> {
    fixed()
        .into_iter()
        .filter_map(|(id, _, _, a)| match a {
            Action::Key(KeyAction::ScanBack | KeyAction::ScanForward) => None,
            Action::Key(k) => Some((id, k)),
            Action::Menu(_) => None,
        })
        .collect()
}

/// The menu item that runs command `c`, if any.
pub fn menu_id(c: &Command) -> Option<Id> {
    match c.action {
        Action::Menu(id) => Some(id),
        Action::Key(_) => {
            key_commands().iter().position(|(id, _)| *id == c.id).map(|i| ids::KEY_CMD_BASE + i as Id)
        }
    }
}

/// Every command: the fixed ones, then each effect ("effect:<id>"), each
/// generator ("tool:<id>"), text to speech ("tts") and DTMF tones ("dtmf").
pub fn commands() -> Vec<Command> {
    let mut v: Vec<Command> = fixed()
        .into_iter()
        .map(|(id, name, category, action)| Command { id: id.into(), name: name.into(), category, action })
        .collect();
    // View > Zoom Step: one command per level, and a custom step.
    for (i, step) in fastedit_core::time::ZOOM_LEVELS.iter().enumerate() {
        v.push(Command {
            id: format!("zoom_set_{}", fastedit_core::time::step_key(*step)),
            name: format!("Set the zoom step to {}", fastedit_core::time::describe_step(*step)),
            category: "Navigation",
            action: Action::Menu(ids::ZOOM_SET_BASE + i as i32),
        });
    }
    v.push(Command {
        id: "zoom_custom".into(),
        name: "Set a custom zoom step".into(),
        category: "Navigation",
        action: Action::Menu(ids::ZOOM_CUSTOM),
    });
    for (i, e) in fastedit_dsp::registry().iter().enumerate() {
        v.push(Command {
            id: format!("effect:{}", e.id()),
            name: e.plain_name().trim_end_matches("...").to_string(),
            category: "Effects",
            action: Action::Menu(ids::EFFECT_BASE + i as i32),
        });
    }
    for (i, g) in fastedit_dsp::generators().iter().enumerate() {
        v.push(Command {
            id: format!("tool:{}", g.id()),
            name: g.plain_name().trim_end_matches("...").to_string(),
            category: "Tools",
            action: Action::Menu(ids::GENERATOR_BASE + i as i32),
        });
    }
    v.push(Command { id: "tts".into(), name: "Text to speech".into(), category: "Tools", action: Action::Menu(ids::TEXT_TO_SPEECH) });
    v.push(Command { id: "dtmf".into(), name: "DTMF tones".into(), category: "Tools", action: Action::Menu(ids::DTMF) });
    v.push(Command {
        id: "plugin_scan".into(),
        name: "Scan for plugins".into(),
        category: "Plugins",
        action: Action::Menu(ids::PLUGIN_SCAN),
    });
    v.push(Command {
        id: "plugin_rescan".into(),
        name: "Rescan all plugins".into(),
        category: "Plugins",
        action: Action::Menu(ids::PLUGIN_RESCAN),
    });
    // Each plugin found, keyed by format and the plugin's own id so a
    // shortcut follows it across rescans and updates.
    for (i, p) in crate::plugins::list().iter().enumerate() {
        v.push(Command {
            id: crate::plugins::command_id(p),
            name: p.label(),
            category: "Plugins",
            action: Action::Menu(ids::PLUGIN_BASE + i as i32),
        });
    }
    v
}

// ----------------------------------------------------------------- presets

pub const PRESETS: [(&str, &str); 2] = [("goldwave", "GoldWave"), ("soundforge", "Sound Forge")];

/// GoldWave's defaults (from GoldWave.exe's built-in shortcut table, which
/// matches its manual's Appendix B), plus FastEdit's own keys where the user
/// asked for them: Up/Down zoom (GoldWave: Shift+Up/Down, also bound), Space
/// play/pause (GoldWave: play/stop; switch in Settings), 1-6 speech info,
/// Ctrl+Left/Right to the markers, Ctrl+Comma Settings.
const GOLDWAVE: &[(&str, &[&str])] = &[
    ("new", &["Ctrl+N"]),
    ("open", &["Ctrl+O"]),
    ("save", &["Ctrl+S"]),
    ("save_as", &["Ctrl+Shift+S"]),
    ("close", &["Ctrl+F4"]),
    ("close_all", &["Ctrl+Shift+F4"]),
    ("exit", &["Alt+F4"]),
    ("undo", &["Ctrl+Z"]),
    ("redo", &["Ctrl+Y"]),
    ("cut", &["Ctrl+X"]),
    ("copy", &["Ctrl+C"]),
    ("paste", &["Ctrl+V"]),
    ("paste_new", &["Ctrl+P"]),
    ("mix_paste", &["Ctrl+M"]),
    ("delete", &["Delete"]),
    ("trim", &["Ctrl+T"]),
    ("select_all", &["Ctrl+A"]),
    ("select_none", &["Ctrl+Shift+A"]),
    ("mark_start", &["["]),
    ("mark_end", &["]"]),
    ("set_markers", &["Shift+E"]),
    ("overwrite", &["Ctrl+K"]),
    ("paste_at_beginning", &["Ctrl+B"]),
    ("paste_at_end", &["Ctrl+E"]),
    ("paste_at_finish", &["Ctrl+F"]),
    ("store_selection", &["Shift+M"]),
    ("recall_selection", &["Shift+R"]),
    ("insert_silence", &["Ctrl+I", "Ctrl+Shift+I"]),
    ("effect:silence", &["Ctrl+0"]),
    ("effect:trim_silence", &["Ctrl+Backspace"]),
    ("repeat_effect", &["Ctrl+R"]),
    // GoldWave's manual: F9 records in a new file, Ctrl+F9 in the active
    // file, Ctrl+F8 / Ctrl+F7 stop and pause recording.
    ("record_new", &["F9"]),
    ("record", &["Ctrl+F9"]),
    ("record_stop", &["Ctrl+F8"]),
    ("record_pause", &["Ctrl+F7"]),
    ("record_setup", &["Shift+F9"]),
    ("reopen_effect", &["Ctrl+Shift+R"]),
    ("play1", &["F2"]),
    ("play2", &["F3"]),
    ("play3", &["F4"]),
    ("play_pause", &["Space"]),
    ("play_toggle1", &["Ctrl+Space"]),
    ("play_toggle2", &["Shift+Space"]),
    ("play_to_start", &["Shift+["]),
    ("play_to_finish", &["Shift+]"]),
    ("play_sel", &["Ctrl+["]),
    ("play_from_finish", &["Ctrl+]"]),
    ("speed_down", &["Shift+J"]),
    ("speed_up", &["Shift+L"]),
    ("pause", &["F7"]),
    ("stop", &["F8", "Escape"]),
    ("scan_back", &["F5", "J"]),
    ("scan_forward", &["F6", "L"]),
    ("normal_play", &["K", "Shift+K"]),
    ("goto", &["Ctrl+G"]),
    ("seek_back", &["Left"]),
    ("seek_forward", &["Right"]),
    ("seek_back_big", &["PageUp"]),
    ("seek_forward_big", &["PageDown"]),
    ("cursor_home", &["Ctrl+Home"]),
    ("cursor_end", &["Ctrl+End"]),
    ("cursor_sel_start", &["Home", "Ctrl+Left"]),
    ("cursor_sel_end", &["End", "Ctrl+Right"]),
    ("nudge_start_back", &["Shift+Left"]),
    ("nudge_start_forward", &["Shift+Right"]),
    ("nudge_end_back", &["Ctrl+Shift+Left"]),
    ("nudge_end_forward", &["Ctrl+Shift+Right"]),
    ("nudge_start_back_page", &["Shift+PageUp"]),
    ("nudge_start_forward_page", &["Shift+PageDown"]),
    ("nudge_end_back_page", &["Ctrl+Shift+PageUp"]),
    ("nudge_end_forward_page", &["Ctrl+Shift+PageDown"]),
    ("start_to_beginning", &["Shift+Home"]),
    ("start_to_finish", &["Shift+End"]),
    ("finish_to_start", &["Ctrl+Shift+Home"]),
    ("finish_to_end", &["Ctrl+Shift+End"]),
    ("zoom_in", &["Up", "Shift+Up"]),
    ("zoom_out", &["Down", "Shift+Down"]),
    ("speak_position", &["1"]),
    ("speak_start", &["2"]),
    ("speak_finish", &["3"]),
    ("speak_length", &["4"]),
    ("speak_info", &["5"]),
    ("speak_peak", &["6"]),
    ("settings", &["Ctrl+,", "F11"]),
    ("next_sound", &["Ctrl+Tab", "Ctrl+F6"]),
    ("prev_sound", &["Ctrl+Shift+Tab", "Ctrl+Shift+F6"]),
    // Sound Forge's channel stepping, which the user prefers to GoldWave's.
    ("next_channel", &["Tab"]),
    ("prev_channel", &["Shift+Tab"]),
    ("seek_audio", &["/"]),
    ("keys_help", &["F1"]),
];

/// Sound Forge Pro's defaults, mapped onto FastEdit's commands (from the
/// Sound Forge keyboard reference). Commands Sound Forge has no default for
/// keep FastEdit's keys where they don't clash (speech info, settings).
const SOUNDFORGE: &[(&str, &[&str])] = &[
    ("new", &["Ctrl+N", "Ctrl+Shift+N"]),
    // Sound Forge's own record key is Ctrl+R; F9 / Shift+F9 as in GoldWave.
    ("record_new", &["F9"]),
    ("record", &["Ctrl+F9", "Ctrl+R"]),
    ("record_stop", &["Ctrl+F8"]),
    ("record_pause", &["Ctrl+F7"]),
    ("record_setup", &["Shift+F9"]),
    ("open", &["Ctrl+O", "Ctrl+Alt+F2"]),
    ("save", &["Ctrl+S", "Alt+Shift+F2"]),
    ("save_as", &["Ctrl+Shift+S", "Alt+F2"]),
    ("close", &["Ctrl+W", "Ctrl+F4"]),
    ("exit", &["Alt+F4"]),
    ("undo", &["Ctrl+Z", "Alt+Backspace"]),
    ("redo", &["Ctrl+Shift+Z"]),
    ("cut", &["Ctrl+X"]),
    ("copy", &["Ctrl+C", "Ctrl+Insert"]),
    ("paste", &["Ctrl+V", "Shift+Insert"]),
    ("paste_new", &["Ctrl+E"]),
    ("mix_paste", &["Ctrl+M"]),
    ("delete", &["Delete"]),
    ("trim", &["Ctrl+T"]),
    ("select_all", &["Ctrl+A"]),
    ("select_toggle", &["S", "/"]),
    ("mark_start", &["I"]),
    ("mark_end", &["O"]),
    ("set_markers", &["Ctrl+Shift+D"]),
    ("repeat_effect", &["Ctrl+Y", "F4"]),
    ("reopen_effect", &["Ctrl+Shift+R"]),
    ("goto", &["Ctrl+G"]),
    ("play_stop", &["Space", "F12"]),
    ("play_all", &["Shift+Space", "Shift+F12"]),
    ("play_pause", &["Enter", "Ctrl+F12"]),
    ("play_loop", &["Q"]),
    ("stop", &["Escape"]),
    ("scan_back", &["J"]),
    ("scan_forward", &["L"]),
    ("pause", &["K"]),
    ("speed_up", &["F3"]),
    ("speed_down", &["Shift+F3"]),
    ("play_preroll", &["Ctrl+Shift+K"]),
    ("seek_back", &["Left"]),
    ("seek_forward", &["Right"]),
    ("seek_back_big", &["PageUp"]),
    ("seek_forward_big", &["PageDown"]),
    ("seek_back_far", &["Ctrl+PageUp"]),
    ("seek_forward_far", &["Ctrl+PageDown"]),
    ("sample_back", &["Ctrl+Alt+Left", "NumMinus"]),
    ("sample_forward", &["Ctrl+Alt+Right", "NumPlus"]),
    ("samples10_back", &["Ctrl+NumMinus"]),
    ("samples10_forward", &["Ctrl+NumPlus"]),
    ("extend_back", &["Shift+Left"]),
    ("extend_forward", &["Shift+Right"]),
    ("extend_back_big", &["Shift+PageUp"]),
    ("extend_forward_big", &["Shift+PageDown"]),
    ("extend_back_far", &["Ctrl+Shift+PageUp"]),
    ("extend_forward_far", &["Ctrl+Shift+PageDown"]),
    ("extend_sample_back", &["Ctrl+Alt+Shift+Left", "Shift+NumMinus"]),
    ("extend_sample_forward", &["Ctrl+Alt+Shift+Right", "Shift+NumPlus"]),
    ("extend10_back", &["Ctrl+Shift+NumMinus"]),
    ("extend10_forward", &["Ctrl+Shift+NumPlus"]),
    ("select_to_start", &["Ctrl+Shift+Home", "Ctrl+Shift+Left", "Shift+Home"]),
    ("select_to_end", &["Ctrl+Shift+End", "Ctrl+Shift+Right", "Shift+End"]),
    ("sel_halve", &[";"]),
    ("sel_double", &["'"]),
    ("sel_shift_back", &["Shift+,"]),
    ("sel_shift_forward", &["Shift+."]),
    ("cursor_sel_other", &["Num5"]),
    ("zoom_in", &["Up"]),
    ("zoom_out", &["Down"]),
    ("cursor_home", &["Ctrl+Home", "Ctrl+Left"]),
    ("cursor_end", &["Ctrl+End", "Ctrl+Right"]),
    ("cursor_sel_start", &["Home"]),
    ("cursor_sel_end", &["End"]),
    ("speak_position", &["1"]),
    ("speak_start", &["2"]),
    ("speak_finish", &["3"]),
    ("speak_length", &["4"]),
    ("speak_info", &["5", "Alt+Enter"]),
    ("speak_peak", &["6"]),
    ("settings", &["Ctrl+,"]),
    ("next_sound", &["Ctrl+Tab", "Ctrl+F6"]),
    ("prev_sound", &["Ctrl+Shift+Tab", "Ctrl+Shift+F6"]),
    // "Switch the selection through the channels".
    ("next_channel", &["Tab"]),
    ("prev_channel", &["Shift+Tab"]),
    // Slash is Sound Forge's selection toggle; seek audio gets Shift+Slash.
    ("seek_audio", &["Shift+/"]),
    ("keys_help", &["F1"]),
];

/// (preset, command, keys) that an older version of a preset bound and has
/// since given to a newer command. A saved keys.ini from then still has
/// them; on load they move to the newer command (see `Keymap::parse`).
const MOVED_DEFAULTS: &[(&str, &str, &[&str])] = &[
    // Sound Forge's S and / toggle the selection; they first meant Select None.
    ("soundforge", "select_none", &["S", "/"]),
];

// ------------------------------------------------------------------ keymap

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    /// Preset this map started from (for the editor's Preset list).
    pub preset: String,
    binds: HashMap<String, Vec<Combo>>,
}

impl Keymap {
    fn table(name: &str) -> &'static [(&'static str, &'static [&'static str])] {
        if name == "soundforge" { SOUNDFORGE } else { GOLDWAVE }
    }

    pub fn preset(name: &str) -> Self {
        let table = Self::table(name);
        let mut binds: HashMap<String, Vec<Combo>> = HashMap::new();
        for (cmd, keys) in table {
            binds.insert(cmd.to_string(), keys.iter().filter_map(|k| Combo::parse(k)).collect());
        }
        Keymap { preset: if name == "soundforge" { name.into() } else { "goldwave".into() }, binds }
    }

    pub fn keys(&self, cmd: &str) -> &[Combo] {
        self.binds.get(cmd).map_or(&[], Vec::as_slice)
    }

    /// The command bound to `combo`, if any.
    pub fn command_for(&self, combo: Combo) -> Option<&str> {
        self.binds.iter().find(|(_, ks)| ks.contains(&combo)).map(|(c, _)| c.as_str())
    }

    /// Bind `combo` to `cmd`, taking it away from any other command.
    pub fn add(&mut self, cmd: &str, combo: Combo) {
        for ks in self.binds.values_mut() {
            ks.retain(|k| *k != combo);
        }
        self.binds.entry(cmd.to_string()).or_default().push(combo);
    }

    pub fn remove(&mut self, cmd: &str, combo: Combo) {
        if let Some(ks) = self.binds.get_mut(cmd) {
            ks.retain(|k| *k != combo);
        }
    }

    /// "Ctrl+S, F2" or "" for menus and the editor.
    pub fn keys_text(&self, cmd: &str) -> String {
        self.keys(cmd).iter().map(Combo::display).collect::<Vec<_>>().join(", ")
    }

    pub fn path() -> Option<PathBuf> {
        crate::settings::settings_path().map(|p| p.with_file_name("keys.ini"))
    }

    /// The saved map, or the GoldWave preset. `space_stops` migrates the
    /// older Settings option (Space play/stop, Enter pause) when there is no
    /// saved map yet.
    pub fn load(space_stops: bool) -> Self {
        let Some(text) = Self::path().and_then(|p| std::fs::read_to_string(p).ok()) else {
            let mut k = Self::preset("goldwave");
            if space_stops {
                k.set_space_stops(true);
            }
            return k;
        };
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Self {
        let mut k = Keymap { preset: "goldwave".into(), binds: HashMap::new() };
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let Some((cmd, keys)) = line.split_once('=') else { continue };
            let (cmd, keys) = (cmd.trim(), keys.trim());
            if cmd == "preset" {
                k.preset = keys.to_string();
                continue;
            }
            let combos: Vec<Combo> = keys.split('|').filter_map(Combo::parse).collect();
            k.binds.insert(cmd.to_string(), combos);
        }
        // Commands added since the file was saved get their preset keys,
        // unless the user has since given those keys to something else.
        // Keys an older version of the preset gave to another command were
        // never the user's choice, so those move to the new command.
        for (cmd, keys) in Self::table(&k.preset) {
            if k.binds.contains_key(*cmd) {
                continue;
            }
            let mut got = Vec::new();
            for combo in keys.iter().filter_map(|s| Combo::parse(s)) {
                match k.command_for(combo).map(str::to_string) {
                    None => got.push(combo),
                    Some(other) if Self::was_default(&k.preset, &other, combo) => {
                        k.remove(&other, combo);
                        got.push(combo);
                    }
                    Some(_) => {}
                }
            }
            k.binds.insert(cmd.to_string(), got);
        }
        k
    }

    /// Whether an older version of `preset` bound `combo` to `cmd` (keys
    /// that have since moved to a newer command).
    fn was_default(preset: &str, cmd: &str, combo: Combo) -> bool {
        MOVED_DEFAULTS
            .iter()
            .any(|(p, c, keys)| *p == preset && *c == cmd && keys.iter().any(|s| Combo::parse(s) == Some(combo)))
    }

    pub fn to_text(&self) -> String {
        let mut out = String::from("# FastEdit keyboard shortcuts: command = Key | Key\n");
        out.push_str(&format!("preset = {}\n", self.preset));
        let all = commands();
        for c in &all {
            out.push_str(&format!(
                "{} = {}\n",
                c.id,
                self.keys(&c.id).iter().map(Combo::display).collect::<Vec<_>>().join(" | ")
            ));
        }
        // Keys for plugins that aren't installed right now (a folder that
        // isn't there, a plugin being updated) are kept for when they are.
        let mut absent: Vec<(&String, &Vec<Combo>)> = self
            .binds
            .iter()
            .filter(|(id, keys)| id.starts_with("plugin:") && !keys.is_empty() && !all.iter().any(|c| &c.id == *id))
            .collect();
        absent.sort_by(|a, b| a.0.cmp(b.0));
        for (id, keys) in absent {
            out.push_str(&format!("{id} = {}\n", keys.iter().map(Combo::display).collect::<Vec<_>>().join(" | ")));
        }
        out
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path().ok_or_else(|| std::io::Error::other("no config directory"))?;
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(path, self.to_text())
    }

    /// True when Space plays and stops (and Enter pauses).
    pub fn space_stops(&self) -> bool {
        Combo::parse("Space").is_some_and(|s| self.keys("play_stop").contains(&s))
    }

    /// The Settings "Space and Enter keys" option: rebind Space and Enter.
    pub fn set_space_stops(&mut self, on: bool) {
        let (space, enter) = (Combo::parse("Space").unwrap(), Combo::parse("Enter").unwrap());
        if on {
            self.add("play_stop", space);
            self.add("play_pause", enter);
        } else {
            self.add("play_pause", space);
            self.remove("play_pause", enter);
            self.remove("play_stop", enter);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Menu ids in wxWidgets' stock range get stock shortcuts added to their
    /// labels (an effect showed "Ctrl+O"), so no command may use one.
    #[test]
    fn no_menu_id_is_a_wx_stock_id() {
        let all = commands();
        for c in &all {
            if let Action::Menu(id) = c.action {
                assert!(!ids::WX_RESERVED.contains(&id), "{} uses stock id {id}", c.id);
            }
        }
        // Every effect and generator, however many there are.
        let last_effect = ids::EFFECT_BASE + fastedit_dsp::registry().len() as i32;
        assert!(!ids::WX_RESERVED.contains(&ids::EFFECT_BASE) && last_effect < 32_000);
        assert!(all.iter().any(|c| c.id == "effect:volume"));
    }

    #[test]
    fn combos_round_trip() {
        for s in ["Ctrl+Shift+Left", "F2", "Space", "[", "]", "Ctrl+,", "Alt+Enter", "Num5", "Ctrl+Alt+F2", "1", "Q", "/", "\\"] {
            let c = Combo::parse(s).unwrap_or_else(|| panic!("parse {s}"));
            assert_eq!(c.display(), s);
            assert_eq!(Combo::parse(&c.display()), Some(c));
        }
        assert_eq!(Combo::parse("ctrl+s"), Combo::parse("Ctrl+S"));
        assert_eq!(Combo::parse("Ctrl+Shift+Left").unwrap().spoken(), "Control+Shift+Left arrow");
        assert_eq!(Combo::parse("[").unwrap().spoken(), "Left bracket");
        assert!(Combo::parse("Ctrl+").is_none());
        assert!(Combo::parse("Banana").is_none());
    }

    #[test]
    fn sound_forge_shift_arrows_select_and_tab_steps_channels() {
        let sf = Keymap::preset("soundforge");
        let cmd = |k: &str| sf.command_for(Combo::parse(k).unwrap()).map(str::to_string);
        // forge.txt: "Select from the cursor to the next/previous screen
        // pixel: Shift+Right/Left Arrow".
        assert_eq!(cmd("Shift+Right").as_deref(), Some("extend_forward"));
        assert_eq!(cmd("Shift+Left").as_deref(), Some("extend_back"));
        assert_eq!(cmd("Tab").as_deref(), Some("next_channel"));
        assert_eq!(cmd("Shift+Tab").as_deref(), Some("prev_channel"));
        assert_eq!(cmd("/").as_deref(), Some("select_toggle"));
        let gw = Keymap::preset("goldwave");
        assert_eq!(gw.command_for(Combo::parse("/").unwrap()), Some("seek_audio"));
        assert_eq!(gw.command_for(Combo::parse("Tab").unwrap()), Some("next_channel"));
    }

    #[test]
    fn number_pad_navigation_keys_act_as_the_ordinary_ones() {
        assert_eq!(normalize_key(WXK_NUMPAD_RIGHT), WXK_RIGHT);
        assert_eq!(normalize_key(WXK_NUMPAD_PAGEDOWN), WXK_PAGEDOWN);
        assert_eq!(normalize_key(WXK_NUMPAD_HOME), WXK_HOME);
        assert_eq!(normalize_key(WXK_NUMPAD_BEGIN), WXK_NUMPAD5);
        // Keys with their own meaning are untouched.
        assert_eq!(normalize_key(WXK_NUMPAD_ADD), WXK_NUMPAD_ADD);
        assert_eq!(normalize_key(WXK_RIGHT), WXK_RIGHT);
    }

    #[test]
    fn presets_use_real_commands_and_valid_keys() {
        let ids: Vec<String> = commands().into_iter().map(|c| c.id).collect();
        for (table, name) in [(GOLDWAVE, "goldwave"), (SOUNDFORGE, "soundforge")] {
            let mut seen = std::collections::HashSet::new();
            for (cmd, keys) in table {
                assert!(ids.iter().any(|i| i == cmd), "{name}: unknown command {cmd}");
                for k in *keys {
                    let c = Combo::parse(k).unwrap_or_else(|| panic!("{name}: bad key {k} for {cmd}"));
                    assert!(seen.insert(c), "{name}: {k} is bound twice");
                }
            }
        }
    }

    #[test]
    fn dtmf_is_a_tools_command_unbound_by_default() {
        let cmd = commands().into_iter().find(|c| c.id == "dtmf").expect("dtmf command");
        assert_eq!(cmd.category, "Tools");
        assert!(matches!(cmd.action, Action::Menu(ids::DTMF)));
        for preset in ["goldwave", "soundforge"] {
            assert!(Keymap::preset(preset).keys("dtmf").is_empty(), "{preset}");
        }
    }

    #[test]
    fn add_takes_key_from_other_command_and_saves() {
        let mut k = Keymap::preset("goldwave");
        let f2 = Combo::parse("F2").unwrap();
        assert_eq!(k.command_for(f2), Some("play1"));
        k.add("save", f2);
        assert_eq!(k.command_for(f2), Some("save"));
        assert!(!k.keys("play1").contains(&f2));
        let back = Keymap::parse(&k.to_text());
        assert_eq!(back.command_for(f2), Some("save"));
        assert_eq!(back.keys("save").len(), 2);
    }

    #[test]
    fn older_saved_maps_gain_new_commands_without_stealing_keys() {
        // A keys.ini saved before repeat_effect existed, where the user had
        // put Ctrl+Shift+R on Save.
        let old = "preset = goldwave\nsave = Ctrl+Shift+R\nplay1 = F2\n";
        let k = Keymap::parse(old);
        assert_eq!(k.command_for(Combo::parse("Ctrl+R").unwrap()), Some("repeat_effect"));
        assert_eq!(k.command_for(Combo::parse("Ctrl+Shift+R").unwrap()), Some("save"));
        assert!(k.keys("reopen_effect").is_empty());
        // Commands the file does mention keep exactly what it says.
        assert_eq!(k.keys("play1").len(), 1);
    }

    #[test]
    fn old_sound_forge_maps_get_s_back_as_the_selection_toggle() {
        // Saved when the Sound Forge preset bound S and / to Select None,
        // before Clear or Restore the Selection existed.
        let old = "preset = soundforge\nselect_none = S | /\nselect_all = Ctrl+A\n";
        let k = Keymap::parse(old);
        for key in ["S", "/"] {
            assert_eq!(k.command_for(Combo::parse(key).unwrap()), Some("select_toggle"), "{key}");
        }
        assert!(k.keys("select_none").is_empty());
        // Once the file knows select_toggle, the user's choice stands.
        let chosen = "preset = soundforge\nselect_none = S\nselect_toggle = /\n";
        let k = Keymap::parse(chosen);
        assert_eq!(k.command_for(Combo::parse("S").unwrap()), Some("select_none"));
        // And it's only for the preset that had it.
        let gw = Keymap::parse("preset = goldwave\nselect_none = S\n");
        assert_eq!(gw.command_for(Combo::parse("S").unwrap()), Some("select_none"));
    }

    #[test]
    fn both_presets_switch_sounds_and_paste_new() {
        let key = |k: &Keymap, s: &str| k.command_for(Combo::parse(s).unwrap()).map(str::to_string);
        for name in ["goldwave", "soundforge"] {
            let k = Keymap::preset(name);
            for (combo, cmd) in [
                ("Ctrl+Tab", "next_sound"),
                ("Ctrl+F6", "next_sound"),
                ("Ctrl+Shift+Tab", "prev_sound"),
                ("Ctrl+Shift+F6", "prev_sound"),
            ] {
                assert_eq!(key(&k, combo).as_deref(), Some(cmd), "{name}: {combo}");
            }
        }
        let gw = Keymap::preset("goldwave");
        assert_eq!(key(&gw, "Ctrl+P").as_deref(), Some("paste_new"));
        assert_eq!(key(&gw, "Ctrl+Shift+F4").as_deref(), Some("close_all"));
        assert_eq!(key(&gw, "Ctrl+E").as_deref(), Some("paste_at_end"));
        let sf = Keymap::preset("soundforge");
        assert_eq!(key(&sf, "Ctrl+E").as_deref(), Some("paste_new"));
        assert!(sf.keys("close_all").is_empty());
        // A keys.ini saved before these commands existed gains them.
        let old = Keymap::parse("preset = goldwave\nsave = Ctrl+S\n");
        assert_eq!(key(&old, "Ctrl+Tab").as_deref(), Some("next_sound"));
        assert_eq!(key(&old, "Ctrl+P").as_deref(), Some("paste_new"));
    }

    #[test]
    fn space_mode_rebinds_space_and_enter() {
        let mut k = Keymap::preset("goldwave");
        assert!(!k.space_stops());
        k.set_space_stops(true);
        assert!(k.space_stops());
        assert_eq!(k.command_for(Combo::parse("Enter").unwrap()), Some("play_pause"));
        k.set_space_stops(false);
        assert_eq!(k.command_for(Combo::parse("Space").unwrap()), Some("play_pause"));
        assert_eq!(k.command_for(Combo::parse("Enter").unwrap()), None);
    }
}
