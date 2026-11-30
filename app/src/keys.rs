//! Keyboard model and menu command dispatch.
//!
//! Transport keys F2–F4, F7, F8 and Ctrl shortcuts are menu accelerators
//! (so screen readers announce them in the menus). Keys that need
//! auto-repeat, key-up or must not be accelerators (arrows, brackets,
//! F5/F6 hold-to-scan, info digits) are handled here from the frame's
//! char hook.

use wxdragon::event::KeyboardEvent;
use wxdragon::prelude::*;

use crate::state::{self, with};
use crate::{dialogs, effect_dialog, ids};

// wx reports letter keys by their upper-case ASCII code.
const KEY_J: i32 = 'J' as i32;
const KEY_K: i32 = 'K' as i32;
const KEY_L: i32 = 'L' as i32;

/// Returns true if the key was handled.
pub fn key_down(k: &KeyboardEvent) -> bool {
    let code = k.get_key_code().unwrap_or(0);
    let uni = k.get_unicode_key().unwrap_or(0);
    let (ctrl, alt, shift) = (k.control_down(), k.alt_down(), k.shift_down());
    if alt {
        return false;
    }
    let ch = char::from_u32(uni as u32).unwrap_or('\0');
    // Ctrl+Comma: Settings. Handled here rather than as a menu accelerator
    // because punctuation accelerators are unreliable across keyboard layouts.
    if ctrl && !shift && (code == ',' as i32 || ch == ',') {
        crate::settings::show();
        return true;
    }
    let r = match (code, ctrl) {
        // Escape stops playback; when nothing is playing let it through.
        (WXK_ESCAPE, false) => {
            if with(|s| s.is_playing()) != Some(true) {
                return false;
            }
            with(|s| s.stop())
        }
        // Shift+arrows nudge the start marker, Ctrl+Shift+arrows the finish
        // marker, by the zoom step.
        (WXK_LEFT, false) if shift => with(|s| s.nudge_start(-1)),
        (WXK_RIGHT, false) if shift => with(|s| s.nudge_start(1)),
        (WXK_LEFT, true) if shift => with(|s| s.nudge_end(-1)),
        (WXK_RIGHT, true) if shift => with(|s| s.nudge_end(1)),
        (WXK_LEFT, false) => with(|s| s.seek_steps(-1)),
        (WXK_RIGHT, false) => with(|s| s.seek_steps(1)),
        (WXK_LEFT, true) => with(|s| {
            let f = s.doc.as_ref().map_or(0, |d| d.selection().start);
            s.move_to(f)
        }),
        (WXK_RIGHT, true) => with(|s| {
            let f = s.doc.as_ref().map_or(0, |d| d.selection().end);
            s.move_to(f)
        }),
        (WXK_UP, false) if !shift => with(|s| s.zoom(true)),
        (WXK_DOWN, false) if !shift => with(|s| s.zoom(false)),
        (WXK_HOME, false) => with(|s| s.move_to(0)),
        (WXK_END, false) => with(|s| {
            let f = s.doc.as_ref().map_or(0, |d| d.len());
            s.move_to(f)
        }),
        (WXK_SPACE, false) => with(|s| s.toggle_play()),
        (WXK_F5, false) => with(|s| s.scan_start(WXK_F5, false)),
        (WXK_F6, false) => with(|s| s.scan_start(WXK_F6, true)),
        // J / K / L: hold to rewind, normal play, hold to fast forward.
        (KEY_J, false) if !shift => with(|s| s.scan_start(KEY_J, false)),
        (KEY_K, false) if !shift => with(|s| s.normal_play()),
        (KEY_L, false) if !shift => with(|s| s.scan_start(KEY_L, true)),
        _ if !ctrl && (ch == '[' || ch == '{') => with(|s| s.mark_start()),
        _ if !ctrl && (ch == ']' || ch == '}') => with(|s| s.mark_end()),
        _ if !ctrl && ('1'..='6').contains(&ch) => with(|s| s.speak_info(ch as u8 - b'0')),
        _ => return false,
    };
    let _ = r;
    true
}

pub fn key_up(code: i32) {
    if matches!(code, WXK_F5 | WXK_F6 | KEY_J | KEY_L) {
        with(|s| s.scan_end(code));
    }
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
        ids::MIX_PASTE => {
            with(|s| s.paste(true));
        }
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
            with(|s| s.stop());
        }
        ids::ZOOM_IN => {
            with(|s| s.zoom(true));
        }
        ids::ZOOM_OUT => {
            with(|s| s.zoom(false));
        }
        ids::SPEAK_POSITION..=ids::SPEAK_PEAK => {
            with(|s| s.speak_info((id - ids::SPEAK_POSITION + 1) as u8));
        }
        ids::SETTINGS => crate::settings::show(),
        ids::KEYS_HELP => dialogs::keys_help(),
        ids::ABOUT => dialogs::about(),
        _ if id >= ids::EFFECT_BASE => {
            let i = (id - ids::EFFECT_BASE) as usize;
            if let Some(e) = fastedit_dsp::registry().get(i) {
                effect_dialog::run(*e);
            }
        }
        _ => {}
    }
}
