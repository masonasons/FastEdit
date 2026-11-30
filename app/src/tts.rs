//! Tools > Text to Speech: render typed text to audio with a system voice
//! (through Prism's speech-to-memory: OneCore, SAPI, AVSpeech, ...) and put
//! it into the sound. F4 previews, F8 stops.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use fastedit_core::Audio;
use wxdragon::prelude::*;

use crate::dialogs::Form;
use crate::generate::Placement;
use crate::state::with;

/// Prism's placeholder backend; it renders silence.
const NO_SPEECH: &str = "No Speech";

#[derive(Clone, Default)]
struct Last {
    text: String,
    backend: Option<String>,
    voice: Option<String>,
    rate: Option<f64>,
    pitch: Option<f64>,
}

thread_local! {
    static LAST: RefCell<Last> = RefCell::new(Last::default());
}

struct Choices {
    text: String,
    backend: String,
    voice: Option<usize>,
    rate: f32,
    pitch: f32,
}

/// Render with the app's Prism context. Blocks while the voice speaks to memory.
fn render(c: &Choices) -> Result<Audio, String> {
    with(|s| s.speech.synthesize(&c.backend, c.voice, Some(c.rate), Some(c.pitch), &c.text))
        .ok_or("Busy")?
        .map(|(chans, rate)| Audio::from_planar(rate, chans))
}

pub fn run() {
    let Some((frame, has_doc, has_sel, backends)) = with(|s| {
        s.stop_for_edit();
        let backends: Vec<String> = s.speech.synth_backends().into_iter().filter(|b| b != NO_SPEECH).collect();
        (s.frame, s.doc.is_some(), s.doc.as_ref().is_some_and(|d| !d.selection().is_empty()), backends)
    }) else {
        return;
    };
    if backends.is_empty() {
        with(|s| s.say("No voice on this system can render speech to audio"));
        return;
    }
    let last = LAST.with(|l| l.borrow().clone());

    let form = Form::new(&frame, "Text to Speech");
    let text = form.multiline("Text to speak", &last.text);
    let backend_names: Vec<&str> = backends.iter().map(String::as_str).collect();
    let backend_sel = last.backend.as_ref().and_then(|b| backends.iter().position(|x| x == b)).unwrap_or(0);
    let backend = form.choice("Speech engine", &backend_names, backend_sel);
    let voice = form.choice("Voice", &[], 0);
    let rate = form.number("Rate (%)", 0.0, 100.0, last.rate.unwrap_or(50.0), 5.0, 0);
    let pitch = form.number("Pitch (%)", 0.0, 100.0, last.pitch.unwrap_or(50.0), 5.0, 0);
    let placement = has_doc.then(|| form.choice("Placement", &Placement::LABELS, Placement::default_for(has_sel)));

    // Voice ids of the engine currently shown, parallel to the Voice list.
    let voice_ids: Rc<RefCell<Vec<usize>>> = Rc::new(RefCell::new(Vec::new()));
    let fill_voices = {
        let (backends, voice_ids) = (backends.clone(), voice_ids.clone());
        move |want: Option<&str>| {
            let Some(name) = backend.get_selection().and_then(|i| backends.get(i as usize)) else { return };
            let info = with(|s| s.speech.synth_info(name)).and_then(Result::ok).unwrap_or_default();
            voice.clear();
            let mut ids = voice_ids.borrow_mut();
            ids.clear();
            if info.voices.is_empty() {
                voice.append("Default voice");
            }
            for v in &info.voices {
                let label = match &v.language {
                    Some(l) if !l.is_empty() => format!("{} ({l})", v.name),
                    _ => v.name.clone(),
                };
                voice.append(&label);
                ids.push(v.id);
            }
            let pick = want.and_then(|w| info.voices.iter().position(|v| v.name == w)).unwrap_or(0);
            voice.set_selection(pick as u32);
        }
    };
    fill_voices(last.voice.as_deref());
    {
        let fill = fill_voices.clone();
        backend.on_selection_changed(move |_| fill(None));
    }

    let read = {
        let (backends, voice_ids, text, rate, pitch) =
            (backends.clone(), voice_ids.clone(), text, rate.clone(), pitch.clone());
        move || -> Option<Choices> {
            let t = text.get_value();
            if t.trim().is_empty() {
                return None;
            }
            let b = backend.get_selection().and_then(|i| backends.get(i as usize).cloned())?;
            let v = voice.get_selection().and_then(|i| voice_ids.borrow().get(i as usize).copied());
            Some(Choices {
                text: t,
                backend: b,
                voice: v,
                rate: (rate.value() / 100.0) as f32,
                pitch: (pitch.value() / 100.0) as f32,
            })
        }
    };

    let preview_btn = Button::builder(&form.dlg).with_label("&Preview (F4)").build();
    let stop_btn = Button::builder(&form.dlg).with_label("S&top (F8)").build();
    form.finish_layout(&[preview_btn, stop_btn]);

    let preview = {
        let read = read.clone();
        move || {
            let Some(c) = read() else {
                with(|s| s.say("Type some text first"));
                return;
            };
            let result = {
                let _busy = BusyCursor::new(None);
                render(&c)
            };
            match result {
                Ok(a) => {
                    with(|s| {
                        if let Some(en) = s.engine.as_mut() {
                            let len = a.len();
                            en.stop();
                            en.set_processor(None);
                            en.set_source(Arc::new(a));
                            en.play(0, 0..len, false);
                        } else {
                            s.say("No audio output device");
                        }
                    });
                }
                Err(e) => {
                    with(|s| s.say(&e));
                }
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
            if let WindowEventData::Keyboard(k) = &e {
                if !k.control_down() && !k.alt_down() {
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
            }
            e.skip(!handled);
        });
    }

    text.set_focus();
    let ok = form.show();
    // The preview swapped the engine's source; give it the sound back.
    with(|s| {
        if let Some(en) = s.engine.as_mut() {
            en.stop();
        }
        s.sync_engine();
    });
    let choices = read();
    LAST.with(|l| {
        let mut l = l.borrow_mut();
        l.text = text.get_value();
        l.backend = backend.get_selection().and_then(|i| backends.get(i as usize).cloned());
        l.voice = voice.get_string_selection();
        if let Some(v) = &l.voice {
            // Store the bare name (without the language suffix) for matching.
            if let Some(i) = v.rfind(" (") {
                l.voice = Some(v[..i].to_string());
            }
        }
        l.rate = Some(rate.value());
        l.pitch = Some(pitch.value());
    });
    if !ok {
        with(|s| s.say("Cancelled"));
        return;
    }
    let Some(c) = choices else {
        with(|s| s.say("Nothing to speak"));
        return;
    };
    let placement = placement
        .and_then(|p| p.get_selection())
        .and_then(|i| Placement::ALL.get(i as usize).copied())
        .unwrap_or(Placement::Insert);
    let result = {
        let _busy = BusyCursor::new(None);
        render(&c)
    };
    match result {
        Ok(a) => crate::generate::place("Text to speech", a, placement),
        Err(e) => {
            with(|s| s.say(&e));
        }
    }
}
