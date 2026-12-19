//! Application state, main window construction and command handling.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;

use fastedit_core::io::{self, SaveFormat};
use fastedit_core::time::{self, ZOOM_LEVELS};
use fastedit_core::{Audio, ChannelMask, Document};
use fastedit_engine::{Engine, State as PlayState};
use fastedit_speech::{Priority, Speech};
use wxdragon::prelude::*;

use crate::docs::{self, DocList, Titled};
use crate::ids;
use crate::settings::{PlayMode, SeekAudio, Settings};

// The Window menu's "switch to sound N" ids cover exactly the sounds it lists.
const _: () = assert!((ids::SOUND_LAST - ids::SOUND_BASE + 1) as usize == docs::MENU_MAX);

/// An open sound that isn't current, with the selection memories that
/// belong to it (they come back when it's current again).
struct Parked {
    doc: Document,
    prev_sel: Option<(usize, usize)>,
    stored_sel: Option<(usize, usize)>,
}

impl Titled for Parked {
    fn title(&self) -> String {
        self.doc.title()
    }
    fn modified(&self) -> bool {
        self.doc.modified
    }
}

pub struct App {
    pub frame: Frame,
    pub panel: Panel,
    /// The current sound. The others wait in `sounds` (see `docs.rs`).
    pub doc: Option<Document>,
    /// Every open sound, in Window-menu order.
    sounds: DocList<Parked>,
    /// The Window menu's sound labels as shown now, so it's only rebuilt
    /// when they change.
    window_menu: Vec<String>,
    pub engine: Option<Engine>,
    pub speech: Speech,
    pub settings: Settings,
    /// Keyboard shortcuts (Options > Keyboard Shortcuts).
    pub keymap: crate::keymap::Keymap,
    pub zoom: usize,
    /// A zoom step typed in View > Set Zoom Step > Custom, used instead of the
    /// level `zoom` until a level is chosen again.
    pub custom_zoom: Option<time::Step>,
    pub clipboard: Option<Audio>,
    scan: Option<Scan>,
    /// Set while playing in a selection mode (Selection, Loop Selection):
    /// the region last given to the engine, so marker changes can follow.
    play_sel: Option<std::ops::Range<usize>>,
    /// Varispeed (Sound Forge F3/Shift+F3): playback rate, pitched. 1 = normal.
    play_speed: f64,
    /// The selection before Toggle Selection cleared it, to bring it back.
    prev_sel: Option<(usize, usize)>,
    /// GoldWave's Store / Recall Selection (Shift+M / Shift+R).
    stored_sel: Option<(usize, usize)>,
    /// Format of the last save this session (starts from the setting).
    pub save_format: SaveFormat,
    /// Audio heard after moving while stopped (Settings: "Hear the audio
    /// when moving while stopped"). While it plays, FastEdit still counts
    /// as stopped.
    seek_preview: Option<SeekPreview>,
    _timer: Option<Timer<Frame>>,
}

struct SeekPreview {
    /// Backward scrubs ignore the play region, so they're stopped by time.
    stop_at: Option<std::time::Instant>,
}

/// Where a marker moves to (GoldWave's marker commands).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerTarget {
    Beginning,
    End,
    OtherMarker,
}

/// Where Paste at ... inserts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteWhere {
    Beginning,
    End,
    Finish,
}

