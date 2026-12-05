//! The effect set. Each effect is a unit struct implementing [`Effect`] plus
//! a processor. Delay buffers are sized for the parameter maximum at
//! creation so live parameter changes never allocate.

use std::f32::consts::{PI, TAU};

use crate::biquad::{Cascade, Coefs, Shape, butterworth_q};
use crate::fastplay::basic as fp;
use crate::{Cancelled, Category, Ctx, Effect, ParamSpec, Processor, Progress, Render, db_to_gain};

/// All effects, in menu order within each category.
pub fn registry() -> &'static [&'static dyn Effect] {
    &[
        // Volume
        &ChangeVolume,
        &FadeIn,
        &FadeOut,
        &ShapeVolume,
        &Maximize,
        &Silence,
        &fp::AutoGain,
        // Filter
        &LowPass,
        &HighPass,
        &BandPass,
        &Notch,
        &fp::Equalizer,
        &DcOffset,
        // Dynamics
        &fp::Compressor,
        &Limiter,
        &NoiseGate,
        // Delay (FastPlay's echo and both of its reverbs)
        &fp::Echo,
        &crate::fastplay::reverb::Reverb,
        &crate::fastplay::efx::RoomReverb,
        // Modulation
        &Flanger,
        &Chorus,
        &Phaser,
        &Tremolo,
        // Distortion
        &Distortion,
        // Channel
        &Pan,
        &fp::StereoWidth,
        &fp::ReduceVocals,
        &ChannelMixer,
        &SwapChannels,
        &MixToMono,
        // Special
        &Invert,
        &Reverse,
        &TrimSilence,
        &crate::timepitch::Pitch,
        &crate::timepitch::Time,
        &crate::doppler::Doppler,
        &crate::timepitch::SlidingStretch,
    ]
}

/// One-pole parameter smoother (~10 ms) to avoid zipper noise when
/// parameters change during preview.
#[derive(Clone, Copy)]
struct Smooth {
    cur: f32,
    target: f32,
    k: f32,
}

impl Smooth {
    fn new(v: f32, rate: f32) -> Self {
        Self { cur: v, target: v, k: 1.0 - (-1.0 / (0.01 * rate)).exp() }
    }
    fn set(&mut self, v: f32) {
        self.target = v;
    }
    #[inline]
    fn next(&mut self) -> f32 {
        self.cur += (self.target - self.cur) * self.k;
        self.cur
    }
    fn snap(&mut self) {
        self.cur = self.target;
    }
}

/// Hard upper limit for frequency parameters: Nyquist at 192 kHz. Filters
/// clamp below the actual Nyquist frequency themselves.
const FREQ_LIMIT: f32 = 96000.0;

fn ms_coef(ms: f32, rate: f32) -> f32 {
    if ms <= 0.0 { 1.0 } else { 1.0 - (-1.0 / (ms * 0.001 * rate)).exp() }
}

macro_rules! effect_meta {
    ($ty:ident, $id:literal, $name:literal, $cat:ident) => {
        fn id(&self) -> &'static str {
            $id
        }
        fn name(&self) -> &'static str {
            $name
        }
        fn category(&self) -> Category {
            Category::$cat
        }
    };
}

/// Processor that does nothing (offline effects).
pub(crate) struct NoOp;
impl Processor for NoOp {
    fn set_params(&mut self, _: &[f32]) {}
    fn reset(&mut self) {}
    fn process(&mut self, _: u64, _: &mut [&mut [f32]]) {}
}

// ===================================================================== Volume

pub struct ChangeVolume;
static VOLUME_PARAMS: [ParamSpec; 1] = [ParamSpec::number("gain", "Volume change", "dB", -60.0, 40.0, 0.0, 0.5, 1).limits(-120.0, 60.0)];

struct GainProc {
    g: Smooth,
    db_offset: f32,
}
impl Processor for GainProc {
    fn set_params(&mut self, p: &[f32]) {
        self.g.set(db_to_gain(p[0] + self.db_offset));
    }
    fn reset(&mut self) {
        self.g.snap();
    }
    fn process(&mut self, _pos: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs[0].len();
        for i in 0..n {
            let g = self.g.next();
            for b in bufs.iter_mut() {
                b[i] *= g;
            }
        }
    }
}

impl Effect for ChangeVolume {
    effect_meta!(ChangeVolume, "volume", "Change &Volume...", Volume);
    fn params(&self) -> &'static [ParamSpec] {
        &VOLUME_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        Box::new(GainProc { g: Smooth::new(db_to_gain(p[0]), ctx.rate), db_offset: 0.0 })
    }
}

const FADE_CURVES: &[&str] = &["Linear", "Equal power", "Logarithmic"];

fn fade_shape(curve: usize, t: f32, from: f32, to: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    match curve {
        1 => from + (to - from) * (t * PI / 2.0).sin(),
        2 => {
            // Interpolate in dB between the endpoints (floor -60 dB).
            let a = crate::gain_to_db(from.max(0.001));
            let b = crate::gain_to_db(to.max(0.001));
            let g = db_to_gain(a + (b - a) * t);
            // Make the silent end exactly silent.
            if (t >= 1.0 && to == 0.0) || (t <= 0.0 && from == 0.0) { 0.0 } else { g }
        }
        _ => from + (to - from) * t,
    }
}

struct FadeProc {
    fade_in: bool,
    level: f32,
    curve: usize,
    len: u64,
}
impl Processor for FadeProc {
    fn set_params(&mut self, p: &[f32]) {
        self.level = p[0] / 100.0;
        self.curve = p[1] as usize;
    }
    fn reset(&mut self) {}
    fn process(&mut self, pos: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs[0].len();
        let len = self.len.max(1) as f32;
        for i in 0..n {
            let t = (pos + i as u64) as f32 / len;
            let g = if self.fade_in {
                fade_shape(self.curve, t, self.level, 1.0)
            } else {
                fade_shape(self.curve, t, 1.0, self.level)
            };
            for b in bufs.iter_mut() {
                b[i] *= g;
            }
        }
    }
}

pub struct FadeIn;
static FADE_IN_PARAMS: [ParamSpec; 2] = [
    ParamSpec::number("level", "Initial volume", "%", 0.0, 100.0, 0.0, 1.0, 0).limits(0.0, 400.0),
    ParamSpec::choice("curve", "Curve", FADE_CURVES, 0),
];
impl Effect for FadeIn {
    effect_meta!(FadeIn, "fade_in", "Fade &In...", Volume);
    fn params(&self) -> &'static [ParamSpec] {
        &FADE_IN_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let mut f = FadeProc { fade_in: true, level: 0.0, curve: 0, len: ctx.range_len };
        f.set_params(p);
        Box::new(f)
    }
}

pub struct FadeOut;
static FADE_OUT_PARAMS: [ParamSpec; 2] = [
    ParamSpec::number("level", "Final volume", "%", 0.0, 100.0, 0.0, 1.0, 0).limits(0.0, 400.0),
    ParamSpec::choice("curve", "Curve", FADE_CURVES, 0),
];
impl Effect for FadeOut {
    effect_meta!(FadeOut, "fade_out", "Fade &Out...", Volume);
    fn params(&self) -> &'static [ParamSpec] {
        &FADE_OUT_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let mut f = FadeProc { fade_in: false, level: 0.0, curve: 0, len: ctx.range_len };
        f.set_params(p);
        Box::new(f)
    }
}

