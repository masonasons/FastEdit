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
mod dtmf;
mod effect_dialog;
mod effects_menu;
mod generate;
mod ids;
mod keymap;
mod keymap_dialog;
mod keys;
mod number;
mod plugin_dialog;
mod plugins;
mod presets;
mod recording;
mod progress;
mod settings;
mod state;
mod tts;
mod updates;

use wxdragon::prelude::*;

fn main() {
    // `fastedit --scan-plugin <module>`: the plugin scanner's child process
    // (see `plugins.rs`). It loads one module, prints what's in it and
    // exits, before any window or audio is set up.
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if args.len() == 3 && args[1] == fastedit_plugins::SCAN_ARG {
        std::process::exit(fastedit_plugins::scan_child_main(std::path::Path::new(&args[2])));
    }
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