struct Scan {
    key: i32,
    /// Resume normal playback on release (vs. stop).
    resume: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` with the application state. Returns `None` if the state is
/// already borrowed (a re-entrant event during a modal loop) Ã¢â‚¬â€ callers that
/// show dialogs must release the state first.
pub fn with<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(f)))
}

// ------------------------------------------------------------------ UI setup

pub fn build_ui(frame: Frame) {
    frame.set_menu_bar(build_menus());
    let status = frame.create_status_bar(3, 0, ID_ANY as i32, "status");
    let _ = status;

    let panel = Panel::builder(&frame).build();
    panel.set_accessibility_label("Sound editor");
    panel.set_can_focus(true);
    let sizer = BoxSizer::builder(Orientation::Vertical).build();
    sizer.add(&panel, 1, SizerFlag::Expand, 0);
    frame.set_sizer(sizer, true);

    let settings = Settings::load();
    let storage_error = crate::settings::apply_storage(&settings).err();
    let engine = Engine::new(settings.device.clone());
    let engine_error = engine.as_ref().err().cloned();
    let fallback = engine.as_ref().is_ok_and(|e| e.used_fallback);
    let timer = Timer::new(&frame);
    timer.on_tick(|_| tick());
    timer.start(40, false);

    let mut speech = Speech::new();
    speech.set_enabled(settings.speech_enabled);
    if settings.speech_backend.is_some() {
        speech.set_backend(settings.speech_backend.clone());
    }

    let app = App {
        frame,
        panel,
        doc: None,
        sounds: DocList::default(),
        window_menu: Vec::new(),
        engine: engine.ok(),
        speech,
        zoom: settings.default_zoom,
        custom_zoom: None,
        clipboard: None,
        scan: None,
        play_sel: None,
        play_speed: 1.0,
        prev_sel: None,
        stored_sel: None,
        keymap: crate::keymap::Keymap::load(settings.space_stops),
        save_format: settings.save_format,
        settings,
        seek_preview: None,
        _timer: Some(timer),
    };
    APP.with(|a| *a.borrow_mut() = Some(app));

    frame.on_menu(|e| crate::keys::command(e.get_id()));
    frame.on_char_hook(|e: WindowEventData| {
        let handled = match &e {
            WindowEventData::Keyboard(k) => crate::keys::key_down(k),
            _ => false,
        };
        e.skip(!handled);
    });
    panel.on_key_up(|e: WindowEventData| {
        if let WindowEventData::Keyboard(k) = &e {
            crate::keys::key_up(k.get_key_code().unwrap_or(0));
        }
        e.skip(true);
    });
    frame.on_close(|e: WindowEventData| {
        // A recording in progress is kept: it goes into its sound, which is
        // then asked about like any unsaved change.
        crate::recording::finish_for_exit();
        // Closing to install an update: unsaved sounds were asked about
        // before the update was offered (see updates.rs).
        if crate::updates::installing() || confirm_discard_all() {
            with(|s| {
                if let Some(en) = s.engine.as_mut() {
                    en.stop();
                }
                s._timer = None;
            });
            // Free the audio stream and speech backend now, while the UI and
            // COM are still up. Left to thread-local teardown after the main
            // loop ends, they held the process open for about 1.6 seconds.
            let app = APP.with(|a| a.borrow_mut().take());
            drop(app);
            // Every sound is gone: the disk cache's session folder goes now
            // (or with the last block still held elsewhere).
            fastedit_core::storage::shutdown();
            // Plugin modules shut down properly (some crash at exit if not).
            fastedit_plugins::shutdown();
            e.skip(true);
        } else if let WindowEventData::General(ev) = &e {
            ev.veto();
        }
    });

    with(|s| {
        s.refresh();
        s.update_play_labels();
        s.update_zoom_menu();
        s.panel.set_focus();
        let mut msg = String::from("FastEdit ready. Press Control O to open a file, F1 for keys.");
        if let Some(err) = engine_error {
            msg = format!("{msg} No audio output: {err}");
        } else if fallback {
            msg = format!("{msg} Your chosen audio device was not found; using the default device.");
        }
        if let Some(err) = storage_error {
            msg = format!("{msg} {err}");
        }
        s.speech.speak(&msg, Priority::Queue);
    });

    // Open the files passed on the command line.
    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if !paths.is_empty() {
        open_paths(paths);
    }
}

thread_local! {
    /// Each menu item's label without its shortcut, so labels can be
    /// rewritten whenever the keymap changes.
    static MENU_LABELS: RefCell<Vec<(Id, String)>> = const { RefCell::new(Vec::new()) };
}

/// Record `base` as the label of menu item `id` and return it. The keymap's
/// shortcuts are added by [`App::relabel_menus`].
pub fn menu_label(id: Id, base: &str) -> String {
    MENU_LABELS.with(|m| {
        let mut m = m.borrow_mut();
        match m.iter_mut().find(|(i, _)| *i == id) {
            Some(e) => e.1 = base.to_string(),
            None => m.push((id, base.to_string())),
        }
    });
    base.to_string()
}

fn build_menus() -> MenuBar {
    let l = menu_label;
    // Trim Silence is an effect (dialog, preview, repeat) that GoldWave keeps
    // in the Edit menu.
    let trim_silence = crate::effects_menu::command_id("trim_silence").unwrap_or(ids::TRIM);
    let file = Menu::builder()
        .append_item(ids::NEW, &l(ids::NEW, "&New..."), "Create a new, empty sound")
        .append_item(ids::OPEN, &l(ids::OPEN, "&Open..."), "Open an audio file")
        .append_separator()
        .append_item(ids::SAVE, &l(ids::SAVE, "&Save"), "Save the sound")
        .append_item(ids::SAVE_AS, &l(ids::SAVE_AS, "Save &As..."), "Save the sound under a new name")
        .append_item(ids::SAVE_SELECTION_AS, &l(ids::SAVE_SELECTION_AS, "Save Se&lection As..."), "Save just the selection to a file")
        .append_separator()
        .append_item(ids::CLOSE, &l(ids::CLOSE, "&Close"), "Close the sound")
        .append_item(ids::CLOSE_ALL, &l(ids::CLOSE_ALL, "Clos&e All"), "Close every open sound")
        .append_separator()
        .append_item(ids::EXIT, &l(ids::EXIT, "E&xit"), "Quit FastEdit")
        .build();
    let edit = Menu::builder()
        .append_item(ids::UNDO, &l(ids::UNDO, "&Undo"), "")
        .append_item(ids::REDO, &l(ids::REDO, "&Redo"), "")
        .append_separator()
        .append_item(ids::CUT, &l(ids::CUT, "Cu&t"), "Cut the selection")
        .append_item(ids::COPY, &l(ids::COPY, "&Copy"), "Copy the selection")
        .append_item(ids::PASTE, &l(ids::PASTE, "&Paste"), "Insert the clipboard at the cursor")
        .append_item(ids::PASTE_NEW, &l(ids::PASTE_NEW, "Paste as Ne&w Sound"), "Make a new sound from the clipboard")
        .append_item(ids::MIX_PASTE, &l(ids::MIX_PASTE, "&Mix..."), "Mix the clipboard into the sound: position, volume, invert, fit to selection")
        .append_item(ids::CROSSFADE, &l(ids::CROSSFADE, "Crossfad&e..."), "Fade the selection out and the clipboard in (or the other way round)")
        .append_item(ids::DELETE, &l(ids::DELETE, "&Delete"), "Delete the selection")
        .append_item(ids::TRIM, &l(ids::TRIM, "T&rim to Selection"), "Keep only the selection")
        .append_item(
            trim_silence,
            &l(trim_silence, "Trim Si&lence..."),
            "Remove silence at the start and end of the selection (or the whole sound)",
        )
        .append_separator()
        .append_item(ids::SELECT_ALL, &l(ids::SELECT_ALL, "Select &All"), "")
        .append_item(ids::SELECT_NONE, &l(ids::SELECT_NONE, "Select &None"), "")
        .append_item(ids::MARK_START, &l(ids::MARK_START, "Set &Start Marker"), "Set the start marker at the cursor or playback position")
        .append_item(ids::MARK_END, &l(ids::MARK_END, "Set &Finish Marker"), "Set the finish marker at the cursor or playback position")
        .append_item(ids::SET_MARKERS, &l(ids::SET_MARKERS, "Set Mar&kers..."), "Type exact start and finish times")
        .append_separator()
        .append_item(ids::INSERT_SILENCE, &l(ids::INSERT_SILENCE, "&Insert Silence..."), "Insert silence at the cursor")
        .append_separator()
        .build();
    // Which channels edits and effects act on.
    let channels = Menu::builder()
        .append_item(ids::NEXT_CHANNEL, &l(ids::NEXT_CHANNEL, "&Next Channel"), "Select the next channel on its own, then all of them")
        .append_item(ids::PREV_CHANNEL, &l(ids::PREV_CHANNEL, "&Previous Channel"), "Select the previous channel on its own, then all of them")
        .append_item(ids::ALL_CHANNELS, &l(ids::ALL_CHANNELS, "&All Channels"), "Edits and effects act on every channel")
        .append_item(ids::SELECT_CHANNELS, &l(ids::SELECT_CHANNELS, "&Select Channels..."), "Choose any set of channels")
        .build();
    edit.append_submenu(channels, "C&hannels", "Which channels edits and effects act on");
    // Loop points kept in WAV and FLAC files.
    let loops = Menu::builder()
        .append_item(ids::LOOP_SET, &l(ids::LOOP_SET, "&Set to Selection"), "Make the selection the sound's loop")
        .append_item(ids::LOOP_SELECT, &l(ids::LOOP_SELECT, "Se&lect Loop"), "Select the loop")
        .append_item(ids::LOOP_REMOVE, &l(ids::LOOP_REMOVE, "&Remove"), "Remove the loop points")
        .build();
    edit.append_submenu(loops, "L&oop Points", "Loop points saved in WAV and FLAC files");
    // Commands that are otherwise only keys, so the menus show everything.
    for (menu, title, cmds) in KEY_MENUS {
        if *menu == "edit" {
            edit.append_submenu(key_submenu(cmds), title, "");
        }
    }
    let control = Menu::builder()
        // Play labels are filled in from Settings by `update_play_labels`.
        .append_item(ids::PLAY1, &l(ids::PLAY1, "Play &1"), "Play button 1; set what it does in Settings")
        .append_item(ids::PLAY2, &l(ids::PLAY2, "Play &2"), "Play button 2; set what it does in Settings")
        .append_item(ids::PLAY3, &l(ids::PLAY3, "Play &3"), "Play button 3; set what it does in Settings")
        .append_separator()
        .append_item(ids::PAUSE, &l(ids::PAUSE, "&Pause"), "Pause or resume playback")
        .append_item(ids::STOP, &l(ids::STOP, "S&top"), "Stop playback")
        .append_separator()
        .append_item(ids::RECORD_NEW, &l(ids::RECORD_NEW, "Record &New Sound"), "Record from the sources chosen in Recording Setup into a new sound (again to stop)")
        .append_item(ids::RECORD, &l(ids::RECORD, "&Record into This Sound"), "Record into the current sound at the cursor (again to stop)")
        .append_item(ids::RECORD_STOP, &l(ids::RECORD_STOP, "Stop Re&cording"), "Stop recording and keep it")
        .append_item(ids::RECORD_PAUSE, &l(ids::RECORD_PAUSE, "Pa&use Recording"), "Pause or resume the recording")
        .append_item(ids::RECORD_TIME, &l(ids::RECORD_TIME, "Speak Recording T&ime"), "How long the recording is so far")
        .append_separator()
        .append_item(ids::GOTO, &l(ids::GOTO, "&Go To..."), "Move the cursor to a typed time")
        .append_item(
            ids::SEEK_AUDIO,
            &l(ids::SEEK_AUDIO, "&Hear Audio When Moving (On/Off)"),
            "While stopped, moving plays a short piece or scrubs (set in Settings)",
        )
        .build();
    for (menu, title, cmds) in KEY_MENUS {
        if *menu == "control" {
            control.append_submenu(key_submenu(cmds), title, "");
        }
    }
    let view = Menu::builder()
        .append_item(ids::ZOOM_IN, &l(ids::ZOOM_IN, "Zoom &In"), "Smaller seek steps")
        .append_item(ids::ZOOM_OUT, &l(ids::ZOOM_OUT, "Zoom &Out"), "Larger seek steps")
        .append_separator()
        .append_item(ids::SPEAK_POSITION, &l(ids::SPEAK_POSITION, "Speak &Position"), "")
        .append_item(ids::SPEAK_START, &l(ids::SPEAK_START, "Speak &Start Marker"), "")
        .append_item(ids::SPEAK_END, &l(ids::SPEAK_END, "Speak &Finish Marker"), "")
        .append_item(ids::SPEAK_LENGTH, &l(ids::SPEAK_LENGTH, "Speak Selection &Length"), "")
        .append_item(ids::SPEAK_INFO, &l(ids::SPEAK_INFO, "Speak Sound &Information"), "")
        .append_item(ids::SPEAK_PEAK, &l(ids::SPEAK_PEAK, "Speak Selection Pea&k Level"), "")
        .build();
    // Each zoom level as a check item (the current one checked), and a
    // custom step, right after Zoom In / Zoom Out.
    let zoom_steps = Menu::builder().build();
    for (i, step) in ZOOM_LEVELS.iter().enumerate() {
        let id = ids::ZOOM_SET_BASE + i as Id;
        zoom_steps.append(id, &l(id, &time::describe_step(*step)), "", ItemKind::Check);
    }
    zoom_steps.append_separator();
    zoom_steps.append(
        ids::ZOOM_CUSTOM,
        &l(ids::ZOOM_CUSTOM, "&Custom..."),
        "Type a zoom step in milliseconds or samples",
        ItemKind::Check,
    );
    view.insert_submenu(2, zoom_steps, "Set &Zoom Step", "Move by an exact step");

    let effects = crate::effects_menu::build();

    // Tools: generators (Sound Forge style), DTMF tones, then text to speech.
    let tools = Menu::builder().build();
    for (i, g) in fastedit_dsp::generators().iter().enumerate() {
        let id = ids::GENERATOR_BASE + i as i32;
        tools.append(id, &l(id, g.name()), "", ItemKind::Normal);
    }
    tools.append(ids::DTMF, &l(ids::DTMF, "&DTMF Tones..."), "Telephone keypad tones for typed digits", ItemKind::Normal);
    tools.append(
        ids::TEXT_TO_SPEECH,
        &l(ids::TEXT_TO_SPEECH, "Text to &Speech..."),
        "Render typed text with a system voice",
        ItemKind::Normal,
    );

    let options = Menu::builder()
        .append_item(ids::SETTINGS, &l(ids::SETTINGS, "&Settings..."), "Play keys, audio device, speech and editing options")
        .append_item(ids::KEYMAP, &l(ids::KEYMAP, "&Keyboard Shortcuts..."), "Change any shortcut, or load the GoldWave or Sound Forge layout")
        .append_item(
            ids::RECORD_SETUP,
            &l(ids::RECORD_SETUP, "&Recording Setup..."),
            "Choose what to record from: input devices, system audio, applications, any mix",
        )
        .build();

    // Window: next / previous, then the open sounds (filled in by
    // `update_window_menu`; a disabled placeholder while none are open).
    let window = Menu::builder()
        .append_item(ids::NEXT_SOUND, &l(ids::NEXT_SOUND, "&Next Sound"), "Switch to the next open sound")
        .append_item(ids::PREV_SOUND, &l(ids::PREV_SOUND, "&Previous Sound"), "Switch to the previous open sound")
        .append_separator()
        .append_item(ids::NO_SOUNDS, NO_SOUNDS_LABEL, "")
        .build();
    window.enable_item(ids::NO_SOUNDS, false);

    let help = Menu::builder()
        .append_item(ids::KEYS_HELP, &l(ids::KEYS_HELP, "&Keyboard Commands"), "")
        .append_item(ids::CHECK_UPDATES, &l(ids::CHECK_UPDATES, "Check for &Updates..."), "See whether a newer FastEdit is available")
        .append_item(ids::ABOUT, &l(ids::ABOUT, "&About FastEdit"), "")
        .build();

    MenuBar::builder()
        .append(file, "&File")
        .append(edit, "&Edit")
        .append(control, "Co&ntrol")
        .append(view, "&View")
        .append(effects, "Effe&cts")
        .append(tools, "&Tools")
        .append(options, "&Options")
        .append(window, WINDOW_MENU_TITLE)
        .append(help, "&Help")
        .build()
}

const NO_SOUNDS_LABEL: &str = "No sounds open";

/// Where the commands that are otherwise only keys go in the menus:
/// (menu, submenu title, command ids). Every one of
/// `keymap::key_commands()` is here once (tested).
const KEY_MENUS: &[(&str, &str, &[&str])] = &[
    (
        "edit",
        "Paste &Variants",
        &["paste_at_beginning", "paste_at_end", "paste_at_finish", "overwrite", "replace"],
    ),
    (
        "edit",
        "Ad&just Selection",
        &[
            "select_to_start",
            "select_to_end",
            "extend_back",
            "extend_forward",
            "extend_back_big",
            "extend_forward_big",
            "extend_back_far",
            "extend_forward_far",
            "extend_sample_back",
            "extend_sample_forward",
            "extend10_back",
            "extend10_forward",
            "sel_halve",
            "sel_double",
            "sel_shift_back",
            "sel_shift_forward",
            "select_toggle",
            "store_selection",
            "recall_selection",
        ],
    ),
    (
        "edit",
        "Nud&ge Markers",
        &[
            "nudge_start_back",
            "nudge_start_forward",
            "nudge_start_back_page",
            "nudge_start_forward_page",
            "nudge_end_back",
            "nudge_end_forward",
            "nudge_end_back_page",
            "nudge_end_forward_page",
            "start_to_beginning",
            "start_to_finish",
            "finish_to_start",
            "finish_to_end",
        ],
    ),
    (
        "control",
        "Pla&y",
        &[
            "play_sel",
            "play_cursor",
            "play_all",
            "play_loop",
            "play_pause",
            "play_stop",
            "play_toggle1",
            "play_toggle2",
            "play_toggle3",
            "play_preroll",
            "play_to_start",
            "play_to_finish",
            "play_from_finish",
        ],
    ),
    ("control", "&Varispeed", &["speed_up", "speed_down", "normal_play"]),
    (
        "control",
        "&Move",
        &[
            "seek_back",
            "seek_forward",
            "seek_back_big",
            "seek_forward_big",
            "seek_back_far",
            "seek_forward_far",
            "sample_back",
            "sample_forward",
            "samples10_back",
            "samples10_forward",
            "cursor_home",
            "cursor_end",
            "cursor_sel_start",
            "cursor_sel_end",
            "cursor_sel_other",
        ],
    ),
];

/// A submenu of key commands (by id), each at its `KEY_CMD_BASE` id.
fn key_submenu(cmds: &[&str]) -> Menu {
    let menu = Menu::builder().build();
    let keys = crate::keymap::key_commands();
    let all = crate::keymap::commands();
    for id in cmds {
        let (Some(i), Some(c)) = (keys.iter().position(|(k, _)| k == id), all.iter().find(|c| c.id == *id)) else {
            continue;
        };
        let mid = ids::KEY_CMD_BASE + i as Id;
        menu.append(mid, &menu_label(mid, &c.name), "", ItemKind::Normal);
    }
    menu
}

/// The open-sounds menu. On macOS wxWidgets takes a menu titled "Window" as
/// the system Window menu: every time the menu bar is installed (e.g. when
/// a dialog closes) it empties it and fills in Minimize, Zoom and the
/// window list, so removing our own items from it afterwards aborted the
/// app (issue #2). There it's "Sounds", beside the system's Window menu.
const WINDOW_MENU_TITLE: &str = if cfg!(target_os = "macos") { "&Sounds" } else { "&Window" };

impl App {
    /// Show each play key's configured action in the Control menu, so the
    /// screen reader reads e.g. "Play: Loop selection F2".
    pub fn update_play_labels(&self) {
        for (i, id) in [ids::PLAY1, ids::PLAY2, ids::PLAY3].into_iter().enumerate() {
            menu_label(id, &format!("Play &{}: {}", i + 1, self.settings.play[i].label()));
        }
        self.relabel_menus();
    }

    /// Show each menu item's current shortcuts in its label, e.g.
    /// "&Save (Ctrl+S)". Shortcuts aren't wx accelerators (see `keys.rs`), so
    /// they go in the text itself, where screen readers read them.
    pub fn relabel_menus(&self) {
        let Some(bar) = self.frame.get_menu_bar() else { return };
        let by_menu = self.menu_keys();
        MENU_LABELS.with(|m| {
            for (id, base) in m.borrow().iter() {
                if let Some(item) = bar.find_item(*id) {
                    item.set_label(&with_keys(&by_menu, *id, base));
                }
            }
        });
    }

    /// Each menu command's id and its shortcuts as text.
    fn menu_keys(&self) -> Vec<(Id, String)> {
        crate::keymap::commands()
            .into_iter()
            .filter_map(|c| crate::keymap::menu_id(&c).map(|id| (id, self.keymap.keys_text(&c.id))))
            .collect()
    }

    /// Rebuild the Window menu's list of sounds if it has changed, and
    /// check the current one. Called from `refresh`, which every open,
    /// close, switch, save and edit goes through.
    fn update_window_menu(&mut self) {
        let names = self.sound_names();
        let labels: Vec<String> = names
            .iter()
            .take(docs::MENU_MAX)
            .enumerate()
            .map(|(i, (name, modified))| docs::menu_label(i, name, *modified))
            .collect();
        let current = self.sounds.current();
        let Some(bar) = self.frame.get_menu_bar() else { return };
        let Some((_, menu)) = bar.find_item_and_menu(ids::NEXT_SOUND) else { return };
        if labels != self.window_menu {
            if self.window_menu.is_empty() {
                menu.delete(ids::NO_SOUNDS);
            }
            for i in 0..self.window_menu.len() {
                menu.delete(ids::SOUND_BASE + i as Id);
            }
            if labels.is_empty() {
                menu.append(ids::NO_SOUNDS, NO_SOUNDS_LABEL, "", ItemKind::Normal);
                menu.enable_item(ids::NO_SOUNDS, false);
            }
            // Registered like every other item, so a key bound to "switch
            // to sound N" shows in its label (here and in `relabel_menus`).
            let by_menu = self.menu_keys();
            for (i, base) in labels.iter().enumerate() {
                let id = ids::SOUND_BASE + i as Id;
                menu_label(id, base);
                menu.append(id, &with_keys(&by_menu, id, base), "Switch to this sound", ItemKind::Check);
            }
        }
        // Check items: the current sound is checked (screen readers say so).
        // Always reapplied: choosing the checked item toggles it off.
        for i in 0..labels.len() {
            menu.check_item(ids::SOUND_BASE + i as Id, Some(i) == current);
        }
        self.window_menu = labels;
    }
}

/// `base` with item `id`'s shortcuts added: "&Save (Ctrl+S)".
fn with_keys(by_menu: &[(Id, String)], id: Id, base: &str) -> String {
    let keys = by_menu.iter().find(|(i, _)| *i == id).map(|(_, k)| k.as_str()).unwrap_or("");
    if keys.is_empty() { base.to_string() } else { format!("{base} ({keys})") }
}

/// Varispeed's next speed from `v`, a step up or down: `step` semitones
/// (multiplying) or, with `percent`, `step` percent of normal speed
/// (adding); kept within `min..=max` (fractions of normal speed). Lands on
/// exactly normal speed when it passes within a hair of it.
fn next_speed(v: f64, up: bool, step: f64, percent: bool, min: f64, max: f64) -> f64 {
    let dir = if up { 1.0 } else { -1.0 };
    let next = if percent { v + dir * step / 100.0 } else { v * 2f64.powf(dir * step / 12.0) };
    let (lo, hi) = (min.clamp(0.01, 1.0), max.max(1.0));
    let next = next.clamp(lo, hi);
    if (next - 1.0).abs() < 1e-6 { 1.0 } else { next }
}

/// Scrubbing from `from` to `to` in about `dur` frames of listening: where
/// to start playing and how fast (backwards when `to < from`). Faster for
/// longer moves, up to 16 times; never slower than normal. A move too long
/// for that plays just the part leading up to `to`. None for no move.
fn scrub_plan(from: usize, to: usize, dur: f64) -> Option<(usize, f64)> {
    if from == to {
        return None;
    }
    let dist = from.abs_diff(to) as f64;
    let speed = (dist / dur.max(1.0)).clamp(1.0, 16.0);
    let span = dist.min(speed * dur.max(1.0)) as usize;
    Some((if to > from { to - span } else { to + span }, speed))
}

#[cfg(test)]
mod menu_tests {
    use super::KEY_MENUS;

    #[test]
    fn every_key_command_is_in_a_menu_once() {
        let listed: Vec<&str> = KEY_MENUS.iter().flat_map(|(_, _, c)| c.iter().copied()).collect();
        for (id, _) in crate::keymap::key_commands() {
            assert_eq!(listed.iter().filter(|x| **x == id).count(), 1, "{id} should be in the menus once");
        }
        let keys: Vec<&str> = crate::keymap::key_commands().into_iter().map(|(id, _)| id).collect();
        for id in &listed {
            assert!(keys.contains(id), "{id} isn't a key command");
        }
        assert!(keys.len() <= (crate::ids::KEY_CMD_LAST - crate::ids::KEY_CMD_BASE + 1) as usize);
        assert!(fastedit_core::time::ZOOM_LEVELS.len() <= (crate::ids::ZOOM_SET_LAST - crate::ids::ZOOM_SET_BASE + 1) as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::{next_speed, scrub_plan};

    #[test]
    fn varispeed_steps_and_limits() {
        // A semitone up and back down returns to normal exactly.
        let up = next_speed(1.0, true, 1.0, false, 0.25, 4.0);
        assert!((up - 1.059_463).abs() < 1e-5, "{up}");
        assert_eq!(next_speed(up, false, 1.0, false, 0.25, 4.0), 1.0);
        // Percent steps add.
        assert!((next_speed(1.0, true, 10.0, true, 0.25, 4.0) - 1.1).abs() < 1e-9);
        assert!((next_speed(0.3, false, 10.0, true, 0.25, 4.0) - 0.25).abs() < 1e-9, "stops at the slowest");
        assert_eq!(next_speed(1.9, true, 50.0, true, 0.5, 2.0), 2.0, "stops at the fastest");
        // Twelve semitones double it, capped by the fastest.
        assert!((next_speed(1.0, true, 12.0, false, 0.25, 4.0) - 2.0).abs() < 1e-9);
        assert_eq!(next_speed(3.0, true, 12.0, false, 0.25, 4.0), 4.0);
    }

    #[test]
    fn scrub_covers_the_move_in_about_the_set_time() {
        // 1 s step at 44.1 kHz in 150 ms: about 6.7 times, the whole step.
        let (start, speed) = scrub_plan(0, 44100, 6615.0).unwrap();
        assert_eq!(start, 0);
        assert!((speed - 6.667).abs() < 0.01, "{speed}");
        // Backwards: starts where we were, plays back to the new spot.
        assert_eq!(scrub_plan(44100, 0, 6615.0).unwrap().0, 44100);
        // A tiny move plays at normal speed.
        assert_eq!(scrub_plan(1000, 1100, 6615.0), Some((1000, 1.0)));
        // A huge move: 16 times, only the last 16 × 150 ms before the target.
        let (start, speed) = scrub_plan(0, 44100 * 60, 6615.0).unwrap();
        assert_eq!(speed, 16.0);
        assert_eq!(start, 44100 * 60 - 16 * 6615);
        assert_eq!(scrub_plan(5, 5, 6615.0), None);
    }
}

/// 40 ms UI tick: free retired engine objects, notice playback ending,
/// recover from device loss, keep the status bar current while playing.
fn tick() {
    crate::recording::tick();
    with(|s| {
        let Some(en) = s.engine.as_mut() else { return };
        let ev = en.poll();
        if ev.device_error {
            let _ = en.reopen();
            if let Some(doc) = &s.doc {
                let a = Arc::new(doc.audio().clone());
                s.engine.as_mut().unwrap().set_source(a);
            }
            s.speech.say("Audio device changed");
            return;
        }
        if ev.fault {
            s.scan = None;
            s.say("Playback stopped because of an internal error");
            s.update_status();
            return;
        }
        if let Some(p) = &s.seek_preview {
            let due = p.stop_at.is_some_and(|t| std::time::Instant::now() >= t);
            if due || ev.finished || s.engine.as_ref().is_some_and(|e| e.state() == PlayState::Stopped) {
                s.end_seek_preview();
            }
            return;
        }
        if ev.finished && s.scan.is_none() {
            if s.settings.reset_speed_on_stop {
                s.play_speed = 1.0;
            }
            s.update_status();
        } else if s.is_playing() {
            s.update_status();
        }
    });
}

// ----------------------------------------------------------------- State ops

impl App {
    pub fn say(&mut self, text: &str) {
        self.speech.say(text);
    }

    pub fn rate(&self) -> u32 {
        self.doc.as_ref().map_or(44100, Document::rate)
    }

    pub fn fmt(&self, frames: usize) -> String {
        time::format_frames(frames, self.rate(), self.time_format())
    }

    /// The time format in use now ("Follow the zoom step" resolved against
    /// the current zoom).
    pub fn time_format(&self) -> time::TimeFormat {
        self.settings.time_format.for_step(self.zoom_step())
    }

    /// The transport's state. The audio heard after moving while stopped
    /// doesn't count as playing.
    pub fn play_state(&self) -> PlayState {
        match &self.engine {
            Some(e) if self.seek_preview.is_none() => e.state(),
            _ => PlayState::Stopped,
        }
    }

    pub fn is_playing(&self) -> bool {
        self.play_state() != PlayState::Stopped
    }

    /// Playback position while playing, otherwise the cursor.
    pub fn here(&self) -> usize {
        match (&self.engine, &self.doc) {
            (Some(e), Some(_)) if self.is_playing() => e.position(),
            (_, Some(d)) => d.cursor(),
            _ => 0,
        }
    }

    /// Stop the audio heard after moving while stopped, if it's playing.
    fn end_seek_preview(&mut self) {
        if self.seek_preview.take().is_some()
            && let Some(en) = self.engine.as_mut()
        {
            en.stop();
            en.set_speed(1.0);
        }
    }

    /// After a marker moved from `from` to `to` (Settings: "Also when moving
    /// the start and finish markers"). For the finish marker the short piece
    /// ends at it, so you hear what the selection now ends on.
    fn marker_preview(&mut self, from: usize, to: usize, finish: bool) {
        if self.settings.seek_audio_markers && !self.is_playing() {
            self.seek_preview_at(from, to, finish);
        }
    }

    /// After the cursor moved from `from` to `to` while stopped: play a
    /// short piece at `to`, or scrub across what was passed over (Settings).
    fn seek_preview(&mut self, from: usize, to: usize) {
        self.seek_preview_at(from, to, false);
    }

    /// `ends_here`: the short piece ends at `to` instead of starting there.
    fn seek_preview_at(&mut self, from: usize, to: usize, ends_here: bool) {
        self.end_seek_preview();
        // Nothing moved (a marker blocked by the other one, the cursor at
        // an end of the sound): play nothing, so the same piece repeating
        // isn't mistaken for a step too small to hear.
        if !self.settings.seek_audio || from == to {
            return;
        }
        let (Some(doc), Some(en)) = (&self.doc, self.engine.as_mut()) else { return };
        let rate = doc.rate() as f64;
        let len = doc.len();
        let dur = (self.settings.seek_audio_ms as f64 / 1000.0 * rate).max(1.0);
        en.set_processor(None);
        let stop_at = match self.settings.seek_audio_mode {
            SeekAudio::Snippet => {
                let (start, end) = if ends_here {
                    (to.saturating_sub(dur as usize), to.min(len))
                } else {
                    (to, (to + dur as usize).min(len))
                };
                if end <= start {
                    return;
                }
                en.play(start, start..end, false);
                None
            }
            SeekAudio::Scrub => {
                let Some((start, speed)) = scrub_plan(from, to, dur) else { return };
                let start = start.min(len);
                if to > from {
                    en.play(start, start..to, false);
                    en.set_speed(speed);
                    None
                } else {
                    en.play(start, 0..len, false);
                    en.set_speed(-speed);
                    let secs = (start - to) as f64 / (speed * rate);
                    Some(std::time::Instant::now() + std::time::Duration::from_secs_f64(secs))
                }
            }
        };
        self.seek_preview = Some(SeekPreview { stop_at });
    }

    /// Slash: turn hearing the audio when moving while stopped on or off.
    pub fn toggle_seek_audio(&mut self) {
        self.settings.seek_audio = !self.settings.seek_audio;
        let _ = self.settings.save();
        if !self.settings.seek_audio {
            self.end_seek_preview();
        }
        let msg = match (self.settings.seek_audio, self.settings.seek_audio_mode) {
            (false, _) => "Seek audio off",
            (true, SeekAudio::Snippet) => "Seek audio on",
            (true, SeekAudio::Scrub) => "Scrubbing on",
        };
        self.say(msg);
    }

    // ---- channels ----

    /// Give the engine the channel selection and how unselected channels
    /// play.
    fn sync_channels(&mut self) {
        let mask = self.doc.as_ref().map_or(ChannelMask::ALL, Document::channel_mask);
        let mode = self.settings.channel_playback;
        if let Some(en) = self.engine.as_mut() {
            en.set_channels(mask, mode);
        }
    }

    /// Tab / Shift+Tab (Sound Forge): step the channel selection through
    /// the channels, and say which are selected now.
    pub fn cycle_channels(&mut self, forward: bool) {
        if !self.need_doc() {
            return;
        }
        let d = self.doc.as_mut().unwrap();
        if d.channels() < 2 {
            self.say("Mono");
            return;
        }
        d.cycle_channels(forward);
        self.channels_changed();
    }

    pub fn set_channel_mask(&mut self, mask: ChannelMask) {
        if !self.need_doc() {
            return;
        }
        self.doc.as_mut().unwrap().set_channel_mask(mask);
        self.channels_changed();
    }

    fn channels_changed(&mut self) {
        self.sync_channels();
        self.update_status();
        let msg = self.channels_text();
        self.say(&msg);
    }

    /// "Left", "Both channels", "Channels 1 and 3".
    pub fn channels_text(&self) -> String {
        self.doc.as_ref().map_or_else(String::new, |d| d.channel_mask().describe(d.channels()))
    }

    /// Require an open document; announce if there isn't one.
    pub fn need_doc(&mut self) -> bool {
        if self.doc.is_none() {
            self.say("No sound open");
            return false;
        }
        true
    }

    /// Give the engine the current sound (after an edit, a switch, or a
    /// preview that swapped its source). With no sound open it gets an
    /// empty one, so a closed sound's or a preview's audio is let go.
    pub fn sync_engine(&mut self) {
        let Some(en) = self.engine.as_mut() else { return };
        let audio = match &self.doc {
            Some(doc) => doc.audio().clone(),
            None => Audio::silence(44100, 2, 0),
        };
        en.set_source(Arc::new(audio));
        self.sync_channels();
    }

    /// Add `doc` to the open sounds and make it current.
    pub fn add_doc(&mut self, mut doc: Document) {
        doc.undo_limit = self.settings.undo_limit;
        self.leave_current();
        self.with_sounds(|list, cur| {
            list.add(cur, Parked { doc, prev_sel: None, stored_sel: None });
        });
        self.sync_engine();
        self.refresh();
    }

    pub fn refresh(&mut self) {
        let title = match &self.doc {
            Some(d) => format!("{}{} - FastEdit", self.current_name(), if d.modified { " *" } else { "" }),
            None => "FastEdit".into(),
        };
        self.frame.set_title(&title);
        self.update_window_menu();
        self.update_status();
    }

    // ---- open sounds ----

    /// Run a doc-list operation with the current sound handed to it (the
    /// document and its selection memories), then take back whichever
    /// sound is current afterwards.
    fn with_sounds<R>(&mut self, f: impl FnOnce(&mut DocList<Parked>, &mut Option<Parked>) -> R) -> R {
        let mut cur = self.doc.take().map(|doc| Parked {
            doc,
            prev_sel: self.prev_sel.take(),
            stored_sel: self.stored_sel.take(),
        });
        let r = f(&mut self.sounds, &mut cur);
        match cur {
            Some(p) => {
                self.doc = Some(p.doc);
                self.prev_sel = p.prev_sel;
                self.stored_sel = p.stored_sel;
            }
            None => {
                self.doc = None;
                self.prev_sel = None;
                self.stored_sel = None;
            }
        }
        r
    }

    /// Stop everything tied to the current sound before another becomes
    /// current: playback, scanning, an effect preview, the selection that
    /// playback was following.
    fn leave_current(&mut self) {
        self.seek_preview = None;
        self.scan = None;
        self.play_sel = None;
        if let Some(en) = self.engine.as_mut() {
            en.stop();
            en.set_speed(1.0);
            en.set_processor(None);
        }
    }

    /// Every open sound's name (told apart when two share a file name) and
    /// modified state, in Window-menu order.
    fn sound_names(&self) -> Vec<(String, bool)> {
        let entries = self.sounds.entries(self.doc.as_ref().map(|d| (d.title(), d.modified)));
        let titles: Vec<String> = entries.iter().map(|e| e.0.clone()).collect();
        docs::display_names(&titles).into_iter().zip(entries.into_iter().map(|e| e.1)).collect()
    }

    /// The current sound's name, as the Window menu shows it.
    pub fn current_name(&self) -> String {
        self.sounds
            .current()
            .and_then(|i| self.sound_names().into_iter().nth(i))
            .map(|(name, _)| name)
            .or_else(|| self.doc.as_ref().map(Document::title))
            .unwrap_or_default()
    }

    /// "tone.wav, 2 of 3" for the current sound.
    fn position_text(&self) -> String {
        match self.sounds.current() {
            Some(i) => docs::position_text(&self.current_name(), i, self.sounds.len()),
            None => "No sound open".into(),
        }
    }

    /// Whether any open sound has unsaved changes.
    pub fn any_modified(&self) -> bool {
        self.sound_names().iter().any(|e| e.1)
    }

    pub fn sound_count(&self) -> usize {
        self.sounds.len()
    }

    /// Make sound `i` (0-based, Window-menu order) current: playback stops
    /// and the engine gets the new sound. `speak` announces "name, n of m"
    /// (the switch commands' own feedback). False if there's no such sound.
    pub fn switch_sound(&mut self, i: usize, speak: bool) -> bool {
        if i >= self.sounds.len() {
            return false;
        }
        if self.sounds.current() != Some(i) {
            self.leave_current();
            self.with_sounds(|list, cur| list.switch_to(cur, i));
            self.sync_engine();
        }
        self.refresh();
        if speak {
            let msg = self.position_text();
            self.say(&msg);
        }
        true
    }

    /// Next sound (Ctrl+Tab, Ctrl+F6) or previous, wrapping around.
    pub fn step_sound(&mut self, forward: bool) {
        match self.sounds.step(forward) {
            Some(i) => {
                self.switch_sound(i, true);
            }
            None => self.say("No sound open"),
        }
    }

    /// Window menu item / "switch to sound N" command (1-based `n`).
    pub fn switch_to_number(&mut self, n: usize) {
        if !self.switch_sound(n.saturating_sub(1), true) {
            let msg = if self.sounds.is_empty() { "No sound open".to_string() } else { format!("No sound {n}") };
            self.say(&msg);
        }
    }

    /// Close the current sound without asking; its neighbour becomes
    /// current. Returns the closed sound's name.
    fn close_current(&mut self) -> Option<String> {
        let name = self.doc.as_ref().map(|_| self.current_name())?;
        self.leave_current();
        self.with_sounds(|list, cur| list.close_current(cur));
        self.sync_engine();
        self.refresh();
        Some(name)
    }

    fn is_modified(&self, i: usize) -> bool {
        self.sound_names().get(i).is_some_and(|e| e.1)
    }

    /// Edit > Paste as New Sound: a new sound holding the clipboard, at
    /// the clipboard's rate and channels.
    pub fn paste_new(&mut self) {
        let Some(clip) = self.clipboard.clone() else {
            self.say("Clipboard is empty");
            return;
        };
        let len = time::format_frames(clip.len(), clip.rate(), self.time_format());
        self.add_doc(Document::new(clip, None));
        let msg = format!("New sound from the clipboard, {len}. {}", self.position_text());
        self.say(&msg);
    }

    pub fn update_status(&mut self) {
        self.follow_selection();
        let Some(doc) = &self.doc else {
            self.frame.set_status_text("No sound", 0);
            self.frame.set_status_text("", 1);
            self.frame.set_status_text(&format!("Zoom {}", time::describe_step(self.zoom_step())), 2);
            return;
        };
        let sel = doc.selection();
        let pos = self.fmt(self.here());
        let s0 = format!("Position {pos} of {}", self.fmt(doc.len()));
        let mut s1 = format!("Selection {} to {} ({})", self.fmt(sel.start), self.fmt(sel.end), self.fmt(sel.len()));
        if !doc.all_channels() {
            s1 = format!("{s1}, {}", doc.channel_mask().describe(doc.channels()));
        }
        let s2 = format!("Zoom {}", time::describe_step(self.zoom_step()));
        self.frame.set_status_text(&s0, 0);
        self.frame.set_status_text(&s1, 1);
        self.frame.set_status_text(&s2, 2);
        self.panel.set_accessibility_value(&format!("{s0}, {s1}"));
    }

    /// While playing the selection, keep the engine's play region on the
    /// markers, so moving them changes what you hear immediately. Called from
    /// `update_status`, which every marker change already goes through.
    fn follow_selection(&mut self) {
        if !self.is_playing() {
            self.play_sel = None;
            return;
        }
        let (Some(current), Some(doc), None) = (&self.play_sel, &self.doc, &self.scan) else { return };
        let sel = doc.selection().range();
        if sel.is_empty() || sel == *current {
            return;
        }
        self.play_sel = Some(sel.clone());
        if let Some(en) = self.engine.as_mut() {
            en.set_region(sel);
        }
    }

    /// After any edit: hand the new audio to the engine, update UI, speak.
    pub fn edited(&mut self, message: &str) {
        self.sync_engine();
        self.refresh();
        if !message.is_empty() {
            self.say(message);
        }
    }

    // ---- transport ----

    /// Play key `key` (0 = F2, 1 = F3, 2 = F4) as configured in Settings.
    pub fn play_key(&mut self, key: usize) {
        let mode = self.settings.play[key.min(2)];
        self.play(mode);
    }

    pub fn play(&mut self, mode: PlayMode) {
        if !self.need_doc() {
            return;
        }
        let doc = self.doc.as_ref().unwrap();
        let roll = (self.settings.roll_secs * doc.rate() as f64) as usize;
        let (from, region, looping) = mode.resolve(doc, roll);
        if region.is_empty() {
            self.say("Nothing to play");
            return;
        }
        let follows = matches!(mode, PlayMode::Selection | PlayMode::LoopSelection) && region == doc.selection().range();
        self.play_sel = follows.then(|| region.clone());
        self.seek_preview = None;
        if let Some(en) = self.engine.as_mut() {
            en.set_processor(None);
            en.play(from, region, looping);
            if self.play_speed != 1.0 {
                en.set_speed(self.play_speed);
            }
        } else {
            self.say("No audio output device");
        }
    }

    /// Space in "play and stop" mode: stop if playing or paused, otherwise
    /// play from the cursor. Stopping puts you back where playback started
    /// (the cursor isn't moved), so Space again replays the same spot; Enter
    /// is the one that carries on from where you are.
    pub fn play_stop(&mut self) {
        match self.engine.as_ref().map(|_| self.play_state()) {
            Some(PlayState::Playing) => self.stop_with(false),
            // Paused (e.g. with Enter): carry on from where it paused.
            Some(PlayState::Paused) => {
                if let Some(en) = self.engine.as_mut() {
                    en.set_paused(false);
                }
            }
            _ => self.play(PlayMode::FromCursor),
        }
    }

    /// Space (default) and Enter (in "play and stop" mode): pause while
    /// playing, resume while paused, play from the cursor when stopped.
    pub fn toggle_play(&mut self) {
        match self.engine.as_ref().map(|_| self.play_state()) {
            Some(PlayState::Playing | PlayState::Paused) => self.pause(),
            _ => self.play(PlayMode::FromCursor),
        }
    }

    /// F8 / Escape: stop, moving the cursor to the stop point if Settings say so.
    pub fn stop(&mut self) {
        self.stop_with(self.settings.stop_moves_cursor);
    }

    /// Stop playback; `moves` puts the cursor where playback stopped.
    fn stop_with(&mut self, moves: bool) {
        self.scan = None;
        self.end_seek_preview();
        let was = self.is_playing();
        if was && self.settings.reset_speed_on_stop {
            self.play_speed = 1.0;
        }
        let pos = self.here();
        if let Some(en) = self.engine.as_mut() {
            en.stop();
            en.set_speed(1.0);
        }
        if let Some(doc) = self.doc.as_mut() {
            if was && moves {
                doc.set_cursor(pos);
            }
            let at = if moves { pos } else { doc.cursor() };
            if self.settings.speak_on_stop {
                let t = self.fmt(at);
                self.say(&t);
            }
        }
        self.update_status();
    }

    /// K: play forward at normal speed. Ends any scan, resumes if paused,
    /// and starts from the cursor if stopped.
    pub fn normal_play(&mut self) {
        if !self.need_doc() {
            return;
        }
        self.play_speed = 1.0;
        if !self.is_playing() {
            self.play(PlayMode::FromCursor);
            return;
        }
        self.scan = None;
        if let Some(en) = self.engine.as_mut() {
            en.set_speed(1.0);
            en.set_paused(false);
        }
        self.update_status();
    }

    pub fn pause(&mut self) {
        self.end_seek_preview();
        let Some(en) = self.engine.as_mut() else { return };
        match en.state() {
            PlayState::Playing => {
                en.set_paused(true);
                if self.settings.speak_on_pause {
                    self.say("Paused");
                }
            }
            PlayState::Paused => en.set_paused(false),
            PlayState::Stopped => {}
        }
    }

    pub fn scan_start(&mut self, key: i32, forward: bool) {
        if !self.need_doc() || self.scan.is_some() {
            return;
        }
        self.end_seek_preview();
        let resume = self.is_playing();
        if !resume {
            let cursor = self.doc.as_ref().unwrap().cursor();
            let len = self.doc.as_ref().unwrap().len();
            if let Some(en) = self.engine.as_mut() {
                en.play(cursor, 0..len, false);
            }
        }
        if let Some(en) = self.engine.as_mut() {
            en.set_paused(false);
            let speed = self.settings.scan_speed;
            en.set_speed(if forward { speed } else { -speed });
        }
        self.scan = Some(Scan { key, resume });
    }

    pub fn scan_end(&mut self, key: i32) {
        let Some(scan) = self.scan.take_if(|s| s.key == key) else { return };
        let speed = self.play_speed;
        if let Some(en) = self.engine.as_mut() {
            en.set_speed(speed);
        }
        if !scan.resume {
            let pos = self.here();
            if let Some(en) = self.engine.as_mut() {
                en.stop();
            }
            if let Some(d) = self.doc.as_mut() {
                d.set_cursor(pos);
            }
            let t = self.fmt(pos);
            self.say(&t);
        }
        self.update_status();
    }

    // ---- navigation ----

    pub fn move_to(&mut self, frame: usize) {
        self.move_to_quiet(frame, false);
    }

    /// Move the cursor (or seek playback). `quiet` suppresses the spoken
    /// position, honouring "speak while seeking" for arrow-key moves.
    fn move_to_quiet(&mut self, frame: usize, quiet: bool) {
        if !self.need_doc() {
            return;
        }
        let len = self.doc.as_ref().unwrap().len();
        let f = frame.min(len);
        if self.is_playing() {
            // Seeking out of the selection plays on through the whole sound,
            // so stop tying playback to the markers.
            if self.play_sel.as_ref().is_some_and(|r| !r.contains(&f)) {
                self.play_sel = None;
            }
            if let Some(en) = self.engine.as_mut() {
                en.seek(f);
            }
        } else {
            let from = self.doc.as_ref().unwrap().cursor();
            self.doc.as_mut().unwrap().set_cursor(f);
            self.seek_preview(from, f);
        }
        if !quiet {
            let t = self.fmt(f);
            self.say(&t);
        }
        self.update_status();
    }

    pub fn seek_steps(&mut self, steps: isize) {
        if !self.need_doc() {
            return;
        }
        let step = self.zoom_step().frames(self.rate()) as isize;
        let target = (self.here() as isize + steps * step).max(0) as usize;
        let quiet = !self.settings.speak_while_seeking;
        self.move_to_quiet(target, quiet);
    }

    fn step_frames(&self) -> isize {
        self.zoom_step().frames(self.rate()) as isize
    }

    /// Move by `steps` zoom steps (Page Up/Down use 10 or 100).
    pub fn seek_by(&mut self, amount: crate::keymap::Amount) {
        if !self.need_doc() {
            return;
        }
        let delta = self.amount_frames(amount);
        let target = (self.here() as isize + delta).max(0) as usize;
        let quiet = !self.settings.speak_while_seeking;
        self.move_to_quiet(target, quiet);
    }

    fn amount_frames(&self, amount: crate::keymap::Amount) -> isize {
        match amount {
            crate::keymap::Amount::Steps(n) => n as isize * self.step_frames(),
            crate::keymap::Amount::Samples(n) => n as isize,
        }
    }

    /// Sound Forge Shift+arrows: extend the selection from the cursor. The
    /// cursor moves with the growing edge; the other end stays put. Starting
    /// with no selection (or the cursor away from it) starts at the cursor.
    pub fn extend_by(&mut self, amount: crate::keymap::Amount) {
        if !self.need_doc() {
            return;
        }
        let delta = self.amount_frames(amount);
        // While playing, extend exactly as when stopped (from the cursor or
        // selection edge, not the playback position) and leave playback
        // alone: it doesn't start following the changed selection.
        if self.is_playing() {
            self.play_sel = None;
        }
        let d = self.doc.as_mut().unwrap();
        let from = d.cursor();
        d.extend_selection(delta);
        // The cursor is the edge that moved.
        let (to, sel) = (d.cursor(), d.selection());
        self.marker_preview(from, to, !sel.is_empty() && to == sel.end);
        if self.settings.speak_marker_nudge {
            let len = self.doc.as_ref().unwrap().selection().len();
            let msg = format!("Selection {}", self.fmt(len));
            self.say(&msg);
        }
        self.update_status();
    }

    fn say_selection(&mut self) {
        let len = self.doc.as_ref().map_or(0, |d| d.selection().len());
        let msg = format!("Selection {}", self.fmt(len));
        self.update_status();
        self.say(&msg);
    }

    /// Select from the cursor to the start (`to_end` false) or end of the sound.
    pub fn select_to(&mut self, to_end: bool) {
        if !self.need_doc() {
            return;
        }
        self.doc.as_mut().unwrap().select_to_edge(to_end);
        self.say_selection();
    }

    /// `;` halves and `'` doubles the selection's length, from its start.
    pub fn scale_selection(&mut self, double: bool) {
        if !self.need_doc() {
            return;
        }
        if !self.doc.as_mut().unwrap().scale_selection(double) {
            self.say("No selection");
            return;
        }
        self.say_selection();
    }