/// GoldWave's Shape Volume, without the drawn shape: the volume moves from
/// a start level to a middle level (which can hold steady for part of the
/// selection) and on to an end level, along a fade curve. Covers fades,
/// swells, and dipping music under a voice-over.
pub struct ShapeVolume;
static SHAPE_PARAMS: [ParamSpec; 6] = [
    ParamSpec::number("start", "Volume at the start", "%", 0.0, 200.0, 100.0, 5.0, 0).limits(0.0, 400.0),
    ParamSpec::number("middle", "Volume in the middle", "%", 0.0, 200.0, 100.0, 5.0, 0).limits(0.0, 400.0),
    ParamSpec::number("end", "Volume at the end", "%", 0.0, 200.0, 100.0, 5.0, 0).limits(0.0, 400.0),
    ParamSpec::number("mid_at", "Middle, through the selection", "%", 0.0, 100.0, 50.0, 5.0, 0),
    ParamSpec::number("hold", "Middle volume holds for", "% of the selection", 0.0, 100.0, 0.0, 5.0, 0),
    ParamSpec::choice("curve", "Curve", FADE_CURVES, 0),
];
//                       start  middle  end  mid at  hold  curve
static SHAPE_PRESETS: [crate::Preset; 6] = [
    crate::Preset { name: "Fade for voice-over", values: &[100.0, 30.0, 100.0, 50.0, 80.0, 2.0] },
    crate::Preset { name: "Swell", values: &[30.0, 100.0, 30.0, 50.0, 0.0, 1.0] },
    crate::Preset { name: "Dip in the middle", values: &[100.0, 20.0, 100.0, 50.0, 0.0, 2.0] },
    crate::Preset { name: "Fade in and out", values: &[0.0, 100.0, 0.0, 50.0, 80.0, 1.0] },
    crate::Preset { name: "Fade in", values: &[0.0, 100.0, 100.0, 100.0, 0.0, 1.0] },
    crate::Preset { name: "Fade out", values: &[100.0, 100.0, 0.0, 0.0, 0.0, 1.0] },
];

/// The Shape Volume gain at `t` (0 to 1 through the selection), from
/// clamped values.
fn shape_gain(p: &[f32], t: f32) -> f32 {
    let (start, mid, end) = (p[0] / 100.0, p[1] / 100.0, p[2] / 100.0);
    let at = (p[3] / 100.0).clamp(0.0, 1.0);
    let hold = (p[4] / 100.0).clamp(0.0, 1.0);
    let a = (at - hold / 2.0).max(0.0);
    let b = (at + hold / 2.0).min(1.0);
    let curve = p[5].round().max(0.0) as usize;
    let t = t.clamp(0.0, 1.0);
    if t < a {
        fade_shape(curve, t / a, start, mid)
    } else if t <= b {
        mid
    } else if b < 1.0 {
        fade_shape(curve, (t - b) / (1.0 - b), mid, end)
    } else {
        end
    }
}

struct ShapeProc {
    p: [f32; 6],
    len: u64,
    rate: f32,
    /// About 2 ms of smoothing: enough to stop clicks when a setting changes
    /// during preview, short enough that a fade still reaches silence.
    g: Smooth,
}

impl ShapeProc {
    fn smoother(&self) -> Smooth {
        // Smooth's time constant is 10 ms of `rate`; a fifth of it is 2 ms.
        Smooth::new(shape_gain(&self.p, 0.0), self.rate / 5.0)
    }
}
impl Processor for ShapeProc {
    fn set_params(&mut self, p: &[f32]) {
        for (d, (s, spec)) in self.p.iter_mut().zip(p.iter().zip(SHAPE_PARAMS.iter())) {
            *d = spec.clamp(*s);
        }
    }
    fn reset(&mut self) {
        self.g = self.smoother();
    }
    fn process(&mut self, pos: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs.first().map_or(0, |b| b.len());
        let len = self.len.max(1) as f32;
        for i in 0..n {
            // Smoothed, so a setting changed during preview doesn't click.
            self.g.set(shape_gain(&self.p, (pos + i as u64) as f32 / len));
            let g = self.g.next();
            for b in bufs.iter_mut() {
                b[i] *= g;
            }
        }
    }
}

