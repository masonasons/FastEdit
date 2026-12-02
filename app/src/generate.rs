//! Putting generated audio (Tools menu: tone, FM, text to speech) into the
//! sound: insert at the cursor, replace the selection or mix in. With no
//! sound open, the result becomes a new sound.

use fastedit_core::{Audio, Document};

use crate::state::with;

/// Rate and channels for generated audio when no sound is open.
pub const NEW_RATE: u32 = 44100;
pub const NEW_CHANNELS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Insert,
    Replace,
    Mix,
}

impl Placement {
    pub const ALL: [Placement; 3] = [Placement::Insert, Placement::Replace, Placement::Mix];
    pub const LABELS: [&'static str; 3] = ["Insert at the cursor", "Replace the selection", "Mix in at the cursor"];

    /// Default: replace a selection if there is one, otherwise insert.
    pub fn default_for(has_selection: bool) -> usize {
        if has_selection { 1 } else { 0 }
    }
}

/// Place `audio` (named `name` for undo and speech) into the open sound, or
/// open it as a new sound if there isn't one.
pub fn place(name: &str, audio: Audio, placement: Placement) {
    with(|s| {
        if audio.is_empty() {
            s.say("Nothing was generated");
            return;
        }
        let Some(d) = s.doc.as_mut() else {
            let secs = audio.len() as f64 / audio.rate() as f64;
            s.add_doc(Document::new(audio, None));
            s.say(&format!("{name}: new sound, {secs:.1} seconds"));
            return;
        };
        let clip = d.conform(&audio);
        let cursor = d.cursor();
        let sel = d.selection();
        let verb = match placement {
            Placement::Insert => {
                d.replace_range(name, cursor..cursor, &clip);
                "inserted"
            }
            Placement::Replace if !sel.is_empty() => {
                d.replace_range(name, sel.range(), &clip);
                "replaced the selection"
            }
            Placement::Replace => {
                d.replace_range(name, cursor..cursor, &clip);
                "inserted"
            }
            Placement::Mix => {
                d.mix_paste(&clip, 1.0);
                "mixed in"
            }
        };
        s.edited(&format!("{name} {verb}"));
    });
}
