//! A tiny gain effect, exported as both a CLAP plugin (`clap_entry`) and a
//! VST3 plugin (`GetPluginFactory`) from one library, for fastedit-plugins'
//! tests. The tests copy the built library to `Gain.clap` and `Gain.vst3`.
//!
//! CLAP: "Test Gain" (gain 0–2, mode Normal/Invert/Mute, a hidden param,
//! state), "Test Delayed Gain" (the same, 64 frames late and saying so),
//! and "Test Synth" (an instrument, which scans must leave out).
//!
//! VST3: "Test Gain" (gain, normalised 0–1 = 0–2), with a separate
//! controller and component state.

#![allow(clippy::missing_safety_doc)]

mod clap_gain;
mod vst3_gain;

/// "-6.0 dB" for a linear gain.
pub(crate) fn db_text(g: f64) -> String {
    if g <= 0.0 { "-inf dB".to_string() } else { format!("{:.1} dB", 20.0 * g.log10()) }
}

/// The reverse of [`db_text`] (the " dB" optional).
pub(crate) fn parse_db(s: &str) -> Option<f64> {
    let s = s.trim();
    let s = s.strip_suffix("dB").unwrap_or(s).trim();
    if s == "-inf" {
        return Some(0.0);
    }
    let db: f64 = s.parse().ok()?;
    Some(10f64.powf(db / 20.0))
}