impl Effect for ShapeVolume {
    effect_meta!(ShapeVolume, "shape_volume", "S&hape Volume...", Volume);
    fn params(&self) -> &'static [ParamSpec] {
        &SHAPE_PARAMS
    }
    fn presets(&self) -> &'static [crate::Preset] {
        &SHAPE_PRESETS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let mut s = ShapeProc {
            p: [100.0, 100.0, 100.0, 50.0, 0.0, 0.0],
            len: ctx.range_len,
            rate: ctx.rate,
            g: Smooth::new(1.0, ctx.rate),
        };
        s.set_params(p);
        s.g = s.smoother();
        Box::new(s)
    }
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    #[test]
    fn voice_over_trough_dips_and_comes_back() {
        // 100% → 30%, held for the middle 80%, → 100%, straight lines.
        let p = [100.0, 30.0, 100.0, 50.0, 80.0, 0.0];
        assert!((shape_gain(&p, 0.0) - 1.0).abs() < 1e-6);
        assert!((shape_gain(&p, 0.05) - 0.65).abs() < 1e-3, "halfway down the first 10%");
        assert!((shape_gain(&p, 0.5) - 0.3).abs() < 1e-6);
        assert!((shape_gain(&p, 0.89) - 0.3).abs() < 1e-6, "held");
        assert!((shape_gain(&p, 1.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn fade_in_preset_reaches_full_volume_and_processing_follows_it() {
        let p = [0.0, 100.0, 100.0, 100.0, 0.0, 0.0];
        assert_eq!(shape_gain(&p, 0.0), 0.0);
        assert!((shape_gain(&p, 0.5) - 0.5).abs() < 1e-6);
        let ctx = Ctx { rate: 1000.0, channels: 1, range_len: 1000, peak: vec![1.0] };
        let mut proc = ShapeVolume.create(&ctx, &p);
        proc.reset();
        let mut buf = vec![1.0f32; 1000];
        proc.process(0, &mut [&mut buf[..]]);
        assert!(buf[0] < 0.01, "{}", buf[0]);
        assert!((buf[500] - 0.5).abs() < 0.02, "{}", buf[500]);
        assert!(buf[999] > 0.98, "{}", buf[999]);
        assert!(buf.iter().all(|x| x.is_finite()));
    }
}

pub struct Maximize;
static MAXIMIZE_PARAMS: [ParamSpec; 1] = [ParamSpec::number("peak", "Peak level", "dB", -40.0, 0.0, -1.0, 0.1, 1).limits(-120.0, 0.0)];
impl Effect for Maximize {
    effect_meta!(Maximize, "maximize", "&Maximize Volume...", Volume);
    fn params(&self) -> &'static [ParamSpec] {
        &MAXIMIZE_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let peak = ctx.peak.iter().cloned().fold(0.0f32, f32::max);
        let offset = if peak > 1e-9 { -crate::gain_to_db(peak) } else { 0.0 };
        Box::new(GainProc { g: Smooth::new(db_to_gain(p[0] + offset), ctx.rate), db_offset: offset })
    }
}

pub struct Silence;
struct SilenceProc;
impl Processor for SilenceProc {
    fn set_params(&mut self, _: &[f32]) {}
    fn reset(&mut self) {}
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        for b in bufs.iter_mut() {
            b.fill(0.0);
        }
    }
}
impl Effect for Silence {
    effect_meta!(Silence, "silence", "&Silence", Volume);
    fn create(&self, _: &Ctx, _: &[f32]) -> Box<dyn Processor> {
        Box::new(SilenceProc)
    }
}

// ===================================================================== Filter

const SLOPES: &[&str] = &["12 dB per octave", "24 dB per octave", "48 dB per octave"];

/// Frames between redesigns while a filter's settings glide.
const GLIDE_STEP: usize = 16;

/// An RBJ filter cascade designed from up to two settings (frequency, Q,
/// bandwidth or slope). Live changes to the numbers glide geometrically (they
/// are all positive) over about 10 ms, redesigning every [`GLIDE_STEP`]
/// frames: a sweep rather than a jump, which also keeps a sharp filter from
/// ringing up when the settings move fast. Choices (the slope) switch at
/// once. At rest it is exactly the design for the settings.
struct FilterProc {
    rate: f64,
    bank: Cascade,
    cur: [f32; 2],
    target: [f32; 2],
    /// Which settings glide (numbers) rather than switch (choices).
    glides: [bool; 2],
    /// Glide coefficient per step.
    k: f32,
    design: fn(&mut Cascade, f64, &[f32; 2]),
}
impl FilterProc {
    fn boxed(ctx: &Ctx, p: &[f32], glides: [bool; 2], design: fn(&mut Cascade, f64, &[f32; 2])) -> Box<dyn Processor> {
        let mut v = [0.0f32; 2];
        for (d, s) in v.iter_mut().zip(p) {
            *d = *s;
        }
        let rate = ctx.rate.max(1.0);
        let mut f = FilterProc {
            rate: rate as f64,
            bank: Cascade::new(),
            cur: v,
            target: v,
            glides,
            k: 1.0 - (-(GLIDE_STEP as f32) / (0.01 * rate)).exp(),
            design,
        };
        f.redesign();
        Box::new(f)
    }
    fn redesign(&mut self) {
        (self.design)(&mut self.bank, self.rate, &self.cur);
    }
    fn step(&mut self) {
        for (c, &t) in self.cur.iter_mut().zip(&self.target) {
            if *c != t {
                let r = t / *c;
                *c = if *c > 0.0 && t > 0.0 && (r - 1.0).abs() > 1e-4 { *c * r.powf(self.k) } else { t };
            }
        }
        self.redesign();
    }
}
impl Processor for FilterProc {
    fn set_params(&mut self, p: &[f32]) {
        let mut switched = false;
        for (i, &v) in p.iter().enumerate().take(2) {
            self.target[i] = v;
            if !self.glides[i] && self.cur[i] != v {
                self.cur[i] = v;
                switched = true;
            }
        }
        if switched {
            self.redesign();
        }
    }
    fn reset(&mut self) {
        self.bank.reset();
        self.cur = self.target;
        self.redesign();
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs.first().map_or(0, |b| b.len());
        let mut off = 0;
        while off < n {
            let m = if self.cur != self.target {
                self.step();
                GLIDE_STEP.min(n - off)
            } else {
                n - off
            };
            self.bank.process_range(bufs, off, off + m);
            off += m;
        }
    }
}

/// Butterworth low or high pass: `v` is the cutoff and the slope.
fn pass_design(bank: &mut Cascade, rate: f64, high: bool, v: &[f32; 2]) {
    let stages = [1, 2, 4][(v[1] as usize).min(2)];
    bank.set_stages(stages);
    for k in 0..stages {
        let q = butterworth_q(stages, k);
        let shape = if high { Shape::HighPass } else { Shape::LowPass };
        bank.coefs[k] = Coefs::new(shape, rate, v[0] as f64, q);
    }
}

/// `stages` identical stages.
fn same_stages(bank: &mut Cascade, stages: usize, shape: Shape, rate: f64, freq: f64, q: f64) {
    bank.set_stages(stages);
    for c in bank.coefs.iter_mut().take(stages) {
        *c = Coefs::new(shape, rate, freq, q);
    }
}

pub struct LowPass;
static LOWPASS_PARAMS: [ParamSpec; 2] = [
    ParamSpec::number("freq", "Cutoff frequency", "Hz", 10.0, 22000.0, 5000.0, 10.0, 0).limits(1.0, FREQ_LIMIT),
    ParamSpec::choice("slope", "Steepness", SLOPES, 1),
];
impl Effect for LowPass {
    effect_meta!(LowPass, "lowpass", "&Low Pass...", Filter);
    fn params(&self) -> &'static [ParamSpec] {
        &LOWPASS_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        FilterProc::boxed(ctx, p, [true, false], |bank, rate, v| pass_design(bank, rate, false, v))
    }
}

pub struct HighPass;
static HIGHPASS_PARAMS: [ParamSpec; 2] = [
    ParamSpec::number("freq", "Cutoff frequency", "Hz", 10.0, 22000.0, 100.0, 10.0, 0).limits(1.0, FREQ_LIMIT),
    ParamSpec::choice("slope", "Steepness", SLOPES, 1),
];
impl Effect for HighPass {
    effect_meta!(HighPass, "highpass", "&High Pass...", Filter);
    fn params(&self) -> &'static [ParamSpec] {
        &HIGHPASS_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        FilterProc::boxed(ctx, p, [true, false], |bank, rate, v| pass_design(bank, rate, true, v))
    }
}

pub struct BandPass;
static BANDPASS_PARAMS: [ParamSpec; 2] = [
    ParamSpec::number("freq", "Center frequency", "Hz", 20.0, 20000.0, 1000.0, 10.0, 0).limits(1.0, FREQ_LIMIT),
    ParamSpec::number("bw", "Bandwidth", "octaves", 0.1, 6.0, 1.0, 0.1, 2).limits(0.01, 10.0),
];
fn bw_to_q(oct: f64) -> f64 {
    let p = 2f64.powf(oct);
    p.sqrt() / (p - 1.0)
}
impl Effect for BandPass {
    effect_meta!(BandPass, "bandpass", "&Band Pass...", Filter);
    fn params(&self) -> &'static [ParamSpec] {
        &BANDPASS_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        // Two cascaded stages for a steeper skirt.
        FilterProc::boxed(ctx, p, [true, true], |bank, rate, v| {
            same_stages(bank, 2, Shape::BandPass, rate, v[0] as f64, bw_to_q(v[1] as f64))
        })
    }
}

pub struct Notch;
static NOTCH_PARAMS: [ParamSpec; 2] = [
    ParamSpec::number("freq", "Frequency", "Hz", 20.0, 20000.0, 60.0, 1.0, 1).limits(1.0, FREQ_LIMIT),
    ParamSpec::number("q", "Q (sharpness)", "", 0.5, 100.0, 10.0, 0.5, 1).limits(0.05, 1000.0),
];
impl Effect for Notch {
    effect_meta!(Notch, "notch", "&Notch...", Filter);
    fn params(&self) -> &'static [ParamSpec] {
        &NOTCH_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        FilterProc::boxed(ctx, p, [true, true], |bank, rate, v| {
            same_stages(bank, 1, Shape::Notch, rate, v[0] as f64, v[1] as f64)
        })
    }
}

pub struct DcOffset;
impl Effect for DcOffset {
    effect_meta!(DcOffset, "dc_offset", "Remove &DC Offset", Filter);
    fn create(&self, ctx: &Ctx, _: &[f32]) -> Box<dyn Processor> {
        FilterProc::boxed(ctx, &[], [false, false], |bank, rate, _| same_stages(bank, 1, Shape::HighPass, rate, 5.0, 0.707))
    }
}

// =================================================================== Dynamics