    /// `<` / `>`: move the selection back or forward by its own length.
    pub fn shift_selection(&mut self, forward: bool) {
        if !self.need_doc() {
            return;
        }
        if !self.doc.as_mut().unwrap().shift_selection(forward) {
            self.say("No selection");
            return;
        }
        let start = self.doc.as_ref().unwrap().selection().start;
        let msg = format!("Selection from {}", self.fmt(start));
        self.update_status();
        self.say(&msg);
    }

    /// S or `/`: clear the selection, or bring the cleared one back.
    pub fn toggle_selection(&mut self) {
        if !self.need_doc() {
            return;
        }
        let d = self.doc.as_mut().unwrap();
        let sel = d.selection();
        if !sel.is_empty() {
            self.prev_sel = Some((sel.start, sel.end));
            d.select_none();
            self.update_status();
            self.say("Selection cleared");
        } else if let Some((a, b)) = self.prev_sel {
            d.set_selection(a, b);
            self.say_selection();
        } else {
            self.say("No selection to restore");
        }
    }

    // ---- loop points ----

    /// Edit > Loop Points > Set to Selection.
    pub fn loop_to_selection(&mut self) {
        if !self.need_doc() {
            return;
        }
        let d = self.doc.as_mut().unwrap();
        let sel = d.selection();
        let Some(lp) = fastedit_core::LoopPoints::new(sel.start as u64, sel.end as u64) else {
            self.say("Select the part to loop first");
            return;
        };
        if d.set_loop_points("Set loop points", Some(lp)) {
            let msg = format!("Loop from {} to {}", self.fmt(sel.start), self.fmt(sel.end));
            self.refresh();
            self.say(&msg);
        } else {
            self.say("That's already the loop");
        }
    }

