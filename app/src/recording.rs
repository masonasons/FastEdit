//! Recording (F9 to start and stop, Shift+F9 for Recording Setup): any mix
//! of input devices, system audio and applications (`fastedit_record`).
//!
//! The recording goes into the current sound at the cursor (in its rate
//! and channels, into the selected channels, as one undoable edit that
//! leaves the recording selected), or becomes a new sound when none is
//! open. While it runs, the 40 ms UI tick moves the mixed audio into an
//! `AudioBuilder` (so a long recording goes to the disk cache when that's
//! on, not into RAM all at once).

use std::cell::RefCell;

use fastedit_core::audio::AudioBuilder;
use fastedit_core::{Document, time};
use fastedit_record::{Recorder, SourceId, SourceInfo, SourceKind};
use wxdragon::prelude::*;

use crate::dialogs::Form;
use crate::state::with;

/// A recording in progress.
struct Active {
    rec: Recorder,
    out: AudioBuilder,
    /// Frames recorded so far.
    frames: usize,
    /// Scratch for each read (one Vec per channel), reused.
    chans: Vec<Vec<f32>>,
    /// It goes into the sound that was current at the start (if any).
    into_sound: bool,
}

thread_local! {
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
}

pub fn is_recording() -> bool {
    ACTIVE.with(|a| a.borrow().is_some())
}

/// Start recording, or stop (either key stops) and keep what was recorded.
/// `into_current` (GoldWave's Ctrl+F9): into the current sound at the
/// cursor; otherwise (F9) into a new sound. With no sound open it's always
/// a new one.
pub fn toggle(into_current: bool) {
    if is_recording() {
        stop();
    } else {
        start(into_current);
    }
}

/// Ctrl+F8: stop recording.
pub fn stop_command() {
    if is_recording() {
        stop();
    } else {
        with(|s| s.say("Not recording"));
    }
}

fn start(into_current: bool) {
    let Some((sources, rate, channels, into_sound)) = with(|s| {
        let ids: Vec<SourceId> = s.settings.record_sources.iter().map(|i| SourceId(i.clone())).collect();
        match &s.doc {
            Some(d) if into_current => (ids, d.rate(), d.channels().clamp(1, 2), true),
            _ => (ids, s.settings.record_rate, s.settings.record_channels.clamp(1, 2), false),
        }
    }) else {
        return;
    };
    if sources.is_empty() {
        with(|s| s.say("Choose what to record from first"));
        setup();
        return;
    }
    let started = {
        let _busy = BusyCursor::new(None);
        Recorder::start(&sources, rate, channels)
    };
    match started {
        Ok((rec, problems)) => {
            let mut msg = "Recording".to_string();
            for p in problems {
                msg.push_str(&format!(". {p}"));
            }
            ACTIVE.with(|a| {
                *a.borrow_mut() = Some(Active {
                    out: AudioBuilder::new(rec.rate(), rec.channels()),
                    chans: vec![Vec::new(); rec.channels()],
                    rec,
                    frames: 0,
                    into_sound,
                })
            });
            with(|s| s.say(&msg));
        }
        Err(e) => {
            with(|s| s.say(&format!("Recording could not start. {e}")));
        }
    }
}

/// Move what has been recorded into the builder. Returns problems to tell.
fn drain(a: &mut Active) -> Vec<String> {
    for c in a.chans.iter_mut() {
        c.clear();
    }
    let n = a.rec.read(&mut a.chans);
    if n > 0 {
        let refs: Vec<&[f32]> = a.chans.iter().map(Vec::as_slice).collect();
        a.out.push(&refs);
        a.frames += n;
    }
    a.rec.problems()
}

/// The 40 ms UI tick: take the recorded audio, tell about sources that
/// stopped, keep the status bar current.
pub fn tick() {
    let Some((problems, frames, rate, paused)) = ACTIVE.with(|a| {
        let mut a = a.borrow_mut();
        let a = a.as_mut()?;
        let p = drain(a);
        Some((p, a.frames, a.rec.rate(), a.rec.is_paused()))
    }) else {
        return;
    };
    with(|s| {
        for p in problems {
            s.say(&p);
        }
        let what = if paused { "Recording paused" } else { "Recording" };
        s.frame.set_status_text(&format!("{what} {}", time::format_clock(frames as f64 / rate as f64)), 2);
    });
}