pub struct Limiter;
static LIMIT_PARAMS: [ParamSpec; 3] = [
    ParamSpec::number("ceiling", "Ceiling", "dB", -30.0, 0.0, -1.0, 0.1, 1).limits(-60.0, 0.0),
    ParamSpec::number("input", "Input gain", "dB", -12.0, 24.0, 0.0, 0.5, 1).limits(-60.0, 60.0),
    ParamSpec::number("release", "Release", "ms", 1.0, 1000.0, 50.0, 1.0, 0).limits(0.0, 10000.0),
];
struct LimitProc {
    rate: f32,
    ceiling: f32,
    input: Smooth,
    rel: f32,
    gain: f32,
}
impl Processor for LimitProc {
    fn set_params(&mut self, p: &[f32]) {
        self.ceiling = db_to_gain(p[0]);
        self.input.set(db_to_gain(p[1]));
        self.rel = ms_coef(p[2], self.rate);
    }
    fn reset(&mut self) {
        self.gain = 1.0;
        self.input.snap();
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs[0].len();
        for i in 0..n {
            let ig = self.input.next();
            let peak = bufs.iter().fold(0.0f32, |m, b| m.max((b[i] * ig).abs()));
            let need = if peak > self.ceiling { self.ceiling / peak } else { 1.0 };
            // Instant attack guarantees no overs; smooth release.
            if need < self.gain {
                self.gain = need;
            } else {
                self.gain += (need - self.gain) * self.rel;
            }
            let g = ig * self.gain;
            for b in bufs.iter_mut() {
                b[i] = (b[i] * g).clamp(-self.ceiling, self.ceiling);
            }
        }
    }
}
impl Effect for Limiter {
    effect_meta!(Limiter, "limiter", "&Limiter...", Dynamics);
    fn params(&self) -> &'static [ParamSpec] {
        &LIMIT_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let mut l =
            LimitProc { rate: ctx.rate, ceiling: 1.0, input: Smooth::new(db_to_gain(p[1]), ctx.rate), rel: 0.0, gain: 1.0 };
        l.set_params(p);
        Box::new(l)
    }
}

pub struct NoiseGate;
static GATE_PARAMS: [ParamSpec; 5] = [
    ParamSpec::number("thresh", "Threshold", "dB", -90.0, 0.0, -50.0, 0.5, 1).limits(-120.0, 0.0),
    ParamSpec::number("floor", "Attenuation", "dB", -90.0, 0.0, -80.0, 1.0, 0).limits(-120.0, 0.0),
    ParamSpec::number("attack", "Attack", "ms", 0.1, 100.0, 1.0, 0.1, 1).limits(0.0, 1000.0),
    ParamSpec::number("hold", "Hold", "ms", 0.0, 2000.0, 50.0, 5.0, 0).limits(0.0, 10000.0),
    ParamSpec::number("release", "Release", "ms", 1.0, 3000.0, 150.0, 5.0, 0).limits(0.0, 10000.0),
];
struct GateProc {
    rate: f32,
    thresh: f32,
    floor: f32,
    att: f32,
    rel: f32,
    hold: u32,
    held: u32,
    gain: f32,
}
impl Processor for GateProc {
    fn set_params(&mut self, p: &[f32]) {
        self.thresh = db_to_gain(p[0]);
        self.floor = db_to_gain(p[1]);
        self.att = ms_coef(p[2], self.rate);
        self.hold = (p[3] * 0.001 * self.rate) as u32;
        self.rel = ms_coef(p[4], self.rate);
    }
    fn reset(&mut self) {
        self.gain = self.floor;
        self.held = 0;
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs[0].len();
        for i in 0..n {
            let peak = bufs.iter().fold(0.0f32, |m, b| m.max(b[i].abs()));
            let open = if peak >= self.thresh {
                self.held = self.hold;
                true
            } else if self.held > 0 {
                self.held -= 1;
                true
            } else {
                false
            };
            let target = if open { 1.0 } else { self.floor };
            let k = if target > self.gain { self.att } else { self.rel };
            self.gain += (target - self.gain) * k;
            for b in bufs.iter_mut() {
                b[i] *= self.gain;
            }
        }
    }
}
impl Effect for NoiseGate {
    effect_meta!(NoiseGate, "noise_gate", "Noise &Gate...", Dynamics);
    fn params(&self) -> &'static [ParamSpec] {
        &GATE_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let mut g = GateProc { rate: ctx.rate, thresh: 0.0, floor: 0.0, att: 0.0, rel: 0.0, hold: 0, held: 0, gain: 1.0 };
        g.set_params(p);
        g.gain = 1.0;
        Box::new(g)
    }
}

// ====================================================================== Delay

/// Power-of-two circular delay line.
struct DelayLine {
    buf: Vec<f32>,
    mask: usize,
    w: usize,
}
impl DelayLine {
    fn new(max: usize) -> Self {
        let n = (max + 4).next_power_of_two();
        Self { buf: vec![0.0; n], mask: n - 1, w: 0 }
    }
    fn clear(&mut self) {
        self.buf.fill(0.0);
    }
    #[inline]
    fn read(&self, d: usize) -> f32 {
        self.buf[(self.w.wrapping_sub(d)) & self.mask]
    }
    /// Fractional read with linear interpolation.
    #[inline]
    fn read_frac(&self, d: f32) -> f32 {
        let di = d as usize;
        let fr = d - di as f32;
        let a = self.read(di);
        let b = self.read(di + 1);
        a + (b - a) * fr
    }
    #[inline]
    fn push(&mut self, x: f32) {
        self.w = (self.w + 1) & self.mask;
        self.buf[self.w] = x;
    }
}

// ================================================================= Modulation

struct ModDelayProc {
    rate: f32,
    lines: Vec<DelayLine>,
    /// Longest delay the lines can be read at, in frames.
    max_d: f32,
    base: f32,
    depth: f32,
    lfo_inc: f32,
    phase: f32,
    fb: f32,
    mix: f32,
    last: Vec<f32>,
}
impl Processor for ModDelayProc {
    fn set_params(&mut self, p: &[f32]) {
        self.base = p[0] * 0.001 * self.rate;
        self.depth = p[1] * 0.001 * self.rate;
        self.lfo_inc = p[2] / self.rate;
        // Below 100% the loop is bounded (interpolated reads never gain).
        self.fb = (p[3] / 100.0).clamp(-MOD_FB_LIMIT / 100.0, MOD_FB_LIMIT / 100.0);
        self.mix = p[4] / 100.0;
    }
    fn reset(&mut self) {
        self.lines.iter_mut().for_each(DelayLine::clear);
        self.last.fill(0.0);
        self.phase = 0.0;
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs[0].len();
        let nch = bufs.len();
        for i in 0..n {
            for (ch, b) in bufs.iter_mut().enumerate() {
                // Offset LFO phase per channel for stereo movement.
                let ph = self.phase + ch as f32 / nch.max(2) as f32 * 0.25;
                let lfo = 0.5 - 0.5 * (TAU * ph).cos();
                let d = (self.base + self.depth * lfo).clamp(1.0, self.max_d);
                let line = &mut self.lines[ch];
                let x = b[i];
                let y = line.read_frac(d);
                line.push(x + y * self.fb);
                self.last[ch] = y;
                b[i] = x * (1.0 - self.mix * 0.5) + y * self.mix;
            }
            self.phase += self.lfo_inc;
            if self.phase >= 1.0 {
                self.phase = self.phase.fract();
            }
        }
    }
}
/// Hard limits of the flanger and chorus: delay, depth (ms) and feedback (%).
const MOD_DELAY_LIMIT_MS: f32 = 1000.0;
const MOD_DEPTH_LIMIT_MS: f32 = 500.0;
const MOD_FB_LIMIT: f32 = 99.0;
fn mod_delay(ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
    // Sized for the hard limits, so live changes never allocate.
    let max = ((MOD_DELAY_LIMIT_MS + MOD_DEPTH_LIMIT_MS) * 0.001 * ctx.rate) as usize + 4;
    let mut m = ModDelayProc {
        rate: ctx.rate,
        lines: (0..ctx.channels).map(|_| DelayLine::new(max)).collect(),
        max_d: max as f32,
        base: 0.0,
        depth: 0.0,
        lfo_inc: 0.0,
        phase: 0.0,
        fb: 0.0,
        mix: 0.0,
        last: vec![0.0; ctx.channels],
    };
    m.set_params(p);
    Box::new(m)
}