    /// Edit > Loop Points > Select Loop.
    pub fn select_loop(&mut self) {
        if !self.need_doc() {
            return;
        }
        let d = self.doc.as_mut().unwrap();
        let Some(lp) = d.loop_points() else {
            self.say("No loop points");
            return;
        };
        d.set_selection(lp.start as usize, lp.end as usize);
        let msg = format!("Loop selected, {} to {}", self.fmt(lp.start as usize), self.fmt(lp.end as usize));
        self.update_status();
        self.say(&msg);
    }

    /// Edit > Loop Points > Remove.
    pub fn remove_loop(&mut self) {
        if !self.need_doc() {
            return;
        }
        if self.doc.as_mut().unwrap().set_loop_points("Remove loop points", None) {
            self.refresh();
            self.say("Loop points removed");
        } else {
            self.say("No loop points");
        }
    }

    /// Number pad 5: jump to the other end of the selection.
    pub fn cursor_other_end(&mut self) {
        if !self.need_doc() {
            return;
        }
        let d = self.doc.as_ref().unwrap();
        let (sel, cur) = (d.selection(), d.cursor());
        let to = if cur == sel.start { sel.end } else { sel.start };
        self.move_to(to);
    }

    /// Varispeed (F3 / Shift+F3): playback a step faster or slower (a
    /// semitone by default), pitched like tape, within the limits set in
    /// Settings > Behavior. K returns to normal speed.
    pub fn change_speed(&mut self, up: bool) {
        let s = &self.settings;
        let v = next_speed(
            self.play_speed,
            up,
            s.speed_step,
            s.speed_step_unit == crate::settings::SpeedUnit::Percent,
            s.speed_min_pct / 100.0,
            s.speed_max_pct / 100.0,
        );
        self.play_speed = v;
        if self.is_playing() && self.scan.is_none() {
            if let Some(en) = self.engine.as_mut() {
                en.set_speed(v);
            }
        }
        if self.settings.speak_speed {
            self.say(&format!("Speed {:.0} percent", v * 100.0));
        }
    }

