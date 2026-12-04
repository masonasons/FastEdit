//! Keyboard dispatch and menu commands.
//!
//! Every shortcut comes from the editable keymap (`keymap.rs`) and is handled
//! here from the main window's char hook. Menu items only show their keys;
//! they aren't accelerators, so remapping can't leave a stale binding.

use wxdragon::event::KeyboardEvent;

use crate::keymap::{Action, Combo, KeyAction};
use crate::settings::PlayMode;
use crate::state::{self, MarkerTarget, PasteWhere, with};
use crate::{dialogs, effect_dialog, ids};

/// Returns true if the key was handled.
pub fn key_down(k: &KeyboardEvent) -> bool {
    let Some(combo) = Combo::from_event(k) else { return false };
    let Some(Some((cmd, playing))) =
        with(|s| s.keymap.command_for(combo).map(|c| (c.to_string(), s.is_playing())))
    else {
        // Unbound: let it through (menu mnemonics, Alt+F4, dialogs...).
        return false;
    };
    // Stop when nothing is playing passes the key on, so Escape still does
    // its usual job.
    if cmd == "stop" && !playing && !crate::recording::is_recording() {
        return false;
    }
    let Some(c) = crate::keymap::commands().into_iter().find(|c| c.id == cmd) else { return false };
    match c.action {
        Action::Menu(id) => command(id),
        Action::Key(a) => run_key_action(a, combo.key),
    }
    true
}

fn run_key_action(a: KeyAction, code: i32) {
    with(|s| match a {
        KeyAction::PlaySel => s.play(PlayMode::Selection),
        KeyAction::PlayCursor => s.play(PlayMode::FromCursor),
        KeyAction::PlayAll => s.play(PlayMode::All),
        KeyAction::PlayLoop => s.play(PlayMode::LoopSelection),
        KeyAction::PlayPause => s.toggle_play(),
        KeyAction::PlayStop => s.play_stop(),
        // Hold to scan: the key-up of this same key ends it.
        KeyAction::ScanBack => s.scan_start(code, false),
        KeyAction::ScanForward => s.scan_start(code, true),
        KeyAction::NormalPlay => s.normal_play(),
        KeyAction::SeekBack => s.seek_steps(-1),
        KeyAction::SeekForward => s.seek_steps(1),
        KeyAction::CursorHome => s.move_to(0),
        KeyAction::CursorEnd => {
            let f = s.doc.as_ref().map_or(0, |d| d.len());
            s.move_to(f)
        }
        KeyAction::CursorSelStart => {
            let f = s.doc.as_ref().map_or(0, |d| d.selection().start);
            s.move_to(f)
        }
        KeyAction::CursorSelEnd => {
            let f = s.doc.as_ref().map_or(0, |d| d.selection().end);
            s.move_to(f)
        }
        KeyAction::NudgeStartBack => s.nudge_start(-1),
        KeyAction::NudgeStartForward => s.nudge_start(1),
        KeyAction::NudgeEndBack => s.nudge_end(-1),
        KeyAction::NudgeEndForward => s.nudge_end(1),
        KeyAction::Seek(amount) => s.seek_by(amount),
        KeyAction::Extend(amount) => s.extend_by(amount),
        KeyAction::SelectToStart => s.select_to(false),
        KeyAction::SelectToEnd => s.select_to(true),
        KeyAction::HalveSelection => s.scale_selection(false),
        KeyAction::DoubleSelection => s.scale_selection(true),
        KeyAction::ShiftSelectionBack => s.shift_selection(false),
        KeyAction::ShiftSelectionForward => s.shift_selection(true),
        KeyAction::ToggleSelection => s.toggle_selection(),
        KeyAction::CursorOtherEnd => s.cursor_other_end(),
        KeyAction::SpeedUp => s.change_speed(true),
        KeyAction::SpeedDown => s.change_speed(false),
        KeyAction::PlayPreroll => s.play(PlayMode::PrerollToCursor),
        KeyAction::PlayToggle(n) => {
            if s.is_playing() {
                s.stop()
            } else {
                s.play_key(n as usize)
            }
        }
        KeyAction::PlayUpToStart => s.play_up_to_marker(false),
        KeyAction::PlayUpToFinish => s.play_up_to_marker(true),
        KeyAction::PlayFromFinish => s.play(PlayMode::FromFinishMarker),
        KeyAction::NudgeStartBy(n) => s.nudge_start(n as isize),
        KeyAction::NudgeEndBy(n) => s.nudge_end(n as isize),
        KeyAction::StartToBeginning => s.marker_to(false, MarkerTarget::Beginning),
        KeyAction::StartToFinish => s.marker_to(false, MarkerTarget::OtherMarker),
        KeyAction::FinishToStart => s.marker_to(true, MarkerTarget::OtherMarker),
        KeyAction::FinishToEnd => s.marker_to(true, MarkerTarget::End),
        KeyAction::StoreSelection => s.store_selection(),
        KeyAction::RecallSelection => s.recall_selection(),
        KeyAction::PasteAtBeginning => s.paste_where(PasteWhere::Beginning),
        KeyAction::PasteAtEnd => s.paste_where(PasteWhere::End),
        KeyAction::PasteAtFinish => s.paste_where(PasteWhere::Finish),
        KeyAction::Overwrite => s.overwrite(),
        KeyAction::ReplaceSelection => s.replace_selection(),
    });
}