pub struct Flanger;
static FLANGER_PARAMS: [ParamSpec; 5] = [
    ParamSpec::number("delay", "Delay", "ms", 0.1, 50.0, 1.0, 0.1, 1).limits(0.0, MOD_DELAY_LIMIT_MS),
    ParamSpec::number("depth", "Depth", "ms", 0.0, 25.0, 3.0, 0.1, 1).limits(0.0, MOD_DEPTH_LIMIT_MS),
    ParamSpec::number("rate", "Rate", "Hz", 0.01, 10.0, 0.25, 0.01, 2).limits(0.001, 100.0),
    ParamSpec::number("fb", "Feedback", "%", -95.0, 95.0, 60.0, 1.0, 0).limits(-MOD_FB_LIMIT, MOD_FB_LIMIT),
    ParamSpec::number("mix", "Mix", "%", 0.0, 100.0, 70.0, 1.0, 0),
];
impl Effect for Flanger {
    effect_meta!(Flanger, "flanger", "&Flanger...", Modulation);
    fn params(&self) -> &'static [ParamSpec] {
        &FLANGER_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        mod_delay(ctx, p)
    }
}

pub struct Chorus;
static CHORUS_PARAMS: [ParamSpec; 5] = [
    ParamSpec::number("delay", "Delay", "ms", 0.1, 50.0, 20.0, 0.1, 1).limits(0.0, MOD_DELAY_LIMIT_MS),
    ParamSpec::number("depth", "Depth", "ms", 0.0, 25.0, 5.0, 0.1, 1).limits(0.0, MOD_DEPTH_LIMIT_MS),
    ParamSpec::number("rate", "Rate", "Hz", 0.01, 10.0, 0.8, 0.01, 2).limits(0.001, 100.0),
    ParamSpec::number("fb", "Feedback", "%", -95.0, 95.0, 0.0, 1.0, 0).limits(-MOD_FB_LIMIT, MOD_FB_LIMIT),
    ParamSpec::number("mix", "Mix", "%", 0.0, 100.0, 50.0, 1.0, 0),
];
impl Effect for Chorus {
    effect_meta!(Chorus, "chorus", "C&horus...", Modulation);
    fn params(&self) -> &'static [ParamSpec] {
        &CHORUS_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        mod_delay(ctx, p)
    }
}

pub struct Tremolo;
static TREMOLO_PARAMS: [ParamSpec; 3] = [
    ParamSpec::number("rate", "Rate", "Hz", 0.1, 30.0, 5.0, 0.1, 1).limits(0.01, 1000.0),
    ParamSpec::number("depth", "Depth", "%", 0.0, 100.0, 50.0, 1.0, 0).limits(0.0, 200.0),
    ParamSpec::choice("shape", "Shape", &["Sine", "Triangle", "Square"], 0),
];
struct TremoloProc {
    rate: f32,
    inc: f32,
    depth: Smooth,
    shape: usize,
    phase: f32,
}
impl Processor for TremoloProc {
    fn set_params(&mut self, p: &[f32]) {
        self.inc = p[0] / self.rate;
        self.depth.set(p[1] / 100.0);
        self.shape = p[2] as usize;
    }
    fn reset(&mut self) {
        self.phase = 0.0;
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs[0].len();
        for i in 0..n {
            let lfo = match self.shape {
                1 => 1.0 - (2.0 * self.phase - 1.0).abs(),
                2 => {
                    if self.phase < 0.5 {
                        1.0
                    } else {
                        0.0
                    }
                }
                _ => 0.5 + 0.5 * (TAU * self.phase).sin(),
            };
            let g = 1.0 - self.depth.next() * (1.0 - lfo);
            for b in bufs.iter_mut() {
                b[i] *= g;
            }
            self.phase += self.inc;
            if self.phase >= 1.0 {
                self.phase = self.phase.fract();
            }
        }
    }
}
impl Effect for Tremolo {
    effect_meta!(Tremolo, "tremolo", "&Tremolo...", Modulation);
    fn params(&self) -> &'static [ParamSpec] {
        &TREMOLO_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let mut t = TremoloProc { rate: ctx.rate, inc: 0.0, depth: Smooth::new(p[1] / 100.0, ctx.rate), shape: 0, phase: 0.0 };
        t.set_params(p);
        Box::new(t)
    }
}

// ===================================================================== Phaser

/// Most all-pass stages (the Stages choice's largest).
const PHASER_MAX_STAGES: usize = 12;
const PHASER_STAGES: [&str; 6] = ["2", "4", "6", "8", "10", "12"];

pub struct Phaser;
static PHASER_PARAMS: [ParamSpec; 7] = [
    ParamSpec::choice("stages", "Stages", &PHASER_STAGES, 2),
    ParamSpec::number("rate", "Rate", "Hz", 0.01, 10.0, 0.5, 0.01, 2).limits(0.001, 100.0),
    ParamSpec::number("low", "Lowest frequency", "Hz", 20.0, 5000.0, 200.0, 10.0, 0).limits(10.0, 20000.0),
    ParamSpec::number("high", "Highest frequency", "Hz", 100.0, 16000.0, 2000.0, 10.0, 0).limits(10.0, 20000.0),
    ParamSpec::number("fb", "Feedback", "%", -95.0, 95.0, 50.0, 1.0, 0).limits(-99.0, 99.0),
    ParamSpec::number("stereo", "Stereo phase", "degrees", 0.0, 180.0, 90.0, 5.0, 0),
    ParamSpec::number("mix", "Mix", "%", 0.0, 100.0, 50.0, 1.0, 0),
];
static PHASER_PRESETS: [crate::Preset; 6] = [
    crate::Preset { name: "Classic", values: &[2.0, 0.5, 200.0, 2000.0, 50.0, 90.0, 50.0] },
    crate::Preset { name: "Slow sweep", values: &[1.0, 0.1, 100.0, 4000.0, 30.0, 90.0, 50.0] },
    crate::Preset { name: "Jet", values: &[5.0, 0.2, 100.0, 8000.0, 85.0, 90.0, 50.0] },
    crate::Preset { name: "Fast warble", values: &[1.0, 4.0, 400.0, 1600.0, 20.0, 45.0, 50.0] },
    crate::Preset { name: "Deep", values: &[3.0, 0.3, 150.0, 3000.0, 70.0, 90.0, 50.0] },
    crate::Preset { name: "Stereo swirl", values: &[2.0, 0.4, 200.0, 2500.0, 40.0, 180.0, 50.0] },
];

/// A first-order all-pass stage's state.
#[derive(Clone, Copy, Default)]
struct AllPass {
    x1: f32,
    y1: f32,
}