    /// GoldWave Shift+[ / Shift+]: play the pre-roll length up to a marker.
    pub fn play_up_to_marker(&mut self, finish: bool) {
        if !self.need_doc() {
            return;
        }
        let d = self.doc.as_ref().unwrap();
        let sel = d.selection();
        let to = if finish { sel.end } else { sel.start };
        let roll = (self.settings.roll_secs * d.rate() as f64) as usize;
        let from = to.saturating_sub(roll);
        if from == to {
            self.say("Nothing to play");
            return;
        }
        self.play_sel = None;
        let speed = self.play_speed;
        if let Some(en) = self.engine.as_mut() {
            en.set_processor(None);
            en.play(from, from..to, false);
            if speed != 1.0 {
                en.set_speed(speed);
            }
        }
    }

    /// GoldWave Shift+Home / Shift+End / Ctrl+Shift+Home / Ctrl+Shift+End:
    /// move the start (`finish` false) or finish marker to the beginning,
    /// the end, or the other marker.
    pub fn marker_to(&mut self, finish: bool, target: MarkerTarget) {
        if !self.need_doc() {
            return;
        }
        let d = self.doc.as_mut().unwrap();
        let sel = d.selection();
        let at = match target {
            MarkerTarget::Beginning => 0,
            MarkerTarget::End => d.len(),
            MarkerTarget::OtherMarker => {
                if finish {
                    sel.start
                } else {
                    sel.end
                }
            }
        };
        if finish {
            d.set_selection(sel.start, at);
        } else {
            d.set_selection(at, sel.end);
        }
        self.marker_preview(if finish { sel.end } else { sel.start }, at, finish);
        let msg = format!("{} {}", if finish { "Finish" } else { "Start" }, self.fmt(at));
        self.update_status();
        self.say(&msg);
    }

