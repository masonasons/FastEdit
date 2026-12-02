//! FastEdit — a fast, blind-first, single-track audio editor.
//!
//! The main window is one focusable editor surface plus native menus and a
//! status bar. Everything is driven from the keyboard and announced through
//! the user's screen reader (via Prism); dialogs are native controls with
//! labels, so they read correctly with NVDA, JAWS, Narrator, VoiceOver and
//! Orca.

// A windowed app in every build: no console window, even in debug builds.
#![windows_subsystem = "windows"]

mod dialogs;
mod docs;
mod effect_dialog;
mod effects_menu;
mod generate;
mod ids;
mod keymap;
mod keymap_dialog;
mod keys;
mod number;
mod presets;
mod progress;
mod settings;
mod state;
mod tts;
mod updates;

use wxdragon::prelude::*;

fn main() {
    let _ = wxdragon::main(|_app| {
        let frame = Frame::builder().with_title("FastEdit").with_size(Size::new(900, 500)).build();
        state::build_ui(frame);
        frame.show(true);
        frame.centre();
        updates::after_show(&frame);
        if let Some((true, channel)) = state::with(|s| (s.settings.check_updates, s.settings.update_channel)) {
            updates::check(channel, false);
        }
    });
}