/// The classic phaser: the signal through a chain of first-order all-pass
/// filters whose turnover frequency an LFO sweeps (exponentially, so the
/// sweep sounds even) between the lowest and highest frequency, mixed with
/// the dry signal so the phase shifts become moving notches; feedback
/// around the chain sharpens them. Each channel's LFO is offset by the
/// stereo phase. All-passes have unity gain and the feedback stays below
/// 100%, so it's stable at any setting.
struct PhaserProc {
    rate: f32,
    stages: usize,
    inc: f32,
    low: Smooth,
    high: Smooth,
    fb: Smooth,
    stereo: f32,
    mix: Smooth,
    phase: f32,
    /// Per channel: the stages and the chain's last output (for feedback).
    state: Vec<([AllPass; PHASER_MAX_STAGES], f32)>,
}

impl Processor for PhaserProc {
    fn set_params(&mut self, p: &[f32]) {
        self.stages = 2 * (p[0].round().clamp(0.0, (PHASER_STAGES.len() - 1) as f32) as usize + 1);
        self.inc = p[1].max(0.0) / self.rate;
        self.low.set(p[2].max(1.0));
        self.high.set(p[3].max(1.0));
        self.fb.set((p[4] / 100.0).clamp(-0.99, 0.99));
        self.stereo = p[5] / 360.0;
        self.mix.set((p[6] / 100.0).clamp(0.0, 1.0));
    }
    fn reset(&mut self) {
        for (st, last) in self.state.iter_mut() {
            *st = [AllPass::default(); PHASER_MAX_STAGES];
            *last = 0.0;
        }
        self.phase = 0.0;
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs[0].len();
        let nch = bufs.len().min(self.state.len());
        // Keep the swept frequency safely under Nyquist at any rate.
        let top = self.rate * 0.45;
        for i in 0..n {
            let (lo, hi) = (self.low.next().min(top), self.high.next().min(top));
            let (fb, mix) = (self.fb.next(), self.mix.next());
            for (ch, b) in bufs.iter_mut().take(nch).enumerate() {
                let ph = self.phase + self.stereo * ch as f32;
                let lfo = 0.5 - 0.5 * (TAU * ph).cos();
                // Exponential sweep from lo to hi (either way round).
                let f = lo * (hi / lo).powf(lfo);
                let t = (PI * f / self.rate).tan();
                let a = (t - 1.0) / (t + 1.0);
                let (st, last) = &mut self.state[ch];
                let x = b[i];
                let mut v = x + fb * *last;
                for s in st.iter_mut().take(self.stages) {
                    let y = a * v + s.x1 - a * s.y1;
                    s.x1 = v;
                    s.y1 = y;
                    v = y;
                }
                // Denormal guard: a fed-back tail decays towards zero.
                *last = if v.abs() < 1e-20 { 0.0 } else { v };
                b[i] = x * (1.0 - mix) + v * mix;
            }
            self.phase += self.inc;
            if self.phase >= 1.0 {
                self.phase = self.phase.fract();
            }
        }
    }
}

impl Effect for Phaser {
    effect_meta!(Phaser, "phaser", "&Phaser...", Modulation);
    fn params(&self) -> &'static [ParamSpec] {
        &PHASER_PARAMS
    }
    fn presets(&self) -> &'static [crate::Preset] {
        &PHASER_PRESETS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let mut ph = PhaserProc {
            rate: ctx.rate,
            stages: 6,
            inc: 0.0,
            low: Smooth::new(p[2].max(1.0), ctx.rate),
            high: Smooth::new(p[3].max(1.0), ctx.rate),
            fb: Smooth::new((p[4] / 100.0).clamp(-0.99, 0.99), ctx.rate),
            stereo: 0.25,
            mix: Smooth::new((p[6] / 100.0).clamp(0.0, 1.0), ctx.rate),
            phase: 0.0,
            state: vec![([AllPass::default(); PHASER_MAX_STAGES], 0.0); ctx.channels.max(1)],
        };
        ph.set_params(p);
        Box::new(ph)
    }
}

#[cfg(test)]
mod phaser_tests {
    use super::*;

    fn ctx(channels: usize) -> Ctx {
        crate::prepare_ctx(&fastedit_core::Audio::silence(44100, channels, 10), 0..10)
    }

    /// RMS of a centred-stereo sine through the phaser, per 50 ms window.
    fn windows(p: &[f32], freq: f32, secs: f32) -> Vec<f32> {
        let mut proc = Phaser.create(&ctx(2), p);
        let n = (44100.0 * secs) as usize;
        let s: Vec<f32> = (0..n).map(|i| (TAU * freq * i as f32 / 44100.0).sin() * 0.5).collect();
        let (mut l, mut r) = (s.clone(), s);
        proc.process(0, &mut [&mut l, &mut r]);
        assert!(l.iter().chain(&r).all(|v| v.is_finite()));
        l.chunks(2205).map(|c| (c.iter().map(|v| v * v).sum::<f32>() / c.len() as f32).sqrt()).collect()
    }

    #[test]
    fn it_sweeps_notches_through_a_steady_tone() {
        // A 1 kHz tone through the classic setting: as the notches sweep
        // past it the level dips and recovers (a plain gain wouldn't).
        let w = windows(&PHASER_PRESETS[0].values, 1000.0, 4.0);
        let (lo, hi) = w[4..].iter().fold((f32::MAX, 0f32), |(a, b), &v| (a.min(v), b.max(v)));
        assert!(hi > 0.3, "loud parts stay loud: {hi}");
        assert!(lo < hi * 0.5, "the sweep makes a clear dip: {lo} vs {hi}");
    }

    #[test]
    fn dry_mix_passes_through_untouched() {
        let mut p = PHASER_PRESETS[0].values.to_vec();
        p[6] = 0.0;
        let w = windows(&p, 1000.0, 1.0);
        for v in &w[2..] {
            assert!((v - 0.3536).abs() < 0.01, "{v}");
        }
    }

    #[test]
    fn stays_bounded_at_the_hard_limits() {
        // Most stages, fastest rate, extreme range, most feedback both ways.
        for fb in [99.0, -99.0] {
            let p = [5.0, 100.0, 10.0, 20000.0, fb, 180.0, 100.0];
            let w = windows(&p, 3000.0, 2.0);
            assert!(w.iter().all(|v| *v < 10.0), "fb {fb}: {:?}", &w[..4]);
        }
    }

    #[test]
    fn stereo_phase_makes_the_channels_differ() {
        let mut proc = Phaser.create(&ctx(2), &PHASER_PRESETS[5].values);
        let s: Vec<f32> = (0..44100).map(|i| (TAU * 800.0 * i as f32 / 44100.0).sin() * 0.5).collect();
        let (mut l, mut r) = (s.clone(), s);
        proc.process(0, &mut [&mut l, &mut r]);
        let diff: f32 = l.iter().zip(&r).map(|(a, b)| (a - b).abs()).sum::<f32>() / l.len() as f32;
        assert!(diff > 0.01, "centred input comes out different on each side: {diff}");
        // Mono works too.
        let mut m = Phaser.create(&ctx(1), &PHASER_PRESETS[0].values);
        let mut one = vec![0.25f32; 4410];
        m.process(0, &mut [&mut one]);
        assert!(one.iter().all(|v| v.is_finite()));
    }
}

// ================================================================= Distortion