    pub fn store_selection(&mut self) {
        if !self.need_doc() {
            return;
        }
        let sel = self.doc.as_ref().unwrap().selection();
        self.stored_sel = Some((sel.start, sel.end));
        self.say("Selection stored");
    }

    pub fn recall_selection(&mut self) {
        if !self.need_doc() {
            return;
        }
        let Some((a, b)) = self.stored_sel else {
            self.say("No stored selection");
            return;
        };
        self.doc.as_mut().unwrap().set_selection(a, b);
        self.say_selection();
    }

    /// GoldWave Ctrl+B / Ctrl+E / Ctrl+F: paste at the beginning, the end or
    /// the finish marker.
    pub fn paste_where(&mut self, place: PasteWhere) {
        if !self.need_doc() {
            return;
        }
        let Some(clip) = self.clipboard.clone() else {
            self.say("Clipboard is empty");
            return;
        };
        self.stop_for_edit();
        let d = self.doc.as_mut().unwrap();
        let (at, label) = match place {
            PasteWhere::Beginning => (0, "Paste at beginning"),
            PasteWhere::End => (d.len(), "Paste at end"),
            PasteWhere::Finish => (d.selection().end, "Paste at finish"),
        };
        d.paste_at(label, at, &clip);
        let len = self.fmt(clip.len());
        self.edited(&format!("Pasted {len}"));
    }

    /// GoldWave Ctrl+K: overwrite from the start marker with the clipboard.
    pub fn overwrite(&mut self) {
        if !self.need_doc() {
            return;
        }
        let Some(clip) = self.clipboard.clone() else {
            self.say("Clipboard is empty");
            return;
        };
        self.stop_for_edit();
        let d = self.doc.as_mut().unwrap();
        let at = d.selection().start;
        d.overwrite(at, &clip);
        let len = self.fmt(clip.len());
        self.edited(&format!("Overwrote {len}"));
    }

    /// Replace the selection with the clipboard.
    pub fn replace_selection(&mut self) {
        if !self.need_doc() {
            return;
        }
        let Some(clip) = self.clipboard.clone() else {
            self.say("Clipboard is empty");
            return;
        };
        self.stop_for_edit();
        if self.doc.as_mut().unwrap().replace_selection(&clip) {
            let len = self.fmt(clip.len());
            self.edited(&format!("Replaced with {len}"));
        } else {
            self.say("No selection");
        }
    }

    /// Apply new settings from the dialog and save them.
    pub fn apply_settings(&mut self, new: Settings) {
        let old = std::mem::replace(&mut self.settings, new.clone());
        let s = new;
        let mut notes: Vec<String> = Vec::new();

        if s.device != old.device {
            self.scan = None;
            let result = match self.engine.as_mut() {
                Some(en) => en.reconfigure(s.device.clone()),
                None => Engine::new(s.device.clone()).map(|en| self.engine = Some(en)),
            };
            match result {
                Ok(()) => {
                    let en = self.engine.as_ref().unwrap();
                    notes.push(if en.used_fallback {
                        "Chosen device not found; using the default".into()
                    } else {
                        format!("Playing through {}", en.device_name)
                    });
                }
                Err(e) => notes.push(format!("Could not open the audio device: {e}")),
            }
            self.sync_engine();
        }
        if s.speech_backend != old.speech_backend {
            self.speech.set_backend(s.speech_backend.clone());
        }
        if old.save_format != s.save_format {
            self.save_format = s.save_format;
        }
        if let Some(d) = self.doc.as_mut() {
            d.undo_limit = s.undo_limit;
        }
        for p in self.sounds.parked_mut() {
            p.doc.undo_limit = s.undo_limit;
        }
        // Sounds opened or edited from now on go where this says; what's
        // already loaded stays where it is.
        if (s.storage, &s.cache_dir) != (old.storage, &old.cache_dir)
            && let Err(e) = crate::settings::apply_storage(&s)
        {
            notes.push(e);
        }
        // "Space and Enter keys" rebinds Space and Enter in the keymap.
        if s.space_stops != self.keymap.space_stops() {
            self.keymap.set_space_stops(s.space_stops);
            if let Err(e) = self.keymap.save() {
                notes.push(format!("Could not save shortcuts: {e}"));
            }
        }
        self.sync_channels();
        if !s.seek_audio {
            self.end_seek_preview();
        }
        self.update_play_labels();
        let failed_save = s.save().err();
        // Enable speech last so turning it on is confirmed aloud, and turning
        // it off is confirmed before going quiet.
        let speech_on = s.speech_enabled;
        if !speech_on {
            self.speech.say("Speech off");
        }
        self.speech.set_enabled(speech_on);
        if let Some(e) = failed_save {
            notes.push(format!("Settings could not be saved: {e}"));
        }
        self.update_status();
        let msg = if notes.is_empty() { "Settings saved".to_string() } else { notes.join(". ") };
        self.speech.speak(&msg, Priority::Interrupt);
    }