/// Stop and put the recording in place.
pub fn stop() {
    let Some(mut a) = ACTIVE.with(|a| a.borrow_mut().take()) else { return };
    a.rec.stop();
    let problems = drain(&mut a);
    let audio = a.out.finish();
    let secs = audio.len() as f64 / audio.rate() as f64;
    with(|s| {
        for p in problems {
            s.say(&p);
        }
        if audio.is_empty() {
            s.say("Nothing was recorded");
            s.update_status();
            return;
        }
        let len = time::describe_step(time::Step::Millis(((secs * 1000.0).round() as u32).max(1)));
        // Into the current sound when it was the one recording started in
        // (same rate); otherwise, or with none open, a new sound.
        let fits = a.into_sound && s.doc.as_ref().is_some_and(|d| d.rate() == audio.rate());
        if fits {
            s.stop_for_edit();
            let d = s.doc.as_mut().unwrap();
            let at = d.cursor();
            d.paste_at("Record", at, &audio);
            s.edited(&format!("Recorded {len}"));
        } else {
            s.add_doc(Document::new(audio, None));
            s.say(&format!("Recorded {len} as a new sound"));
        }
    });
}

/// Pause or resume the recording (nothing is kept while paused).
pub fn toggle_pause() {
    let Some(paused) = ACTIVE.with(|a| {
        let a = a.borrow();
        let a = a.as_ref()?;
        let p = !a.rec.is_paused();
        a.rec.set_paused(p);
        Some(p)
    }) else {
        with(|s| s.say("Not recording"));
        return;
    };
    with(|s| s.say(if paused { "Recording paused" } else { "Recording resumed" }));
}

/// Say how long the recording is so far.
pub fn speak_time() {
    let Some((frames, rate)) = ACTIVE.with(|a| {
        let a = a.borrow();
        let a = a.as_ref()?;
        Some((a.frames, a.rec.rate()))
    }) else {
        with(|s| s.say("Not recording"));
        return;
    };
    with(|s| s.say(&format!("Recorded {}", time::format_clock(frames as f64 / rate as f64))));
}

/// Closing FastEdit while recording: keep what was recorded (it then
/// counts as an unsaved change, so it's asked about like any other).
pub fn finish_for_exit() {
    if is_recording() {
        stop();
    }
}

// --------------------------------------------------------------- setup dialog

/// One line of the source list.
#[derive(Clone)]
struct Entry {
    id: SourceId,
    name: String,
    kind: SourceKind,
    default: bool,
    /// Listed by the system right now (a saved app that isn't running, or
    /// an unplugged device, isn't).
    present: bool,
}

/// "Microphone (USB), default input device: recording".
fn entry_text(e: &Entry, on: bool) -> String {
    let kind = match e.kind {
        SourceKind::Device if e.default => "default input device",
        SourceKind::Device => "input device",
        SourceKind::System => "everything playing",
        SourceKind::App => "application",
    };
    let absent = match (e.present, e.kind) {
        (true, _) => "",
        (false, SourceKind::App) => ", not playing now",
        (false, _) => ", not connected",
    };
    format!("{}, {kind}{absent}: {}", e.name, if on { "recording" } else { "off" })
}

/// The list: what the system offers now, then saved sources it doesn't
/// (so they can be seen and turned off).
fn entries(found: &[SourceInfo], chosen: &[SourceId]) -> Vec<Entry> {
    let mut v: Vec<Entry> = found
        .iter()
        .map(|s| Entry { id: s.id.clone(), name: s.name.clone(), kind: s.kind, default: s.default, present: true })
        .collect();
    for id in chosen {
        if !v.iter().any(|e| &e.id == id)
            && let Some(kind) = id.kind()
        {
            v.push(Entry { id: id.clone(), name: fastedit_record::fallback_name(id), kind, default: false, present: false });
        }
    }
    // What's being recorded from comes first (a stable sort: each group
    // keeps devices, system audio, then apps, by name). Done when the
    // list is filled, not on every toggle, so a source doesn't jump away
    // from under you.
    v.sort_by_key(|e| !chosen.contains(&e.id));
    v
}