pub struct Distortion;
static DIST_PARAMS: [ParamSpec; 4] = [
    ParamSpec::number("drive", "Drive", "dB", 0.0, 48.0, 12.0, 0.5, 1).limits(0.0, 80.0),
    ParamSpec::choice("type", "Type", &["Soft clip", "Hard clip", "Fold back"], 0),
    ParamSpec::number("out", "Output gain", "dB", -36.0, 12.0, -6.0, 0.5, 1).limits(-120.0, 24.0),
    ParamSpec::number("mix", "Mix", "%", 0.0, 100.0, 100.0, 1.0, 0),
];
struct DistProc {
    drive: Smooth,
    kind: usize,
    out: Smooth,
    mix: f32,
}
impl Processor for DistProc {
    fn set_params(&mut self, p: &[f32]) {
        self.drive.set(db_to_gain(p[0]));
        self.kind = p[1] as usize;
        self.out.set(db_to_gain(p[2]));
        self.mix = p[3] / 100.0;
    }
    fn reset(&mut self) {}
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs[0].len();
        for i in 0..n {
            let d = self.drive.next();
            let o = self.out.next();
            for b in bufs.iter_mut() {
                let x = b[i];
                let v = x * d;
                let y = match self.kind {
                    1 => v.clamp(-1.0, 1.0),
                    2 => {
                        let mut f = v;
                        for _ in 0..8 {
                            if f > 1.0 {
                                f = 2.0 - f;
                            } else if f < -1.0 {
                                f = -2.0 - f;
                            } else {
                                break;
                            }
                        }
                        // Driven too hard for eight folds: fold the rest
                        // in one step (a triangle of period 4).
                        if f.abs() > 1.0 {
                            let t = (f + 1.0).rem_euclid(4.0);
                            f = if t < 2.0 { t - 1.0 } else { 3.0 - t };
                        }
                        f
                    }
                    _ => v.tanh(),
                };
                b[i] = (x * (1.0 - self.mix) + y * self.mix) * o;
            }
        }
    }
}
impl Effect for Distortion {
    effect_meta!(Distortion, "distortion", "&Distortion...", Distortion);
    fn params(&self) -> &'static [ParamSpec] {
        &DIST_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let mut d = DistProc {
            drive: Smooth::new(db_to_gain(p[0]), ctx.rate),
            kind: 0,
            out: Smooth::new(db_to_gain(p[2]), ctx.rate),
            mix: 1.0,
        };
        d.set_params(p);
        Box::new(d)
    }
}

// ==================================================================== Channel

pub struct Pan;
static PAN_PARAMS: [ParamSpec; 1] =
    [ParamSpec::number("pan", "Pan (minus is left, plus is right)", "%", -100.0, 100.0, 0.0, 1.0, 0)];
struct PanProc {
    pan: Smooth,
}
impl Processor for PanProc {
    fn set_params(&mut self, p: &[f32]) {
        self.pan.set(p[0] / 100.0);
    }
    fn reset(&mut self) {}
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        if bufs.len() < 2 {
            return;
        }
        let n = bufs[0].len();
        for i in 0..n {
            let p = self.pan.next();
            // Balance law: the far side attenuates, centre is unity.
            let (gl, gr) = if p >= 0.0 { (1.0 - p, 1.0) } else { (1.0, 1.0 + p) };
            bufs[0][i] *= gl;
            bufs[1][i] *= gr;
        }
    }
}
impl Effect for Pan {
    effect_meta!(Pan, "pan", "&Pan...", Channel);
    fn params(&self) -> &'static [ParamSpec] {
        &PAN_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        Box::new(PanProc { pan: Smooth::new(p[0] / 100.0, ctx.rate) })
    }
}

pub struct ChannelMixer;
static MIXER_PARAMS: [ParamSpec; 4] = [
    ParamSpec::number("ll", "Left to left", "%", -200.0, 200.0, 100.0, 1.0, 0).limits(-1000.0, 1000.0),
    ParamSpec::number("rl", "Right to left", "%", -200.0, 200.0, 0.0, 1.0, 0).limits(-1000.0, 1000.0),
    ParamSpec::number("lr", "Left to right", "%", -200.0, 200.0, 0.0, 1.0, 0).limits(-1000.0, 1000.0),
    ParamSpec::number("rr", "Right to right", "%", -200.0, 200.0, 100.0, 1.0, 0).limits(-1000.0, 1000.0),
];
struct MixerProc {
    m: [Smooth; 4],
}
impl Processor for MixerProc {
    fn set_params(&mut self, p: &[f32]) {
        for (s, v) in self.m.iter_mut().zip(p) {
            s.set(v / 100.0);
        }
    }
    fn reset(&mut self) {}
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        if bufs.len() < 2 {
            return;
        }
        let n = bufs[0].len();
        for i in 0..n {
            let [ll, rl, lr, rr] = [self.m[0].next(), self.m[1].next(), self.m[2].next(), self.m[3].next()];
            let (l, r) = (bufs[0][i], bufs[1][i]);
            bufs[0][i] = l * ll + r * rl;
            bufs[1][i] = l * lr + r * rr;
        }
    }
}
impl Effect for ChannelMixer {
    effect_meta!(ChannelMixer, "channel_mixer", "Channel &Mixer...", Channel);
    fn params(&self) -> &'static [ParamSpec] {
        &MIXER_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        Box::new(MixerProc { m: [0, 1, 2, 3].map(|i| Smooth::new(p[i] / 100.0, ctx.rate)) })
    }
}

pub struct SwapChannels;
struct SwapProc;
impl Processor for SwapProc {
    fn set_params(&mut self, _: &[f32]) {}
    fn reset(&mut self) {}
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        if let [l, r, ..] = bufs {
            l.swap_with_slice(r);
        }
    }
}
impl Effect for SwapChannels {
    effect_meta!(SwapChannels, "swap", "&Swap Left and Right", Channel);
    fn create(&self, _: &Ctx, _: &[f32]) -> Box<dyn Processor> {
        Box::new(SwapProc)
    }
}

pub struct MixToMono;
struct MonoProc;
impl Processor for MonoProc {
    fn set_params(&mut self, _: &[f32]) {}
    fn reset(&mut self) {}
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let nch = bufs.len();
        if nch < 2 {
            return;
        }
        let n = bufs[0].len();
        let k = 1.0 / nch as f32;
        for i in 0..n {
            let m = bufs.iter().map(|b| b[i]).sum::<f32>() * k;
            for b in bufs.iter_mut() {
                b[i] = m;
            }
        }
    }
}
impl Effect for MixToMono {
    effect_meta!(MixToMono, "mono", "Mix to M&ono", Channel);
    fn create(&self, _: &Ctx, _: &[f32]) -> Box<dyn Processor> {
        Box::new(MonoProc)
    }
}

// ==================================================================== Special

pub struct Invert;
struct InvertProc;
impl Processor for InvertProc {
    fn set_params(&mut self, _: &[f32]) {}
    fn reset(&mut self) {}
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        for b in bufs.iter_mut() {
            for s in b.iter_mut() {
                *s = -*s;
            }
        }
    }
}
impl Effect for Invert {
    effect_meta!(Invert, "invert", "&Invert", Special);
    fn create(&self, _: &Ctx, _: &[f32]) -> Box<dyn Processor> {
        Box::new(InvertProc)
    }
}

