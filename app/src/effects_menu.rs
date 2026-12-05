//! The Effect menu, laid out like GoldWave's: effects in alphabetical order
//! at the top level, with Filter, Stereo, Time and Pitch, and Volume
//! submenus in their alphabetical places. Mnemonics follow GoldWave's where the effect exists
//! there, and are unique within each menu.

use wxdragon::prelude::*;

use crate::ids;

enum Entry {
    /// Effect id (see `fastedit_dsp::registry`) and menu label.
    Item(&'static str, &'static str),
    Sub(&'static str, &'static [(&'static str, &'static str)]),
}

use Entry::{Item, Sub};

const LAYOUT: &[Entry] = &[
    Item("chorus", "C&horus..."),
    Item("compressor", "&Compressor..."),
    Item("distortion", "Dist&ortion..."),
    Item("doppler", "&Doppler..."),
    Item("echo", "&Echo..."),
    Sub(
        "&Filter",
        &[
            ("dc_offset", "&Auto Offset Removal"),
            ("bandpass", "&Bandpass..."),
            ("notch", "Band&stop (Notch)..."),
            ("equalizer", "&Equalizer..."),
            ("highpass", "&Highpass..."),
            ("lowpass", "&Lowpass..."),
            ("noise_gate", "Noise &Gate..."),
        ],
    ),
    Item("flanger", "Flan&ger..."),
    Item("invert", "&Invert"),
    Item("limiter", "&Limiter..."),
    Item("phaser", "&Phaser..."),
    Item("reverb", "Re&verb..."),
    Item("reverse", "&Reverse"),
    Item("room_reverb", "Room Rever&b..."),
    Sub(
        "&Stereo",
        &[
            ("channel_mixer", "&Channel Mixer..."),
            ("mono", "Mix to &Mono"),
            ("pan", "&Pan..."),
            ("reduce_vocals", "&Reduce Vocals..."),
            ("width", "Stereo &Width..."),
            ("swap", "Swap &Left and Right"),
        ],
    ),
    // GoldWave's Pitch and Time, with Audacity's Sliding Stretch beside
    // them (no top-level letter was free for it).
    Sub(
        "&Time and Pitch",
        &[
            ("pitch", "&Pitch..."),
            ("cmd:playback_rate", "Playback &Rate..."),
            ("cmd:resample", "R&esample..."),
            ("sliding_stretch", "&Sliding Stretch..."),
            ("time", "&Time..."),
        ],
    ),
    Item("tremolo", "Tre&molo..."),
    Sub(
        "Vol&ume",
        &[
            ("auto_gain", "&Auto Gain..."),
            ("volume", "&Change Volume..."),
            ("fade_in", "Fade &In..."),
            ("fade_out", "Fade &Out..."),
            ("maximize", "&Maximize Volume..."),
            ("shape_volume", "S&hape Volume..."),
            ("silence", "&Silence"),
        ],
    ),
];

/// Effects that live in another menu, as in GoldWave (Trim Silence is in
/// the Edit menu). `state::build_menus` places them.
#[cfg_attr(not(test), allow(dead_code))] // checked by the tests below
pub const ELSEWHERE: &[&str] = &["trim_silence"];

/// Menu command id for the effect with this registry id.
/// Also commands that aren't effects but live among them, as in GoldWave
/// (`cmd:playback_rate`, `cmd:resample`).
pub fn command_id(effect: &str) -> Option<i32> {
    match effect {
        "cmd:playback_rate" => return Some(ids::PLAYBACK_RATE),
        "cmd:resample" => return Some(ids::RESAMPLE),
        _ => {}
    }
    fastedit_dsp::registry().iter().position(|e| e.id() == effect).map(|i| ids::EFFECT_BASE + i as i32)
}