    /// Note the folder a file was opened from (`save` false) or saved to,
    /// for the next Open / Save As (when Settings say to remember).
    pub fn remember_folder(&mut self, save: bool, folder: PathBuf) {
        if !self.settings.remember_dirs {
            return;
        }
        let slot = if save { &mut self.settings.last_save_dir } else { &mut self.settings.last_open_dir };
        if slot.as_ref() != Some(&folder) {
            *slot = Some(folder);
            let _ = self.settings.save();
        }
    }

    /// The step moves and nudges go by: the custom one, or the zoom level.
    pub fn zoom_step(&self) -> time::Step {
        self.custom_zoom.unwrap_or(ZOOM_LEVELS[self.zoom.min(ZOOM_LEVELS.len() - 1)])
    }

    pub fn zoom(&mut self, finer: bool) {
        let z = match self.custom_zoom.take() {
            // From a custom step: the level next to it.
            Some(step) => time::level_beside(step, self.rate(), finer),
            None if finer => self.zoom.saturating_sub(1),
            None => (self.zoom + 1).min(ZOOM_LEVELS.len() - 1),
        };
        self.set_zoom(z, None);
    }

    /// Zoom to level `level`, or to `custom` if given; say it and show it
    /// (View > Set Zoom Step).
    pub fn set_zoom(&mut self, level: usize, custom: Option<time::Step>) {
        self.zoom = level.min(ZOOM_LEVELS.len() - 1);
        self.custom_zoom = custom;
        let t = time::describe_step(self.zoom_step());
        self.say(&t);
        self.update_zoom_menu();
        self.update_status();
    }

    /// Check the current level in View > Set Zoom Step (none for a custom step).
    pub fn update_zoom_menu(&self) {
        let Some(bar) = self.frame.get_menu_bar() else { return };
        for i in 0..ZOOM_LEVELS.len() {
            let id = ids::ZOOM_SET_BASE + i as Id;
            if bar.find_item(id).is_some() {
                bar.check_item(id, self.custom_zoom.is_none() && i == self.zoom);
            }
        }
        if bar.find_item(ids::ZOOM_CUSTOM).is_some() {
            bar.check_item(ids::ZOOM_CUSTOM, self.custom_zoom.is_some());
        }
    }

    pub fn mark_start(&mut self) {
        if !self.need_doc() {
            return;
        }
        let h = self.here();
        let d = self.doc.as_mut().unwrap();
        let from = d.selection().start;
        d.set_start(h);
        let sel = d.selection();
        self.marker_preview(from, sel.start, false);
        let msg = format!("Start {}, selection {}", self.fmt(sel.start), self.fmt(sel.len()));
        self.say(&msg);
        self.update_status();
    }

    pub fn mark_end(&mut self) {
        if !self.need_doc() {
            return;
        }
        let h = self.here();
        let d = self.doc.as_mut().unwrap();
        let from = d.selection().end;
        d.set_end(h);
        let sel = d.selection();
        self.marker_preview(from, sel.end, true);
        let msg = format!("Finish {}, selection {}", self.fmt(sel.end), self.fmt(sel.len()));
        self.say(&msg);
        self.update_status();
    }

    /// Shift+Left/Right: move the start marker by the zoom step. It stops at
    /// the finish marker rather than pushing it.
    pub fn nudge_start(&mut self, steps: isize) {
        if !self.need_doc() {
            return;
        }
        let step = self.zoom_step().frames(self.rate()) as isize;
        let d = self.doc.as_mut().unwrap();
        let sel = d.selection();
        let f = (sel.start as isize + steps * step).clamp(0, sel.end as isize) as usize;
        d.set_selection(f, sel.end);
        self.marker_preview(sel.start, f, false);
        if self.settings.speak_marker_nudge {
            let msg = format!("Start {}", self.fmt(f));
            self.say(&msg);
        }
        self.update_status();
    }

    /// Ctrl+Shift+Left/Right: move the finish marker by the zoom step. It
    /// stops at the start marker and the end of the sound.
    pub fn nudge_end(&mut self, steps: isize) {
        if !self.need_doc() {
            return;
        }
        let step = self.zoom_step().frames(self.rate()) as isize;
        let d = self.doc.as_mut().unwrap();
        let sel = d.selection();
        let f = (sel.end as isize + steps * step).clamp(sel.start as isize, d.len() as isize) as usize;
        d.set_selection(sel.start, f);
        self.marker_preview(sel.end, f, true);
        if self.settings.speak_marker_nudge {
            let msg = format!("Finish {}", self.fmt(f));
            self.say(&msg);
        }
        self.update_status();
    }