/// Ends a hold-to-scan started by this key, if any.
pub fn key_up(code: i32) {
    // Same normalisation as key-down, so a number-pad scan key releases.
    let code = crate::keymap::normalize_key(code);
    with(|s| s.scan_end(code));
}

pub fn command(id: i32) {
    match id {
        ids::NEW => dialogs::new_sound(),
        ids::OPEN => state::open_file(),
        ids::SAVE => {
            state::save(false);
        }
        ids::SAVE_AS => {
            state::save(true);
        }
        ids::SAVE_SELECTION_AS => state::save_selection(),
        ids::CLOSE => state::close_sound(),
        ids::CLOSE_ALL => state::close_all(),
        ids::NEXT_SOUND => {
            with(|s| s.step_sound(true));
        }
        ids::PREV_SOUND => {
            with(|s| s.step_sound(false));
        }
        ids::SOUND_BASE..=ids::SOUND_LAST => {
            with(|s| s.switch_to_number((id - ids::SOUND_BASE) as usize + 1));
        }
        ids::PASTE_NEW => {
            with(|s| s.paste_new());
        }
        ids::EXIT => {
            if let Some(f) = with(|s| s.frame) {
                f.close(false);
            }
        }
        ids::UNDO => {
            with(|s| s.undo(false));
        }
        ids::REDO => {
            with(|s| s.undo(true));
        }
        ids::CUT => {
            with(|s| s.copy(true));
        }
        ids::COPY => {
            with(|s| s.copy(false));
        }
        ids::PASTE => {
            with(|s| s.paste(false));
        }
        ids::MIX_PASTE => dialogs::mix(),
        ids::DELETE => {
            with(|s| s.delete());
        }
        ids::TRIM => {
            with(|s| s.trim());
        }
        ids::SELECT_ALL => {
            with(|s| s.select(true));
        }
        ids::SELECT_NONE => {
            with(|s| s.select(false));
        }
        ids::MARK_START => {
            with(|s| s.mark_start());
        }
        ids::MARK_END => {
            with(|s| s.mark_end());
        }
        ids::SET_MARKERS => dialogs::set_markers(),
        ids::INSERT_SILENCE => dialogs::insert_silence(),
        ids::GOTO => dialogs::go_to(),
        ids::PLAY1 => {
            with(|s| s.play_key(0));
        }
        ids::PLAY2 => {
            with(|s| s.play_key(1));
        }
        ids::PLAY3 => {
            with(|s| s.play_key(2));
        }
        ids::PAUSE => {
            with(|s| s.pause());
        }
        ids::STOP => {
            // Stop ends a recording first (Escape / F8 while recording).
            if crate::recording::is_recording() {
                crate::recording::stop();
            } else {
                with(|s| s.stop());
            }
        }
        ids::RECORD_NEW => crate::recording::toggle(false),
        ids::RECORD => crate::recording::toggle(true),
        ids::RECORD_STOP => crate::recording::stop_command(),
        ids::RECORD_PAUSE => crate::recording::toggle_pause(),
        ids::RECORD_TIME => crate::recording::speak_time(),
        ids::RECORD_SETUP => crate::recording::setup(),
        ids::ZOOM_IN => {
            with(|s| s.zoom(true));
        }
        ids::ZOOM_OUT => {
            with(|s| s.zoom(false));
        }
        ids::ZOOM_SET_BASE..=ids::ZOOM_SET_LAST => {
            let i = (id - ids::ZOOM_SET_BASE) as usize;
            if i < fastedit_core::time::ZOOM_LEVELS.len() {
                with(|s| s.set_zoom(i, None));
            }
        }
        ids::ZOOM_CUSTOM => dialogs::custom_zoom(),
        ids::KEY_CMD_BASE..=ids::KEY_CMD_LAST => {
            if let Some((_, a)) = crate::keymap::key_commands().get((id - ids::KEY_CMD_BASE) as usize) {
                run_key_action(*a, 0);
            }
        }
        ids::SPEAK_POSITION..=ids::SPEAK_PEAK => {
            with(|s| s.speak_info((id - ids::SPEAK_POSITION + 1) as u8));
        }
        ids::SETTINGS => crate::settings::show(),
        ids::KEYMAP => crate::keymap_dialog::show(),
        ids::REPEAT_EFFECT => effect_dialog::repeat_last(),
        ids::REOPEN_EFFECT => effect_dialog::reopen_last(),
        ids::TEXT_TO_SPEECH => crate::tts::run(),
        ids::DTMF => crate::dtmf::run(),
        ids::GENERATOR_BASE..=ids::GENERATOR_LAST => {
            if let Some(g) = fastedit_dsp::generators().get((id - ids::GENERATOR_BASE) as usize) {
                effect_dialog::run_generator(*g);
            }
        }
        ids::KEYS_HELP => dialogs::keys_help(),
        ids::ABOUT => dialogs::about(),
        ids::NEXT_CHANNEL => {
            with(|s| s.cycle_channels(true));
        }
        ids::PREV_CHANNEL => {
            with(|s| s.cycle_channels(false));
        }
        ids::ALL_CHANNELS => {
            with(|s| s.set_channel_mask(fastedit_core::ChannelMask::ALL));
        }
        ids::SELECT_CHANNELS => dialogs::select_channels(),
        ids::CROSSFADE => dialogs::crossfade(),
        ids::PLAYBACK_RATE => dialogs::playback_rate(),
        ids::RESAMPLE => dialogs::resample(),
        ids::LOOP_SET => {
            with(|s| s.loop_to_selection());
        }
        ids::LOOP_SELECT => {
            with(|s| s.select_loop());
        }
        ids::LOOP_REMOVE => {
            with(|s| s.remove_loop());
        }
        ids::SEEK_AUDIO => {
            with(|s| s.toggle_seek_audio());
        }
        ids::CHECK_UPDATES => {
            if let Some(channel) = with(|s| s.settings.update_channel) {
                with(|s| s.say("Checking for updates"));
                crate::updates::check(channel, true);
            }
        }
        ids::PLUGIN_SCAN => crate::plugins::scan_now(false),
        ids::PLUGIN_RESCAN => crate::plugins::scan_now(true),
        ids::PLUGIN_BASE..=ids::PLUGIN_LAST => {
            if let Some(desc) = crate::plugins::list().get((id - ids::PLUGIN_BASE) as usize) {
                crate::plugin_dialog::run(desc.clone());
            }
        }
        _ if id >= ids::EFFECT_BASE => {
            let i = (id - ids::EFFECT_BASE) as usize;
            if let Some(e) = fastedit_dsp::registry().get(i) {
                effect_dialog::run(*e);
            }
        }
        _ => {}
    }
}