pub fn build() -> Menu {
    let menu = Menu::builder().build();
    // Repeat / reopen the last effect, above the effects themselves. Their
    // mnemonics (a, n) aren't used by any effect below.
    let l = crate::state::menu_label;
    menu.append(
        ids::REPEAT_EFFECT,
        &l(ids::REPEAT_EFFECT, "Repe&at Last Effect"),
        "Apply the last effect again with the same settings",
        ItemKind::Normal,
    );
    menu.append(
        ids::REOPEN_EFFECT,
        &l(ids::REOPEN_EFFECT, "Reope&n Last Effect..."),
        "Open the last effect's settings again",
        ItemKind::Normal,
    );
    menu.append_separator();
    for entry in LAYOUT {
        match entry {
            Item(id, label) => {
                if let Some(cmd) = command_id(id) {
                    menu.append(cmd, &crate::state::menu_label(cmd, label), "", ItemKind::Normal);
                }
            }
            Sub(label, items) => {
                let sub = Menu::builder().build();
                for (id, item) in *items {
                    if let Some(cmd) = command_id(id) {
                        sub.append(cmd, &crate::state::menu_label(cmd, item), "", ItemKind::Normal);
                    }
                }
                menu.append_submenu(sub, label, "");
            }
        }
    }
    // VST3 and CLAP plugins found by a scan (filled in by `plugins`).
    let plugins = Menu::builder().build();
    plugins.append(
        ids::PLUGIN_SCAN,
        &l(ids::PLUGIN_SCAN, "&Scan for Plugins..."),
        "Look for new or updated VST3 and CLAP plugins",
        ItemKind::Normal,
    );
    plugins.append(
        ids::PLUGIN_RESCAN,
        &l(ids::PLUGIN_RESCAN, "&Rescan All Plugins..."),
        "Load every plugin again, including ones that failed before",
        ItemKind::Normal,
    );
    plugins.append_separator();
    crate::plugins::fill_menu(&plugins);
    menu.append_submenu(plugins, PLUGINS_LABEL, "VST3 and CLAP effects");
    menu
}

// P is the Phaser's, and no other letter of "Plugins" is free.
const PLUGINS_LABEL: &str = "E&xternal Plugins";

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn mnemonic(label: &str) -> Option<char> {
        label.find('&').and_then(|i| label[i + 1..].chars().next()).map(|c| c.to_ascii_lowercase())
    }

    fn check_unique(labels: &[&str]) {
        let mut seen = HashSet::new();
        for l in labels {
            let m = mnemonic(l).unwrap_or_else(|| panic!("{l} has no mnemonic"));
            assert!(seen.insert(m), "duplicate mnemonic '{m}' at {l}");
        }
    }

    #[test]
    fn every_effect_appears_exactly_once() {
        let mut listed = Vec::new();
        for e in LAYOUT {
            match e {
                Item(id, _) => listed.push(*id),
                Sub(_, items) => listed.extend(items.iter().map(|(id, _)| *id)),
            }
        }
        let unique: HashSet<_> = listed.iter().collect();
        assert_eq!(unique.len(), listed.len(), "an effect is listed twice");
        for e in fastedit_dsp::registry() {
            assert!(
                listed.contains(&e.id()) || ELSEWHERE.contains(&e.id()),
                "{} is missing from the Effect menu",
                e.id()
            );
        }
        for id in ELSEWHERE {
            assert!(!listed.contains(id), "{id} is in two menus");
            assert!(command_id(id).is_some(), "{id} is not a registered effect");
        }
        for id in &listed {
            assert!(command_id(id).is_some(), "{id} is not a registered effect");
        }
    }

    #[test]
    fn mnemonics_are_unique_per_menu() {
        let mut top: Vec<&str> = LAYOUT
            .iter()
            .map(|e| match e {
                Item(_, l) | Sub(l, _) => *l,
            })
            .collect();
        // The repeat/reopen items above the effects share the menu.
        top.extend(["Repe&at Last Effect", "Reope&n Last Effect...", PLUGINS_LABEL]);
        check_unique(&top);
        for e in LAYOUT {
            if let Sub(_, items) = e {
                check_unique(&items.iter().map(|(_, l)| *l).collect::<Vec<_>>());
            }
        }
    }
}