const RATES: [u32; 7] = [8000, 22050, 32000, 44100, 48000, 88200, 96000];

/// Shift+F9 / Options > Recording Setup: what to record from (any mix),
/// and the format for recordings that start a new sound.
pub fn setup() {
    let Some((frame, chosen, rate, channels)) = with(|s| {
        let chosen: Vec<SourceId> = s.settings.record_sources.iter().map(|i| SourceId(i.clone())).collect();
        (s.frame, chosen, s.settings.record_rate, s.settings.record_channels)
    }) else {
        return;
    };
    let list_sources = || {
        let _busy = BusyCursor::new(None);
        fastedit_record::sources()
    };
    let found = match list_sources() {
        Ok(v) => v,
        Err(e) => {
            with(|s| s.say(&e.to_string()));
            Vec::new()
        }
    };
    let support = fastedit_record::support();
    let state: std::rc::Rc<RefCell<(Vec<Entry>, Vec<SourceId>)>> =
        std::rc::Rc::new(RefCell::new((entries(&found, &chosen), chosen)));

    let form = Form::new(&frame, "Recording Setup");
    let texts = |st: &(Vec<Entry>, Vec<SourceId>)| -> Vec<String> {
        st.0.iter().map(|e| entry_text(e, st.1.contains(&e.id))).collect()
    };
    let list = {
        let t = texts(&state.borrow());
        let refs: Vec<&str> = t.iter().map(String::as_str).collect();
        form.list("Record from (Space turns a source on or off; any mix is recorded together)", &refs)
    };
    let on = form.checkbox("Record from this source", false);
    let refresh = Button::builder(&form.dlg).with_label("&Refresh List").build();
    form.button_row(&[refresh]);
    // What this system can't do, said plainly (and focusable, so it's read).
    let notes: Vec<String> = [&support.devices, &support.system, &support.apps]
        .iter()
        .filter_map(|r| r.as_ref().err().cloned())
        .collect();
    if !notes.is_empty() {
        let _ = form.multiline("Notes", &notes.join("\n"));
    }
    let rate_labels: Vec<String> = RATES.iter().map(|r| format!("{r} Hz")).collect();
    let rate_refs: Vec<&str> = rate_labels.iter().map(String::as_str).collect();
    let rate_choice =
        form.choice("Sample rate when recording a new sound", &rate_refs, RATES.iter().position(|r| *r == rate).unwrap_or(3));
    let chan_choice = form.choice("Channels when recording a new sound", &["Mono", "Stereo"], channels.clamp(1, 2) - 1);
    form.finish_layout(&[]);

    // Refill the texts (keeping the place) after a change.
    let redraw = {
        let state = state.clone();
        move || {
            let st = state.borrow();
            let t = texts(&st);
            for (i, s) in t.iter().enumerate() {
                if list.get_string(i as u32).as_deref() != Some(s.as_str()) {
                    list.set_string(i as u32, s);
                }
            }
            if let Some(i) = list.get_selection()
                && let Some(e) = st.0.get(i as usize)
            {
                on.set_value(st.1.contains(&e.id));
            }
        }
    };
    // Turn the selected source on or off; returns the new state.
    let toggle_selected = {
        let (state, redraw) = (state.clone(), redraw.clone());
        move || -> Option<bool> {
            let i = list.get_selection()? as usize;
            let now_on = {
                let mut st = state.borrow_mut();
                let id = st.0.get(i)?.id.clone();
                if let Some(p) = st.1.iter().position(|x| *x == id) {
                    st.1.remove(p);
                    false
                } else {
                    st.1.push(id);
                    true
                }
            };
            redraw();
            Some(now_on)
        }
    };
    {
        let redraw = redraw.clone();
        list.on_selection_changed(move |_| redraw());
    }
    {
        let toggle = toggle_selected.clone();
        list.on_key_down(move |e: WindowEventData| {
            if let WindowEventData::Keyboard(k) = &e
                && k.get_key_code() == Some(WXK_SPACE)
                && !k.control_down()
                && !k.alt_down()
            {
                if let Some(now) = toggle() {
                    with(|s| s.say(if now { "Recording" } else { "Off" }));
                }
                e.skip(false);
                return;
            }
            e.skip(true);
        });
    }
    {
        let (state, toggle) = (state.clone(), toggle_selected.clone());
        on.on_toggled(move |_| {
            // The box follows the selected source; a click flips it.
            let want = on.is_checked();
            let is = list
                .get_selection()
                .and_then(|i| state.borrow().0.get(i as usize).map(|e| state.borrow().1.contains(&e.id)));
            if is.is_some_and(|is| is != want) {
                toggle();
            }
        });
    }
    {
        let state = state.clone();
        refresh.on_click(move |_| {
            let found = list_sources().unwrap_or_default();
            let mut st = state.borrow_mut();
            let chosen = st.1.clone();
            st.0 = entries(&found, &chosen);
            let t = texts(&st);
            let refs: Vec<&str> = t.iter().map(String::as_str).collect();
            list.set_items(&refs);
            if !t.is_empty() {
                list.set_selection(0, true);
            }
            drop(st);
            with(|s| s.say(&format!("{} sources", t.len())));
            list.set_focus();
        });
    }
    if list.get_count() > 0 {
        list.set_selection(0, true);
        redraw();
    }
    list.set_focus();
    if !form.show() {
        return;
    }
    let chosen: Vec<String> = state.borrow().1.iter().map(|i| i.0.clone()).collect();
    let rate = RATES[rate_choice.get_selection().unwrap_or(3) as usize];
    let channels = chan_choice.get_selection().unwrap_or(1) as usize + 1;
    with(|s| {
        s.settings.record_sources = chosen;
        s.settings.record_rate = rate;
        s.settings.record_channels = channels;
        let n = s.settings.record_sources.len();
        let msg = match s.settings.save() {
            Err(e) => format!("Recording setup could not be saved: {e}"),
            Ok(()) if n == 0 => "Nothing chosen to record from".to_string(),
            Ok(()) if n == 1 => "Recording from 1 source".to_string(),
            Ok(()) => format!("Recording from {n} sources, mixed together"),
        };
        s.say(&msg);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_lines_read_well() {
        let e = |id: SourceId, name: &str, kind, default, present| Entry { id, name: name.into(), kind, default, present };
        assert_eq!(
            entry_text(&e(SourceId::device("x"), "Microphone (USB)", SourceKind::Device, true, true), true),
            "Microphone (USB), default input device: recording"
        );
        assert_eq!(entry_text(&e(SourceId::system(), "System audio", SourceKind::System, false, true), false), "System audio, everything playing: off");
        assert_eq!(
            entry_text(&e(SourceId::app("firefox.exe"), "Firefox", SourceKind::App, false, false), true),
            "Firefox, application, not playing now: recording"
        );
    }

    #[test]
    fn saved_sources_that_arent_there_are_still_listed() {
        let found = vec![SourceInfo { id: SourceId::system(), name: "System audio".into(), kind: SourceKind::System, default: false }];
        let chosen = vec![SourceId::app("discord.exe"), SourceId::system(), SourceId("junk".into())];
        let v = entries(&found, &chosen);
        assert_eq!(v.len(), 2, "system once, Discord added, junk ignored");
        assert_eq!(v[1].name, "Discord");
        assert!(!v[1].present);
    }

    #[test]
    fn chosen_sources_come_first_in_their_usual_order() {
        let info = |id: SourceId, name: &str, kind| SourceInfo { id, name: name.into(), kind, default: false };
        let found = vec![
            info(SourceId::device("a"), "Mic A", SourceKind::Device),
            info(SourceId::device("b"), "Mic B", SourceKind::Device),
            info(SourceId::system(), "System audio", SourceKind::System),
            info(SourceId::app("discord.exe"), "Discord", SourceKind::App),
            info(SourceId::app("nvda.exe"), "NVDA", SourceKind::App),
        ];
        let chosen = vec![SourceId::app("nvda.exe"), SourceId::device("b")];
        let names: Vec<String> = entries(&found, &chosen).into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["Mic B", "NVDA", "Mic A", "System audio", "Discord"]);
    }
}
