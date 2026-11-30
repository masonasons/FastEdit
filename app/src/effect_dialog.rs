//! Generic, accessible parameter dialog for any effect, with realtime
//! preview: F4 loops the selection through the effect, F8 stops. Parameter
//! changes are sent to the audio thread as they happen.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use fastedit_core::Audio;
use fastedit_dsp::{Ctx, Effect, ParamKind, Render, prepare_ctx};
use wxdragon::prelude::*;

use crate::dialogs::Form;
use crate::generate::{NEW_CHANNELS, NEW_RATE, Placement};
use crate::state::with;

thread_local! {
    /// Last values used per effect, so dialogs reopen where you left them.
    static LAST: RefCell<HashMap<&'static str, Vec<f32>>> = RefCell::new(HashMap::new());
    /// Last generator length (seconds), shared by all generators.
    static GEN_SECONDS: std::cell::Cell<f64> = const { std::cell::Cell::new(2.0) };
}

/// What the dialog works on.
enum Target<'a> {
    /// Process `range` of `audio`.
    Effect { audio: &'a Audio, range: Range<usize> },
    /// Write a new signal at this format; the dialog adds Length and,
    /// when a sound is open, Placement.
    Generator { rate: u32, channels: usize, has_doc: bool, has_sel: bool },
}

/// A generator dialog's extra choices.
struct GenChoice {
    seconds: f64,
    placement: Placement,
}

#[derive(Clone)]
enum Control {
    Number(crate::number::NumberField),
    Choice(Choice),
    Toggle(CheckBox),
}