pub struct Reverse;
impl Effect for Reverse {
    effect_meta!(Reverse, "reverse", "&Reverse", Special);
    fn render(&self) -> Render {
        Render::Offline
    }
    fn create(&self, _: &Ctx, _: &[f32]) -> Box<dyn Processor> {
        Box::new(NoOp)
    }
    fn offline(&self, input: &mut [Vec<f32>], params: &[f32], rate: f32) {
        // Never cancelled.
        let _ = self.offline_progress(input, params, rate, &Progress::none());
    }
    /// Swaps the two halves in blocks, reporting frames swapped.
    fn offline_progress(&self, input: &mut [Vec<f32>], _: &[f32], _: f32, progress: &Progress) -> Result<(), Cancelled> {
        progress.set_stage("Reversing");
        progress.set_done(0);
        progress.set_total(input.iter().map(|c| (c.len() / 2) as u64).sum());
        for c in input.iter_mut() {
            let half = c.len() / 2;
            let (a, rest) = c.split_at_mut(half);
            let skip = rest.len() - half;
            let b = &mut rest[skip..];
            // Frame i of `a` and frame half - 1 - i of `b` change places.
            let mut s = 0;
            while s < half {
                progress.check()?;
                let e = (s + OFFLINE_BLOCK).min(half);
                let (x, y) = (&mut a[s..e], &mut b[half - e..half - s]);
                x.swap_with_slice(y);
                x.reverse();
                y.reverse();
                progress.add_done((e - s) as u64);
                s = e;
            }
        }
        Ok(())
    }
}

/// Frames handled between progress checks by Reverse and Trim Silence.
pub(crate) const OFFLINE_BLOCK: usize = 1 << 16;

/// GoldWave's Trim Silence (Edit menu, Ctrl+Backspace): remove leading
/// and/or trailing silence from the selection (or the whole sound),
/// optionally keeping a little of it.
pub struct TrimSilence;
const TRIM_MODES: &[&str] = &["Leading silence", "Trailing silence", "Both"];
static TRIM_PARAMS: [ParamSpec; 3] = [
    ParamSpec::choice("mode", "Trim", TRIM_MODES, 2),
    ParamSpec::number("threshold", "Threshold", "dB", -90.0, 0.0, -40.0, 1.0, 1).limits(-150.0, 0.0),
    ParamSpec::number("keep", "Silence to keep", "s", 0.0, 5.0, 0.0, 0.1, 2).limits(0.0, 600.0),
];

/// The frames of `input` to keep after trimming. Scans in from each end,
/// adding the frames scanned to `progress` (at most the length in all).
fn trim_range(input: &[Vec<f32>], params: &[f32], rate: f32, progress: &Progress) -> Result<std::ops::Range<usize>, Cancelled> {
    let len = input.first().map_or(0, Vec::len);
    let mode = params[0].round().clamp(0.0, 2.0) as usize;
    let (leading, trailing) = (mode != 1, mode != 0);
    let threshold = db_to_gain(params[1].clamp(-150.0, 0.0));
    let keep = (params[2].clamp(0.0, 600.0) * rate.max(1.0)) as usize;
    // A frame is sound if any channel is above the threshold.
    let loud = |i: usize| input.iter().any(|c| c[i].abs() > threshold);
    let (mut first, mut at) = (None, 0);
    while at < len {
        progress.check()?;
        let end = (at + OFFLINE_BLOCK).min(len);
        first = (at..end).find(|&i| loud(i));
        if first.is_some() {
            break;
        }
        progress.add_done((end - at) as u64);
        at = end;
    }
    let Some(first) = first else {
        // Nothing above the threshold: that usually means the threshold is
        // set too high, so leave the audio alone rather than delete it all.
        return Ok(0..len);
    };
    let (mut last, mut at) = (first, len);
    while at > first {
        progress.check()?;
        let start = at.saturating_sub(OFFLINE_BLOCK).max(first);
        if let Some(i) = (start..at).rev().find(|&i| loud(i)) {
            last = i;
            break;
        }
        progress.add_done((at - start) as u64);
        at = start;
    }
    let start = if leading { first.saturating_sub(keep) } else { 0 };
    let end = if trailing { (last + 1 + keep).min(len) } else { len };
    Ok(start..end)
}

impl Effect for TrimSilence {
    effect_meta!(TrimSilence, "trim_silence", "Trim Si&lence...", Special);
    fn params(&self) -> &'static [ParamSpec] {
        &TRIM_PARAMS
    }
    fn render(&self) -> Render {
        Render::Offline
    }
    fn create(&self, _: &Ctx, _: &[f32]) -> Box<dyn Processor> {
        Box::new(NoOp)
    }
    fn offline(&self, input: &mut [Vec<f32>], params: &[f32], rate: f32) {
        // Never cancelled.
        let _ = self.offline_progress(input, params, rate, &Progress::none());
    }
    /// Progress counts frames scanned for sound, out of the length.
    fn offline_progress(&self, input: &mut [Vec<f32>], params: &[f32], rate: f32, progress: &Progress) -> Result<(), Cancelled> {
        progress.set_stage("Finding silence");
        progress.set_done(0);
        progress.set_total(input.first().map_or(0, Vec::len) as u64);
        let keep = trim_range(input, params, rate, progress)?;
        for c in input.iter_mut() {
            c.truncate(keep.end);
            c.drain(..keep.start);
        }
        progress.finish();
        Ok(())
    }
}

#[cfg(test)]
mod trim_tests {
    use super::*;

    /// 1 s silence, 1 s tone, 1 s silence at 1 kHz (stereo, tone only on the right).
    fn padded() -> Vec<Vec<f32>> {
        let mut l = vec![0.0f32; 3000];
        let mut r = vec![0.0f32; 3000];
        for i in 1000..2000 {
            r[i] = 0.5 * ((i as f32) * 0.3).sin();
            l[i] = 0.0;
        }
        // Faint noise in the "silence", below -40 dB.
        for (i, s) in l.iter_mut().enumerate() {
            if !(1000..2000).contains(&i) {
                *s = if i % 2 == 0 { 0.001 } else { -0.001 };
            }
        }
        vec![l, r]
    }

    fn trimmed(mode: f32, threshold: f32, keep: f32) -> Vec<Vec<f32>> {
        let mut x = padded();
        TrimSilence.offline(&mut x, &[mode, threshold, keep], 1000.0);
        x
    }

    #[test]
    fn trims_both_ends_by_default() {
        let x = trimmed(2.0, -40.0, 0.0);
        let len = x[0].len();
        // Loud from about frame 1001 to 1999 (sin(0) at 1000 is silent).
        assert!((997..=1000).contains(&len), "{len}");
        assert_eq!(x[0].len(), x[1].len());
        assert!(x[1][0].abs() > 0.0 || x[1][1].abs() > 0.01);
    }

    #[test]
    fn leading_or_trailing_only_and_keep() {
        let lead = trimmed(0.0, -40.0, 0.0);
        assert!((1997..=2000).contains(&lead[0].len()), "{}", lead[0].len());
        let trail = trimmed(1.0, -40.0, 0.0);
        assert!((1998..=2001).contains(&trail[0].len()), "{}", trail[0].len());
        // Keep 0.1 s (100 frames) at each end.
        let kept = trimmed(2.0, -40.0, 0.1);
        assert!((1197..=1200).contains(&kept[0].len()), "{}", kept[0].len());
    }

    #[test]
    fn threshold_counts_noise_as_sound_when_low() {
        // At -80 dB the ±0.001 noise (-60 dB) counts as sound: nothing trimmed.
        let x = trimmed(2.0, -80.0, 0.0);
        assert_eq!(x[0].len(), 3000);
    }

    #[test]
    fn nothing_above_threshold_leaves_audio_alone() {
        let mut x = vec![vec![0.0f32; 500]; 2];
        TrimSilence.offline(&mut x, &[2.0, -40.0, 0.1], 1000.0);
        assert_eq!(x[0].len(), 500);
        // A 0 dB threshold with a -6 dB tone: nothing counts as sound.
        let mut y = padded();
        TrimSilence.offline(&mut y, &[2.0, 0.0, 0.0], 1000.0);
        assert_eq!(y[0].len(), 3000);
    }
}
