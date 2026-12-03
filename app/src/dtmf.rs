//! Tools > DTMF Tones: telephone keypad tones for typed digits (as in
//! GoldWave and Sound Forge), placed like the other generators. F4 previews
//! the tones once, F8 stops. The synthesis is `fastedit_dsp::dtmf`.

use std::cell::RefCell;
use std::sync::Arc;

use fastedit_core::Audio;
use wxdragon::prelude::*;

use crate::dialogs::Form;
use crate::generate::{NEW_CHANNELS, NEW_RATE, Placement};
use crate::state::with;

/// Longest result allowed, in seconds.
const MAX_SECS: f64 = 600.0;

#[derive(Clone)]
struct Last {
    digits: String,
    tone_ms: f64,
    gap_ms: f64,
    volume_db: f64,
}

thread_local! {
    static LAST: RefCell<Last> =
        const { RefCell::new(Last { digits: String::new(), tone_ms: 100.0, gap_ms: 100.0, volume_db: -6.0 }) };
}

/// Render the dialog's settings, or say what's wrong with them.
fn render(s: &Last, rate: u32, channels: usize) -> Result<Audio, String> {
    let frames = fastedit_dsp::dtmf_frames(&s.digits, rate, s.tone_ms, s.gap_ms).map_err(|e| e.to_string())?;
    if frames as f64 > MAX_SECS * rate as f64 {
        return Err(format!("That would be over {} minutes long", MAX_SECS / 60.0));
    }
    let gain = fastedit_dsp::db_to_gain(s.volume_db as f32);
    fastedit_dsp::dtmf(&s.digits, rate, channels, s.tone_ms, s.gap_ms, gain).map_err(|e| e.to_string())
}

pub fn run() {
    let Some((frame, rate, channels, has_doc, has_sel)) = with(|s| {
        s.stop_for_edit();
        match s.doc.as_ref() {
            Some(d) => (s.frame, d.rate(), d.channels(), true, !d.selection().is_empty()),
            None => (s.frame, NEW_RATE, NEW_CHANNELS, false, false),
        }
    }) else {
        return;
    };
    let last = LAST.with(|l| l.borrow().clone());

    let form = Form::new(&frame, "DTMF Tones");
    let digits = form.text("Digits (0 to 9, star, hash, A to D; a comma pauses a second)", &last.digits);
    let tone = form.number_limited("Tone length (ms)", 20.0, 1000.0, (1.0, 60_000.0), last.tone_ms, 10.0, 0);
    let gap = form.number_limited("Gap between tones (ms)", 0.0, 1000.0, (0.0, 60_000.0), last.gap_ms, 10.0, 0);
    let volume = form.number_limited("Volume (dB)", -60.0, 0.0, (-120.0, 0.0), last.volume_db, 1.0, 1);
    let placement = has_doc.then(|| form.choice("Placement", &Placement::LABELS, Placement::default_for(has_sel)));
    let preview_btn = Button::builder(&form.dlg).with_label("&Preview (F4)").build();
    let stop_btn = Button::builder(&form.dlg).with_label("S&top (F8)").build();
    form.finish_layout(&[preview_btn, stop_btn]);

    let read = {
        let (tone, gap, volume) = (tone.clone(), gap.clone(), volume.clone());
        move || Last { digits: digits.get_value(), tone_ms: tone.value(), gap_ms: gap.value(), volume_db: volume.value() }
    };

    let preview = {
        let read = read.clone();
        move || match render(&read(), rate, channels) {
            Ok(a) => {
                with(|s| match s.engine.as_mut() {
                    Some(en) => {
                        let len = a.len();
                        en.stop();
                        en.set_processor(None);
                        en.set_source(Arc::new(a));
                        en.play(0, 0..len, false);
                    }
                    None => s.say("No audio output device"),
                });
            }
            Err(e) => {
                with(|s| s.say(&e));
            }
        }
    };
    let stop = || {
        with(|s| {
            if let Some(en) = s.engine.as_mut() {
                en.stop();
            }
        });
    };
    {
        let p = preview.clone();
        preview_btn.on_click(move |_| p());
    }
    stop_btn.on_click(move |_| stop());
    {
        let p = preview.clone();
        form.dlg.on_char_hook(move |e: WindowEventData| {
            let mut handled = false;
            if let WindowEventData::Keyboard(k) = &e
                && !k.control_down()
                && !k.alt_down()
            {
                match k.get_key_code().unwrap_or(0) {
                    WXK_F4 => {
                        p();
                        handled = true;
                    }
                    WXK_F8 => {
                        stop();
                        handled = true;
                    }
                    _ => {}
                }
            }
            e.skip(!handled);
        });
    }

    digits.set_focus();
    let result = loop {
        if !form.show() {
            break None;
        }
        match render(&read(), rate, channels) {
            Ok(a) => break Some(a),
            Err(e) => {
                with(|s| s.say(&e));
                digits.set_focus();
            }
        }
    };
    // The preview swapped the engine's source; give it the sound back.
    with(|s| {
        if let Some(en) = s.engine.as_mut() {
            en.stop();
        }
        s.sync_engine();
    });
    LAST.with(|l| *l.borrow_mut() = read());
    let Some(audio) = result else {
        with(|s| s.say("Cancelled"));
        return;
    };
    let placement = placement
        .and_then(|p| p.get_selection())
        .and_then(|i| Placement::ALL.get(i as usize).copied())
        .unwrap_or(Placement::Insert);
    crate::generate::place("DTMF tones", audio, placement);
}