impl Control {
    fn value(&self) -> f32 {
        match self {
            Control::Number(s) => s.value() as f32,
            Control::Choice(c) => c.get_selection().unwrap_or(0) as f32,
            Control::Toggle(c) => {
                if c.is_checked() {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
    fn set(&self, v: f32) {
        match self {
            Control::Number(s) => s.set_value(v as f64),
            Control::Choice(c) => c.set_selection(v.max(0.0) as u32),
            Control::Toggle(c) => c.set_value(v >= 0.5),
        }
    }
}

pub fn run(effect: &'static dyn Effect) {
    let Some(Some((frame, audio, range))) = with(|s| {
        if !s.need_doc() {
            return None;
        }
        s.stop_for_edit();
        let d = s.doc.as_ref().unwrap();
        Some((s.frame, d.audio().clone(), d.target_range()))
    }) else {
        return;
    };
    if range.is_empty() {
        with(|s| s.say("Nothing to process"));
        return;
    }
    let values = if effect.params().is_empty() {
        Vec::new()
    } else {
        match show(frame, effect, Target::Effect { audio: &audio, range: range.clone() }) {
            Some((v, _)) => v,
            None => {
                with(|s| s.say("Cancelled"));
                return;
            }
        }
    };
    apply(effect, &values, &audio, range);
}

/// Tools menu generators (tone, FM): dialog, then generate and place.
pub fn run_generator(g: &'static dyn Effect) {
    let Some((frame, rate, channels, has_doc, has_sel)) = with(|s| {
        s.stop_for_edit();
        match s.doc.as_ref() {
            Some(d) => (s.frame, d.rate(), d.channels(), true, !d.selection().is_empty()),
            None => (s.frame, NEW_RATE, NEW_CHANNELS, false, false),
        }
    }) else {
        return;
    };
    let Some((values, Some(choice))) = show(frame, g, Target::Generator { rate, channels, has_doc, has_sel }) else {
        with(|s| s.say("Cancelled"));
        return;
    };
    let frames = (choice.seconds * rate as f64).round() as usize;
    let audio = {
        let _busy = BusyCursor::new(None);
        fastedit_dsp::generate(g, &values, rate, channels, frames)
    };
    let name = g.plain_name().trim_end_matches("...").to_string();
    crate::generate::place(&name, audio, choice.placement);
}

fn apply(effect: &dyn Effect, values: &[f32], audio: &Audio, range: Range<usize>) {
    let name = effect.plain_name();
    let rendered = {
        let _busy = BusyCursor::new(None);
        fastedit_dsp::apply(effect, values, audio, range)
    };
    with(|s| {
        let d = s.doc.as_mut().unwrap();
        d.replace_range(&name, rendered.replace, &rendered.audio);
        s.edited(&format!("{name} applied"));
    });
}

/// Index of the preset whose values match `vals` (within rounding).
fn matching_preset(presets: &[fastedit_dsp::Preset], vals: &[f32]) -> Option<usize> {
    presets.iter().position(|p| {
        p.values.len() == vals.len()
            && p.values.iter().zip(vals).all(|(a, b)| (a - b).abs() <= 1e-3 * a.abs().max(b.abs()).max(1.0))
    })
}

fn show(frame: Frame, effect: &'static dyn Effect, target: Target) -> Option<(Vec<f32>, Option<GenChoice>)> {
    let specs = effect.params();
    let initial = LAST
        .with(|l| l.borrow().get(effect.id()).cloned())
        .filter(|v| v.len() == specs.len())
        .unwrap_or_else(|| effect.defaults());

    let form = Form::new(&frame, &effect.plain_name());
    // Preset list first: picking one fills in the controls below it.
    let presets = effect.presets();
    let preset_choice = (!presets.is_empty()).then(|| {
        let mut names = vec!["Custom"];
        names.extend(presets.iter().map(|p| p.name));
        let current = matching_preset(presets, &initial).map_or(0, |i| i + 1);
        form.choice("Preset", &names, current)
    });
    let controls: Vec<Control> = specs
        .iter()
        .zip(&initial)
        .map(|(p, &v)| {
            let label = if p.unit.is_empty() { p.name.to_string() } else { format!("{} ({})", p.name, p.unit) };
            match p.kind {
                ParamKind::Number { min, max, step, digits } => Control::Number(form.number_limited(
                    &label,
                    min as f64,
                    max as f64,
                    (p.limit_min as f64, p.limit_max as f64),
                    v as f64,
                    step as f64,
                    digits,
                )),
                ParamKind::Choice(opts) => Control::Choice(form.choice(&label, opts, v as usize)),
                ParamKind::Toggle => Control::Toggle(form.checkbox(&label, v >= 0.5)),
            }
        })
        .collect();

    // Generators: how long, and where the result goes.
    let gen_format = match &target {
        Target::Generator { rate, channels, .. } => Some((*rate, *channels)),
        Target::Effect { .. } => None,
    };
    let length = gen_format.map(|_| form.number("Length (seconds)", 0.01, 3600.0, GEN_SECONDS.with(|c| c.get()), 0.5, 3));
    let placement = match &target {
        Target::Generator { has_doc: true, has_sel, .. } => {
            Some(form.choice("Placement", &Placement::LABELS, Placement::default_for(*has_sel)))
        }
        _ => None,
    };

    let previewable = effect.render() != Render::Offline;
    let mut extra = Vec::new();
    let preview_btn = Button::builder(&form.dlg).with_label("&Preview (F4)").build();
    let stop_btn = Button::builder(&form.dlg).with_label("S&top (F8)").build();
    let reset_btn = Button::builder(&form.dlg).with_label("&Reset").build();
    if previewable {
        extra.push(preview_btn);
        extra.push(stop_btn);
    } else {
        preview_btn.hide();
        stop_btn.hide();
    }
    extra.push(reset_btn);
    form.finish_layout(&extra);

    let read = {
        let controls = controls.clone();
        move || controls.iter().zip(specs).map(|(c, p)| p.clamp(c.value())).collect::<Vec<f32>>()
    };
    // Effects preview the selection; generators preview over silence of the
    // chosen length (built when preview starts, so Length changes apply).
    let effect_ctx: Option<(Rc<Ctx>, Range<usize>)> = match &target {
        Target::Effect { audio, range } => Some((Rc::new(prepare_ctx(audio, range.clone())), range.clone())),
        Target::Generator { .. } => None,
    };
    let sent: Rc<RefCell<Vec<f32>>> = Rc::new(RefCell::new(initial.clone()));

    let start_preview = {
        let (read, sent, effect_ctx, length) = (read.clone(), sent.clone(), effect_ctx.clone(), length.clone());
        move || {
            if !previewable {
                return;
            }
            let vals = read();
            *sent.borrow_mut() = vals.clone();
            // Generators: a silent source of the chosen length to write over.
            let gen_source = match (gen_format, &length) {
                (Some((rate, channels)), Some(len)) => {
                    let frames = ((len.value() * rate as f64).round() as usize).max(1);
                    Some(Audio::silence(rate, channels, frames))
                }
                _ => None,
            };
            let (ctx, range) = match (&effect_ctx, &gen_source) {
                (Some((ctx, range)), _) => ((**ctx).clone(), range.clone()),
                (None, Some(src)) => (prepare_ctx(src, 0..src.len()), 0..src.len()),
                (None, None) => return,
            };
            let proc = effect.create(&ctx, &vals);
            with(|s| match s.engine.as_mut() {
                Some(en) => {
                    en.stop();
                    if let Some(src) = gen_source {
                        en.set_source(std::sync::Arc::new(src));
                    }
                    en.set_processor(Some(proc));
                    en.set_params(&vals);
                    en.play(range.start, range.clone(), true);
                }
                None => s.say("No audio output device"),
            });
        }
    };
    let stop_preview = || {
        with(|s| {
            if let Some(en) = s.engine.as_mut() {
                en.stop();
            }
        });
    };

    {
        let start = start_preview.clone();
        preview_btn.on_click(move |_| start());
    }
    stop_btn.on_click(move |_| {
        stop_preview();
        with(|s| s.say("Stopped"));
    });
    {
        let controls = controls.clone();
        reset_btn.on_click(move |_| {
            for (c, p) in controls.iter().zip(specs) {
                c.set(p.default);
            }
            with(|s| s.say("Defaults restored"));
        });
    }
    {
        let start = start_preview.clone();
        form.dlg.on_char_hook(move |e: WindowEventData| {
            let mut handled = false;
            if let WindowEventData::Keyboard(k) = &e {
                if !k.control_down() && !k.alt_down() {
                    match k.get_key_code().unwrap_or(0) {
                        WXK_F4 => {
                            start();
                            handled = true;
                        }
                        WXK_F8 => {
                            stop_preview();
                            handled = true;
                        }
                        _ => {}
                    }
                }
            }
            e.skip(!handled);
        });
    }

    // Values as read back right after a preset was applied (controls round
    // to their display precision), so hand edits can be told apart.
    let applied: Rc<RefCell<Option<Vec<f32>>>> =
        Rc::new(RefCell::new(preset_choice.filter(|c| c.get_selection().unwrap_or(0) > 0).map(|_| read())));
    if let Some(pc) = preset_choice {
        let (controls, read, applied) = (controls.clone(), read.clone(), applied.clone());
        pc.on_selection_changed(move |_| {
            let Some(i) = pc.get_selection().and_then(|i| (i as usize).checked_sub(1)) else {
                *applied.borrow_mut() = None;
                return;
            };
            let Some(p) = presets.get(i) else { return };
            for (c, &v) in controls.iter().zip(p.values) {
                c.set(v);
            }
            *applied.borrow_mut() = Some(read());
        });
    }

    // Push parameter changes to the preview as they happen (arrows, typing,
    // choice changes). Polling the controls catches every edit path.
    let timer = Timer::new(&form.dlg);
    {
        let (read, sent, applied) = (read.clone(), sent.clone(), applied.clone());
        timer.on_tick(move |_| {
            let vals = read();
            if *sent.borrow() != vals {
                // Editing a value by hand leaves the chosen preset: show Custom.
                if let Some(pc) = preset_choice {
                    let edited = applied.borrow().as_ref().is_some_and(|a| *a != vals);
                    if edited {
                        *applied.borrow_mut() = None;
                        pc.set_selection(0);
                    }
                }
                with(|s| {
                    if let Some(en) = s.engine.as_mut() {
                        en.set_params(&vals);
                    }
                });
                *sent.borrow_mut() = vals;
            }
        });
    }
    timer.start(30, false);

    if let Some(pc) = preset_choice {
        pc.set_focus();
    } else if let Some(Control::Number(first)) = controls.first() {
        first.set_focus();
    }
    let ok = form.show();
    timer.stop();
    let vals = read();
    with(|s| {
        if let Some(en) = s.engine.as_mut() {
            en.stop();
            en.set_processor(None);
        }
        // A generator preview swapped the engine's source; give it the
        // sound back.
        if gen_format.is_some() {
            s.sync_engine();
        }
    });
    if !ok {
        return None;
    }
    LAST.with(|l| l.borrow_mut().insert(effect.id(), vals.clone()));
    let generator = length.map(|len| {
        let seconds = len.value();
        GEN_SECONDS.with(|c| c.set(seconds));
        let placement = placement
            .and_then(|c| c.get_selection())
            .and_then(|i| Placement::ALL.get(i as usize).copied())
            .unwrap_or(Placement::Insert);
        GenChoice { seconds, placement }
    });
    Some((vals, generator))
}