    pub fn speak_info(&mut self, what: u8) {
        if !self.need_doc() {
            return;
        }
        let d = self.doc.as_ref().unwrap();
        let sel = d.selection();
        let msg = match what {
            1 => self.fmt(self.here()),
            2 => format!("Start {}", self.fmt(sel.start)),
            3 => format!("Finish {}", self.fmt(sel.end)),
            4 => {
                if sel.is_empty() {
                    "No selection".into()
                } else {
                    format!("Selection {}", self.fmt(sel.len()))
                }
            }
            5 => format!(
                "{}{}, {}, {} hertz, {}{}{}",
                self.current_name(),
                if d.modified { ", modified" } else { "" },
                self.fmt(d.len()),
                d.rate(),
                match d.channels() {
                    1 => "mono".to_string(),
                    2 => "stereo".to_string(),
                    n => format!("{n} channels"),
                },
                if d.all_channels() {
                    String::new()
                } else {
                    format!(", {} selected", d.channel_mask().describe(d.channels()))
                },
                match d.loop_points() {
                    Some(lp) => format!(", loop from {} to {}", self.fmt(lp.start as usize), self.fmt(lp.end as usize)),
                    None => String::new(),
                },
            ),
            _ => {
                let peaks = d.audio().peak(d.target_range());
                let names = ["left", "right"];
                if peaks.len() == 1 {
                    format!("Peak {}", time::db_text(peaks[0]))
                } else {
                    peaks
                        .iter()
                        .enumerate()
                        .map(|(i, p)| {
                            let n = names.get(i).map_or_else(|| format!("channel {}", i + 1), |s| s.to_string());
                            format!("{n} {}", time::db_text(*p))
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            }
        };
        self.say(&msg);
    }

    // ---- editing ----

    pub fn stop_for_edit(&mut self) {
        if let Some(en) = self.engine.as_mut() {
            en.stop();
        }
        self.scan = None;
    }

    pub fn undo(&mut self, redo: bool) {
        if !self.need_doc() {
            return;
        }
        self.stop_for_edit();
        let d = self.doc.as_mut().unwrap();
        let r = if redo { d.redo() } else { d.undo() };
        match r {
            Some(label) => self.edited(&format!("{} {label}", if redo { "Redo" } else { "Undo" })),
            None => self.say(if redo { "Nothing to redo" } else { "Nothing to undo" }),
        }
    }

    pub fn copy(&mut self, cut: bool) {
        if !self.need_doc() {
            return;
        }
        if cut {
            self.stop_for_edit();
        }
        let d = self.doc.as_mut().unwrap();
        let clip = if cut { d.cut() } else { d.copy() };
        match clip {
            Some(c) => {
                let len = self.fmt(c.len());
                self.clipboard = Some(c);
                self.edited(&format!("{} {len}", if cut { "Cut" } else { "Copied" }));
            }
            None => self.say("No selection"),
        }
    }

    pub fn paste(&mut self, mix: bool) {
        if !self.need_doc() {
            return;
        }
        let Some(clip) = self.clipboard.clone() else {
            self.say("Clipboard is empty");
            return;
        };
        self.stop_for_edit();
        let d = self.doc.as_mut().unwrap();
        if mix {
            d.mix_paste(&clip, 1.0);
        } else {
            d.paste(&clip);
        }
        let len = self.fmt(clip.len());
        self.edited(&format!("{} {len}", if mix { "Mixed" } else { "Pasted" }));
    }

    pub fn delete(&mut self) {
        if !self.need_doc() {
            return;
        }
        self.stop_for_edit();
        if self.doc.as_mut().unwrap().delete() {
            self.edited("Deleted");
        } else {
            self.say("No selection");
        }
    }

    pub fn trim(&mut self) {
        if !self.need_doc() {
            return;
        }
        self.stop_for_edit();
        if self.doc.as_mut().unwrap().trim() {
            let len = self.fmt(self.doc.as_ref().unwrap().len());
            self.edited(&format!("Trimmed to {len}"));
        } else {
            self.say("No selection");
        }
    }

    pub fn select(&mut self, all: bool) {
        if !self.need_doc() {
            return;
        }
        let d = self.doc.as_mut().unwrap();
        if all {
            d.select_all();
        } else {
            d.select_none();
        }
        let sel_len = d.selection().len();
        let len = self.fmt(sel_len);
        self.update_status();
        self.say(&if all { format!("Selected all, {len}") } else { "Selection cleared".into() });
    }
}

// ------------------------------------------------------------- file actions

/// Ask to save the current sound's unsaved changes. Returns false if the
/// user cancelled.
pub fn confirm_discard() -> bool {
    let Some((frame, modified, title)) =
        with(|s| (s.frame, s.doc.as_ref().is_some_and(|d| d.modified), s.current_name()))
    else {
        return true;
    };
    if !modified {
        return true;
    }
    let msg = format!("Save changes to {title}?");
    let r = MessageDialog::builder(&frame, &msg, "FastEdit")
        .with_style(MessageDialogStyle::YesNo | MessageDialogStyle::Cancel | MessageDialogStyle::IconQuestion)
        .build()
        .show_modal();
    if r == ID_YES {
        return save(false);
    }
    r == ID_NO
}

/// File > Close (Ctrl+F4): close the current sound, offering to save
/// changes. Its neighbour in the Window menu becomes current.
pub fn close_sound() {
    if with(|s| s.doc.is_none()) == Some(true) {
        with(|s| s.say("No sound open"));
        return;
    }
    if !confirm_discard() {
        return;
    }
    with(|s| {
        let name = s.close_current().unwrap_or_default();
        let msg = if s.doc.is_some() { format!("Closed {name}. {}", s.position_text()) } else { format!("Closed {name}") };
        s.say(&msg);
    });
}

/// File > Close All (Ctrl+Shift+F4): close every sound, asking about each
/// modified one in turn. Cancelling stops there; the sounds already
/// handled stay closed.
pub fn close_all() {
    let total = with(|s| s.sound_count()).unwrap_or(0);
    if total == 0 {
        with(|s| s.say("No sound open"));
        return;
    }
    let mut closed = 0;
    while with(|s| s.sound_count()).unwrap_or(0) > 0 {
        // Always the first: closing it makes the next one first.
        with(|s| s.switch_sound(0, false));
        if !confirm_discard() {
            with(|s| {
                let msg = format!("Closed {closed} of {total}. {}", s.position_text());
                s.say(&msg);
            });
            return;
        }
        with(|s| s.close_current());
        closed += 1;
    }
    with(|s| s.say(if total == 1 { "Closed the sound" } else { "Closed all sounds" }));
}

/// Before exiting: ask about each modified sound in turn (switching to it
/// so the question is about what's on screen). False if the user
/// cancelled; nothing is closed either way.
pub fn confirm_discard_all() -> bool {
    let total = with(|s| s.sound_count()).unwrap_or(0);
    for i in 0..total {
        if with(|s| s.is_modified(i)) != Some(true) {
            continue;
        }
        with(|s| s.switch_sound(i, false));
        if !confirm_discard() {
            return false;
        }
    }
    true
}

/// File > Open (Ctrl+O): pick one or more files; each opens as a new sound
/// alongside the open ones.
pub fn open_file() {
    let Some((frame, start)) = with(|s| {
        let st = &s.settings;
        (s.frame, crate::settings::start_dir(st.remember_dirs, st.last_open_dir.as_deref(), st.open_dir.as_deref()))
    }) else {
        return;
    };
    let dir = start.map(|d| d.display().to_string()).unwrap_or_default();
    let dlg = FileDialog::builder(&frame)
        .with_message("Open sound")
        .with_default_dir(&dir)
        .with_wildcard(io::OPEN_WILDCARD)
        .with_style(FileDialogStyle::Open | FileDialogStyle::FileMustExist | FileDialogStyle::Multiple)
        .build();
    if dlg.show_modal() != ID_OK {
        return;
    }
    let paths: Vec<PathBuf> = dlg.get_paths().into_iter().map(PathBuf::from).collect();
    if let Some(folder) = paths.first().and_then(|p| p.parent()) {
        let folder = folder.to_path_buf();
        with(|s| s.remember_folder(false, folder));
    }
    open_paths(paths);
}

/// Open `paths` one after another, each as a new sound (the last one
/// opened is current). A file that fails doesn't stop the others;
/// cancelling a load stops the rest.
pub fn open_paths(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    with(|s| {
        s.stop_for_edit();
        s.say("Loading");
    });
    let mut opened: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut cancelled = false;
    for path in paths {
        let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        let result = {
            let path = path.clone();
            crate::progress::run(&format!("Opening {name}"), move |p| io::load_with(&path, p))
        };
        match result {
            Ok(audio) => {
                let msg = with(|s| {
                    let lp = fastedit_core::loops::read(&path);
                    let doc = Document::new(audio, Some(path)).with_loop_points(lp);
                    let info = format!(
                        "{}, {} hertz, {}{}",
                        s.fmt_len(&doc),
                        doc.rate(),
                        if doc.channels() == 1 { "mono".into() } else { format!("{} channels", doc.channels()) },
                        if doc.loop_points().is_some() { ", has loop points" } else { "" }
                    );
                    s.add_doc(doc);
                    format!("{}, {info}", s.current_name())
                });
                opened.extend(msg);
            }
            Err(e) if e.is_cancelled() => {
                cancelled = true;
                break;
            }
            Err(e) => failed.push(format!("Could not open {}: {e}", path.display())),
        }
    }
    let count = opened.len();
    let mut parts: Vec<String> = Vec::new();
    match count {
        0 => {}
        // One file: its name and format, as before.
        1 => parts.append(&mut opened),
        n => parts.push(format!("Opened {n} sounds")),
    }
    if cancelled {
        parts.push("Opening cancelled".into());
    }
    parts.extend(failed);
    with(|s| {
        if count > 1 {
            parts.push(s.position_text());
        }
        s.say(&parts.join(". "));
    });
}

impl App {
    fn fmt_len(&self, d: &Document) -> String {
        time::format_frames(d.len(), d.rate(), self.time_format())
    }
}

fn extension(p: &std::path::Path) -> String {
    p.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase()
}

/// The format Save uses for an existing file: the last-used format if it's
/// the same kind as the file, otherwise a sensible one of that kind (an MP3
/// stays an MP3). `None` if FastEdit can't write that kind of file.
fn format_for_existing(p: &std::path::Path, preferred: SaveFormat) -> Option<SaveFormat> {
    let ext = extension(p);
    if preferred.same_family(&ext) {
        return Some(preferred);
    }
    // Prefer the dialog's "middle" choice of each kind: 24-bit, 192 kbps, quality 5.
    let fallback = [
        SaveFormat::Wav(io::WavFormat::Pcm24),
        SaveFormat::Flac { bits: 24 },
        SaveFormat::Mp3 { kbps: 192 },
        SaveFormat::Vorbis { quality: 5 },
        SaveFormat::Opus { kbps: 128 },
    ];
    fallback.into_iter().find(|f| f.same_family(&ext))
}

/// Save the document. `ask` forces a Save As dialog. Returns true on success.
pub fn save(ask: bool) -> bool {
    let Some((frame, path, fmt)) = with(|s| (s.frame, s.doc.as_ref().and_then(|d| d.path.clone()), s.save_format))
    else {
        return false;
    };
    if with(|s| s.need_doc()) != Some(true) {
        return false;
    }
    let target = match path.as_ref().and_then(|p| format_for_existing(p, fmt).map(|f| (p.clone(), f))) {
        Some(existing) if !ask => Some(existing),
        _ => ask_save_path(&frame, "Save sound as", fmt),
    };
    let Some((target, fmt)) = target else { return false };
    let (audio, lp) = with(|s| {
        let d = s.doc.as_ref().unwrap();
        (d.audio().clone(), d.loop_points())
    })
    .unwrap();
    let r = {
        let target = target.clone();
        crate::progress::run("Saving", move |p| io::save_with_loop(&target, &audio, fmt, lp, p))
    };
    with(|s| match r {
        Ok(()) => {
            s.save_format = fmt;
            let d = s.doc.as_mut().unwrap();
            d.path = Some(target.clone());
            d.modified = false;
            s.refresh();
            s.say("Saved");
            true
        }
        Err(e) if e.is_cancelled() => {
            s.say("Save cancelled; the file was not changed");
            false
        }
        Err(e) => {
            s.say(&format!("Save failed: {e}"));
            false
        }
    })
    .unwrap_or(false)
}

pub fn save_selection() {
    let Some((frame, fmt, clip, lp)) = with(|s| {
        let d = s.doc.as_ref();
        // A loop wholly inside the selection goes with it.
        let lp = d.and_then(|d| {
            let (sel, lp) = (d.selection(), d.loop_points()?);
            let (a, b) = (sel.start as u64, sel.end as u64);
            (lp.start >= a && lp.end <= b).then(|| fastedit_core::LoopPoints::new(lp.start - a, lp.end - a)).flatten()
        });
        (s.frame, s.save_format, d.and_then(Document::copy), lp)
    }) else {
        return;
    };
    let Some(clip) = clip else {
        with(|s| s.say("No selection"));
        return;
    };
    let Some((target, fmt)) = ask_save_path(&frame, "Save selection as", fmt) else { return };
    let r = {
        let target = target.clone();
        crate::progress::run("Saving selection", move |p| io::save_with_loop(&target, &clip, fmt, lp, p))
    };
    with(|s| match r {
        Ok(()) => s.say("Selection saved"),
        Err(e) if e.is_cancelled() => s.say("Save cancelled; the file was not changed"),
        Err(e) => s.say(&format!("Save failed: {e}")),
    });
}

/// Save As: the file type list holds every format choice (WAV, FLAC, MP3,
/// Ogg Vorbis at their quality settings); the file gets that type's extension.
fn ask_save_path(frame: &Frame, title: &str, fmt: SaveFormat) -> Option<(PathBuf, SaveFormat)> {
    let wildcard = SaveFormat::ALL
        .iter()
        .map(|f| format!("{} (*.{ext})|*.{ext}", f.label(), ext = f.extension()))
        .collect::<Vec<_>>()
        .join("|");
    // Start in the folder last saved to (if remembering), else the default
    // save folder, else the sound's own folder; suggest its name.
    let (start, current) = with(|s| {
        let st = &s.settings;
        let current = s.doc.as_ref().and_then(|d| d.path.clone());
        let start = crate::settings::start_dir(st.remember_dirs, st.last_save_dir.as_deref(), st.save_dir.as_deref())
            .or_else(|| current.as_ref().and_then(|p| p.parent()).map(std::path::Path::to_path_buf));
        (start, current)
    })
    .unwrap_or_default();
    let dir = start.map(|d| d.display().to_string()).unwrap_or_default();
    let name = current
        .as_ref()
        .and_then(|p| p.file_stem())
        .map(|n| format!("{}.{}", n.to_string_lossy(), fmt.extension()))
        .unwrap_or_default();
    let dlg = FileDialog::builder(frame)
        .with_message(title)
        .with_default_dir(&dir)
        .with_default_file(&name)
        .with_wildcard(&wildcard)
        .with_style(FileDialogStyle::Save | FileDialogStyle::OverwritePrompt)
        .build();
    dlg.set_filter_index(SaveFormat::ALL.iter().position(|f| *f == fmt).unwrap_or(1) as i32);
    if dlg.show_modal() != ID_OK {
        return None;
    }
    let mut p = PathBuf::from(dlg.get_path()?);
    if let Some(folder) = p.parent() {
        let folder = folder.to_path_buf();
        with(|s| s.remember_folder(true, folder));
    }
    let fmt = SaveFormat::ALL.get(dlg.get_filter_index().max(0) as usize).copied().unwrap_or(fmt);
    if !fmt.same_family(&extension(&p)) {
        p.set_extension(fmt.extension());
    }
    Some((p, fmt))
}
