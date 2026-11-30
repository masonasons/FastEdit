//! FastPlay's basic effects: echo, equalizer, compressor, normalizer (here
//! "Auto Gain"), center cancel ("Reduce Vocals") and stereo width.
//!
//! Ported from FastPlay's `src/audio/basic_effects.h`, `src/center_cancel.cpp`
//! and the glue in `src/effect_chain.cpp`, keeping its algorithms, constants,
//! parameter ranges and defaults. What changed for FastEdit:
//!
//! * Planar buffers with any channel count. Channels 0 and 1 are the stereo
//!   pair; stereo-only processing passes mono (and channels past the pair)
//!   through as described on each effect.
//! * No locks or allocation on the audio thread: every buffer is sized in
//!   `create` for the largest parameter values, and parameter changes are
//!   smoothed so live preview does not click.
//! * Latency. The normalizer's lookahead and the center canceller's FFT delay
//!   their output, exactly as in FastPlay. Each of those processors reports
//!   its delay with an inherent `latency()` (and the effects with
//!   [`AutoGain::latency`] / [`ReduceVocals::latency`]); [`process_aligned`]
//!   runs a processor over a whole buffer with the delay primed and removed,
//!   so the result lines up with the input. The `Processor` trait has no
//!   latency hook yet, so the renderer has to do this compensation for the
//!   result of an in-place render to be time-aligned.

use std::f64::consts::PI;

use crate::{Category, Ctx, Effect, ParamSpec, Processor, Render, db_to_gain};

macro_rules! meta {
    ($id:literal, $name:literal, $cat:ident) => {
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

/// One-pole parameter smoother (about 10 ms) that settles exactly on its
/// target, so a parameter at rest gives exactly the FastPlay result.
#[derive(Clone, Copy)]
struct Smooth {
    cur: f32,
    target: f32,
    k: f32,
}

impl Smooth {
    fn new(v: f32, rate: f32) -> Self {
        Self { cur: v, target: v, k: 1.0 - (-1.0 / (0.01 * rate.max(1.0))).exp() }
    }
    fn set(&mut self, v: f32) {
        self.target = v;
    }
    fn snap(&mut self) {
        self.cur = self.target;
    }
    fn settled(&self) -> bool {
        self.cur == self.target
    }
    #[inline]
    fn next(&mut self) -> f32 {
        let d = self.target - self.cur;
        if d.abs() <= 1e-6 * (1.0 + self.target.abs()) {
            self.cur = self.target;
        } else {
            self.cur += d * self.k;
        }
        self.cur
    }
}

#[inline]
fn flush(x: f32) -> f32 {
    if x.abs() < 1e-20 { 0.0 } else { x }
}

/// Run `proc` over the whole of `chans` with its `latency` (in frames)
/// compensated: the input is followed by `latency` frames of silence and the
/// first `latency` frames of output are dropped, so the result is the same
/// length as the input and lines up with it. Allocates; for offline use.
#[cfg(test)]
pub fn process_aligned(proc: &mut dyn Processor, latency: usize, chans: &mut [Vec<f32>]) {
    const BLOCK: usize = 4096;
    let len = chans.first().map_or(0, Vec::len);
    let total = len + latency;
    let mut work: Vec<Vec<f32>> = chans
        .iter()
        .map(|c| {
            let mut v = c.clone();
            v.resize(total, 0.0);
            v
        })
        .collect();
    let mut pos = 0;
    while pos < total {
        let n = BLOCK.min(total - pos);
        let mut bufs: Vec<&mut [f32]> = work.iter_mut().map(|v| &mut v[pos..pos + n]).collect();
        proc.process(pos as u64, &mut bufs);
        pos += n;
    }
    for (c, w) in chans.iter_mut().zip(&work) {
        c.copy_from_slice(&w[latency..]);
    }
}

// ======================================================================= Echo

/// FastPlay's echo: a delay with feedback where, in stereo, each side's echo
/// feeds back into the other so the repeats bounce left and right. FastPlay
/// always runs it with `stereo` on; here it's a checkbox (on by default).
/// The mix sets wet to mix and dry to 1 - mix. Mono, and channels past the
/// stereo pair, get a plain echo.
pub struct Echo;
const ECHO_MAX_MS: f32 = 2000.0;
/// Hard limit of the delay; the lines are sized for it.
const ECHO_LIMIT_MS: f32 = 20000.0;
/// Feedback hard limit (%). Past 100% the repeats grow until [`echo_guard`]
/// holds them.
const ECHO_FB_LIMIT: f32 = 110.0;
static ECHO_PARAMS: [ParamSpec; 5] = [
    ParamSpec::number("delay", "Delay", "ms", 10.0, ECHO_MAX_MS, 300.0, 10.0, 0).limits(1.0, ECHO_LIMIT_MS),
    ParamSpec::number("feedback", "Feedback", "%", 0.0, 90.0, 40.0, 5.0, 0).limits(-ECHO_FB_LIMIT, ECHO_FB_LIMIT),
    ParamSpec::number("mix", "Wet/dry mix", "%", 0.0, 100.0, 30.0, 5.0, 0),
    ParamSpec::toggle("stereo", "Stereo: repeats bounce between left and right", true),
    ParamSpec::number("width", "Stereo width", "%", 0.0, 100.0, 100.0, 5.0, 0).limits(0.0, 200.0),
];

/// Keeps the echo's feedback loop bounded at 100% feedback and beyond.
/// Leaves |x| <= 10 alone, which is everything the lines can hold at the
/// normal settings (feedback up to 90%) with input within full scale, then
/// bends smoothly towards 20.
#[inline]
fn echo_guard(x: f32) -> f32 {
    const KNEE: f32 = 10.0;
    let a = x.abs();
    if a <= KNEE { x } else { (KNEE + KNEE * ((a - KNEE) / KNEE).tanh()).copysign(x) }
}

struct EchoProc {
    rate: f32,
    /// Longest delay the lines hold, in frames.
    max_delay: f32,
    lines: Vec<Vec<f32>>,
    w: usize,
    delay: Smooth,
    feedback: Smooth,
    wet: Smooth,
    /// 1 = each side feeds back into the other (stereo), 0 = into itself.
    /// Smoothed so toggling during preview doesn't click.
    cross: Smooth,
    /// How far apart the bouncing repeats are panned: 1 = hard left/right,
    /// 0 = all in the centre.
    width: Smooth,
}

impl EchoProc {
    /// FastPlay's delay in whole frames: max(1, delay seconds * rate).
    fn delay_frames(&self, ms: f32) -> f32 {
        (ms.clamp(1.0, ECHO_LIMIT_MS) * 0.001 * self.rate).floor().clamp(1.0, self.max_delay)
    }
}

impl Processor for EchoProc {
    fn set_params(&mut self, p: &[f32]) {
        self.delay.set(self.delay_frames(p[0]));
        self.feedback.set((p[1] / 100.0).clamp(-ECHO_FB_LIMIT / 100.0, ECHO_FB_LIMIT / 100.0));
        self.wet.set((p[2] / 100.0).clamp(0.0, 1.0));
        self.cross.set(if p.get(3).copied().unwrap_or(1.0) >= 0.5 { 1.0 } else { 0.0 });
        self.width.set((p.get(4).copied().unwrap_or(100.0) / 100.0).clamp(0.0, 2.0));
    }
    fn reset(&mut self) {
        for l in self.lines.iter_mut() {
            l.fill(0.0);
        }
        self.w = 0;
        self.delay.snap();
        self.feedback.snap();
        self.wet.snap();
        self.cross.snap();
        self.width.snap();
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let nch = bufs.len().min(self.lines.len());
        if nch == 0 {
            return;
        }
        let len = self.lines[0].len();
        let n = bufs[0].len();
        for i in 0..n {
            let d = self.delay.next();
            let fb = self.feedback.next();
            let wet = self.wet.next();
            let dry = 1.0 - wet;
            let cross = self.cross.next();
            let width = self.width.next();
            // The delay only moves while it is being smoothed to a new
            // setting; at rest it is whole frames, as in FastPlay.
            let di = d as usize;
            let fr = d - di as f32;
            let r0 = (self.w + len - di) % len;
            let r1 = if r0 == 0 { len - 1 } else { r0 - 1 };
            let tap = |line: &[f32]| line[r0] + (line[r1] - line[r0]) * fr;
            let mut first = 0;
            if nch >= 2 {
                let (dl, dr) = (tap(&self.lines[0][..]), tap(&self.lines[1][..]));
                let (l, r) = (bufs[0][i], bufs[1][i]);
                // Width spreads the ping-pong repeats: each side hears its own
                // line plus some of the other's. Only in stereo mode, so the
                // plain per-side echo is untouched when Stereo is off.
                let spread = 1.0 - (1.0 - width) * cross;
                let (own, other) = ((1.0 + spread) * 0.5, (1.0 - spread) * 0.5);
                let (el, er) = (dl * own + dr * other, dr * own + dl * other);
                bufs[0][i] = l * dry + el * wet;
                bufs[1][i] = r * dry + er * wet;
                // Stereo (ping-pong): both sides' input enters the left line
                // only, and each line feeds the other, so the repeats
                // alternate left, right, left... even for centred sound.
                // Off: each side echoes on its own.
                let in_l = l + ((l + r) * 0.5 - l) * cross;
                let in_r = r * (1.0 - cross);
                let (fb_l, fb_r) = (dl + (dr - dl) * cross, dr + (dl - dr) * cross);
                self.lines[0][self.w] = flush(echo_guard(in_l + fb * fb_l));
                self.lines[1][self.w] = flush(echo_guard(in_r + fb * fb_r));
                first = 2;
            }
            for ch in first..nch {
                let line = &mut self.lines[ch];
                let e = tap(&line[..]);
                let x = bufs[ch][i];
                bufs[ch][i] = x * dry + e * wet;
                line[self.w] = flush(echo_guard(x + fb * e));
            }
            self.w = (self.w + 1) % len;
        }
    }
}

impl Effect for Echo {
    meta!("echo", "&Echo...", Delay);
    fn params(&self) -> &'static [ParamSpec] {
        &ECHO_PARAMS
    }
    fn render(&self) -> Render {
        // At 90% feedback and 2 s the repeats take minutes to reach silence,
        // and from 100% they never do; the renderer trims the tail once it
        // has gone quiet.
        Render::Tail(60.0)
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let max_delay = (ECHO_LIMIT_MS * 0.001 * ctx.rate).floor().max(1.0);
        let len = max_delay as usize + 2;
        let mut e = EchoProc {
            rate: ctx.rate,
            max_delay,
            lines: (0..ctx.channels.max(1)).map(|_| vec![0.0; len]).collect(),
            w: 0,
            delay: Smooth::new(1.0, ctx.rate),
            feedback: Smooth::new(0.0, ctx.rate),
            wet: Smooth::new(0.0, ctx.rate),
            cross: Smooth::new(1.0, ctx.rate),
            width: Smooth::new(1.0, ctx.rate),
        };
        e.set_params(p);
        e.reset();
        Box::new(e)
    }
}

// ================================================================== Equalizer

/// FastPlay's equalizer: a preamp, then three RBJ peaking bands (bass, mid,
/// treble), each 2.5 octaves wide. FastPlay's band frequencies are fixed in
/// the dialog (50 Hz, 1 kHz, 12 kHz) and adjustable in its INI's [Advanced]
/// section within the ranges used here.
pub struct Equalizer;
const EQ_BANDWIDTH: f64 = 2.5;
static EQ_PARAMS: [ParamSpec; 7] = [
    ParamSpec::number("preamp", "Preamp", "dB", -15.0, 0.0, 0.0, 1.0, 0).limits(-48.0, 24.0),
    ParamSpec::number("bass", "Bass", "dB", -15.0, 15.0, 0.0, 1.0, 0).limits(-48.0, 30.0),
    ParamSpec::number("mid", "Mid", "dB", -15.0, 15.0, 0.0, 1.0, 0).limits(-48.0, 30.0),
    ParamSpec::number("treble", "Treble", "dB", -15.0, 15.0, 0.0, 1.0, 0).limits(-48.0, 30.0),
    // Any band may go anywhere; `peaking` keeps it below Nyquist.
    ParamSpec::number("bass_freq", "Bass frequency", "Hz", 20.0, 500.0, 50.0, 5.0, 0).limits(1.0, 96000.0),
    ParamSpec::number("mid_freq", "Mid frequency", "Hz", 200.0, 5000.0, 1000.0, 50.0, 0).limits(1.0, 96000.0),
    ParamSpec::number("treble_freq", "Treble frequency", "Hz", 2000.0, 20000.0, 12000.0, 500.0, 0).limits(1.0, 96000.0),
];

/// FastPlay's `PeakingEq::Design`: [b0, b1, b2, a1, a2], `bw` in octaves.
fn peaking(rate: f64, center: f64, bw: f64, gain_db: f64) -> [f64; 5] {
    // FastPlay's floor was 10 Hz; no normal setting goes below 20.
    let f0 = center.clamp(1.0, rate * 0.45);
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * PI * f0 / rate;
    let (sw, cw) = (w0.sin(), w0.cos());
    let alpha = sw * ((2f64.ln() / 2.0) * bw.max(0.05) * w0 / sw).sinh();
    let a0 = 1.0 + alpha / a;
    [(1.0 + alpha * a) / a0, -2.0 * cw / a0, (1.0 - alpha * a) / a0, -2.0 * cw / a0, (1.0 - alpha / a) / a0]
}

struct Band {
    center: Smooth,
    gain: Smooth,
    c: [f64; 5],
    /// Transposed direct form II state, per channel.
    z: Vec<[f64; 2]>,
    tick: u32,
}

impl Band {
    fn process(&mut self, rate: f64, bufs: &mut [&mut [f32]]) {
        let nch = bufs.len().min(self.z.len());
        let moving = !(self.gain.settled() && self.center.settled());
        if !moving && self.gain.target == 0.0 && self.z.iter().all(|z| z[0] == 0.0 && z[1] == 0.0) {
            return; // flat and settled: nothing to do
        }
        let n = bufs.first().map_or(0, |b| b.len());
        for i in 0..n {
            if !(self.gain.settled() && self.center.settled()) {
                let g = self.gain.next();
                let f = self.center.next();
                // Redesign every 16 frames while a setting glides.
                self.tick = (self.tick + 1) & 15;
                if self.tick == 1 || (self.gain.settled() && self.center.settled()) {
                    self.c = peaking(rate, f as f64, EQ_BANDWIDTH, g as f64);
                }
            }
            let [b0, b1, b2, a1, a2] = self.c;
            for (b, z) in bufs[..nch].iter_mut().zip(self.z.iter_mut()) {
                let x = b[i] as f64;
                let y = b0 * x + z[0];
                z[0] = b1 * x - a1 * y + z[1];
                z[1] = b2 * x - a2 * y;
                b[i] = y as f32;
            }
        }
        for z in self.z.iter_mut().flatten() {
            if z.abs() < 1e-20 {
                *z = 0.0;
            }
        }
    }
}

struct EqProc {
    rate: f64,
    preamp: Smooth,
    bands: [Band; 3],
}

impl Processor for EqProc {
    fn set_params(&mut self, p: &[f32]) {
        self.preamp.set(db_to_gain(p[0]));
        for (k, band) in self.bands.iter_mut().enumerate() {
            band.gain.set(p[1 + k]);
            band.center.set(p[4 + k]);
        }
    }
    fn reset(&mut self) {
        self.preamp.snap();
        for band in self.bands.iter_mut() {
            band.gain.snap();
            band.center.snap();
            band.c = peaking(self.rate, band.center.cur as f64, EQ_BANDWIDTH, band.gain.cur as f64);
            band.z.fill([0.0; 2]);
        }
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs.first().map_or(0, |b| b.len());
        if !(self.preamp.settled() && self.preamp.cur == 1.0) {
            for i in 0..n {
                let g = self.preamp.next();
                for b in bufs.iter_mut() {
                    b[i] *= g;
                }
            }
        }
        for band in self.bands.iter_mut() {
            band.process(self.rate, bufs);
        }
    }
}

impl Effect for Equalizer {
    meta!("equalizer", "&Equalizer...", Filter);
    fn params(&self) -> &'static [ParamSpec] {
        &EQ_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let band = || Band {
            center: Smooth::new(1000.0, ctx.rate),
            gain: Smooth::new(0.0, ctx.rate),
            c: [1.0, 0.0, 0.0, 0.0, 0.0],
            z: vec![[0.0; 2]; ctx.channels.max(1)],
            tick: 0,
        };
        let mut e = EqProc { rate: ctx.rate as f64, preamp: Smooth::new(1.0, ctx.rate), bands: [band(), band(), band()] };
        e.set_params(p);
        e.reset();
        Box::new(e)
    }
}

// ================================================================= Compressor

/// FastPlay's feed-forward compressor: every channel is reduced together by
/// the loudest one, with the gain reduction (in dB) smoothed by attack and
/// release.
pub struct Compressor;
static COMP_PARAMS: [ParamSpec; 5] = [
    ParamSpec::number("threshold", "Threshold", "dB", -60.0, 0.0, -20.0, 3.0, 0).limits(-120.0, 0.0),
    ParamSpec::number("ratio", "Ratio", "to 1", 1.0, 20.0, 4.0, 1.0, 1).limits(1.0, 100.0),
    ParamSpec::number("attack", "Attack", "ms", 0.01, 500.0, 20.0, 10.0, 2).limits(0.01, 5000.0),
    ParamSpec::number("release", "Release", "ms", 10.0, 2000.0, 200.0, 50.0, 0).limits(1.0, 20000.0),
    ParamSpec::number("gain", "Output gain", "dB", -20.0, 20.0, 0.0, 1.0, 0).limits(-60.0, 40.0),
];

struct CompProc {
    rate: f32,
    threshold: f32,
    slope: f32,
    attack: f32,
    release: f32,
    makeup: Smooth,
    /// Smoothed gain reduction in dB.
    reduction: f32,
}

impl Processor for CompProc {
    fn set_params(&mut self, p: &[f32]) {
        self.threshold = p[0];
        self.slope = 1.0 - 1.0 / p[1].max(1.0);
        self.attack = (-1.0 / (p[2].max(0.01) * 0.001 * self.rate)).exp();
        self.release = (-1.0 / (p[3].max(1.0) * 0.001 * self.rate)).exp();
        self.makeup.set(db_to_gain(p[4]));
    }
    fn reset(&mut self) {
        self.reduction = 0.0;
        self.makeup.snap();
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs.first().map_or(0, |b| b.len());
        for i in 0..n {
            let peak = bufs.iter().fold(0.0f32, |m, b| m.max(b[i].abs()));
            let level_db = if peak > 1e-6 { 20.0 * peak.log10() } else { -120.0 };
            let over = level_db - self.threshold;
            let reduction = if over > 0.0 { over * self.slope } else { 0.0 };
            let coeff = if reduction > self.reduction { self.attack } else { self.release };
            self.reduction = reduction + coeff * (self.reduction - reduction);
            let gain = 10f32.powf(-self.reduction / 20.0) * self.makeup.next();
            for b in bufs.iter_mut() {
                b[i] *= gain;
            }
        }
    }
}

impl Effect for Compressor {
    meta!("compressor", "&Compressor...", Dynamics);
    fn params(&self) -> &'static [ParamSpec] {
        &COMP_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let mut c = CompProc {
            rate: ctx.rate,
            threshold: 0.0,
            slope: 0.0,
            attack: 0.0,
            release: 0.0,
            makeup: Smooth::new(1.0, ctx.rate),
            reduction: 0.0,
        };
        c.set_params(p);
        c.reset();
        Box::new(c)
    }
}

// ================================================================== Auto Gain

/// FastPlay's normalizer: the gain for each frame comes from the loudest
/// sample in the lookahead window ahead of it, brought to the target level.
/// It comes down at once (four time constants inside the window), goes back
/// up at the release rate, never turns up by more than the maximum boost,
/// and holds through silence. All channels share one gain.
///
/// Latency: the lookahead delays the output by `lookahead ms * rate` frames,
/// as in FastPlay. See [`AutoGain::latency`] and [`process_aligned`].
pub struct AutoGain;
const NORM_MAX_LOOK_MS: f32 = 200.0;
/// Hard limit of the lookahead; the buffers are sized for it.
const NORM_LIMIT_LOOK_MS: f32 = 1000.0;
static NORM_PARAMS: [ParamSpec; 4] = [
    ParamSpec::number("target", "Target level", "dB", -40.0, 0.0, -3.0, 1.0, 0).limits(-120.0, 0.0),
    ParamSpec::number("lookahead", "Lookahead", "ms", 0.0, NORM_MAX_LOOK_MS, 50.0, 10.0, 0).limits(0.0, NORM_LIMIT_LOOK_MS),
    ParamSpec::number("max_gain", "Maximum boost", "dB", 0.0, 40.0, 20.0, 1.0, 0).limits(0.0, 60.0),
    ParamSpec::number("release", "Release", "ms", 50.0, 5000.0, 1000.0, 50.0, 0).limits(1.0, 30000.0),
];

fn norm_look(rate: f64, ms: f32) -> usize {
    (rate * ms.clamp(0.0, NORM_LIMIT_LOOK_MS) as f64 / 1000.0) as usize
}

fn coefficient(ms: f64, rate: f64) -> f64 {
    if ms <= 0.0 || rate <= 0.0 { 0.0 } else { (-1.0 / (ms * 0.001 * rate)).exp() }
}

struct NormProc {
    rate: f64,
    target: f64,
    max_gain: f64,
    attack: f64,
    release: f64,
    gain: f64,
    /// Lookahead in frames (also the delay).
    look: usize,
    max_look: usize,
    pos: usize,
    /// The sound, delayed by the lookahead: per channel, `look + 1` used.
    delay: Vec<Vec<f32>>,
    /// The falling peaks in the window (a monotonic queue), `look + 2` used.
    peaks: Vec<f32>,
    at: Vec<u64>,
    span: usize,
    head: usize,
    tail: usize,
    n: u64,
}

impl NormProc {
    /// Start the window empty at the current lookahead.
    fn clear_window(&mut self) {
        for d in self.delay.iter_mut() {
            d[..=self.look].fill(0.0);
        }
        self.span = self.look + 2;
        self.peaks[..self.span].fill(0.0);
        self.at[..self.span].fill(0);
        self.head = 0;
        self.tail = 0;
        self.pos = 0;
        self.n = 0;
    }
}

impl Processor for NormProc {
    fn latency(&self) -> usize {
        self.look
    }
    fn set_params(&mut self, p: &[f32]) {
        let [target, ms, boost, release] = [0, 1, 2, 3].map(|i| NORM_PARAMS[i].clamp(p[i]));
        self.target = 10f64.powf(target as f64 / 20.0);
        self.max_gain = 10f64.powf(boost as f64 / 20.0);
        self.release = coefficient(release as f64, self.rate);
        self.attack = coefficient(ms as f64 / 4.0, self.rate);
        let look = norm_look(self.rate, ms).min(self.max_look);
        if look != self.look {
            // As in FastPlay a new lookahead starts the window again, but the
            // gain carries on rather than jumping back to unity.
            self.look = look;
            self.clear_window();
        }
    }
    fn reset(&mut self) {
        self.gain = 1.0;
        self.clear_window();
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        let nch = bufs.len().min(self.delay.len());
        let n = bufs.first().map_or(0, |b| b.len());
        let slots = self.look + 1;
        for i in 0..n {
            // In at the front of the delay, the oldest out
            let mut level = 0.0f32;
            for (b, d) in bufs[..nch].iter().zip(self.delay.iter_mut()) {
                d[self.pos] = b[i];
                level = level.max(b[i].abs());
            }
            self.pos = (self.pos + 1) % slots;

            // The loudest over the window ahead: anything this sample beats
            // leaves the window first, so it can never be the loudest again
            while self.head != self.tail {
                let back = (self.tail + self.span - 1) % self.span;
                if self.peaks[back] > level {
                    break;
                }
                self.tail = back;
            }
            self.peaks[self.tail] = level;
            self.at[self.tail] = self.n;
            self.tail = (self.tail + 1) % self.span;
            while self.at[self.head] + (self.look as u64) < self.n {
                self.head = (self.head + 1) % self.span;
            }
            let peak = self.peaks[self.head] as f64;
            self.n += 1;

            let mut target = self.gain; // silence: hold
            if peak > 1e-9 {
                target = (self.target / peak).clamp(0.0, self.max_gain);
            }
            let coeff = if target < self.gain { self.attack } else { self.release };
            self.gain = target + (self.gain - target) * coeff;
            for (b, d) in bufs[..nch].iter_mut().zip(self.delay.iter()) {
                b[i] = (d[self.pos] as f64 * self.gain) as f32;
            }
        }
    }
}

#[cfg(test)]
impl AutoGain {
    /// Frames the processor's output lags its input for these settings.
    pub fn latency(&self, ctx: &Ctx, params: &[f32]) -> usize {
        norm_look(ctx.rate as f64, params[1])
    }
}

impl Effect for AutoGain {
    meta!("auto_gain", "&Auto Gain...", Volume);
    fn params(&self) -> &'static [ParamSpec] {
        &NORM_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let rate = ctx.rate as f64;
        let max_look = norm_look(rate, NORM_LIMIT_LOOK_MS);
        let mut g = NormProc {
            rate,
            target: 1.0,
            max_gain: 1.0,
            attack: 0.0,
            release: 0.0,
            gain: 1.0,
            look: 0,
            max_look,
            pos: 0,
            delay: (0..ctx.channels.max(1)).map(|_| vec![0.0; max_look + 1]).collect(),
            peaks: vec![0.0; max_look + 2],
            at: vec![0; max_look + 2],
            span: 2,
            head: 0,
            tail: 0,
            n: 0,
        };
        g.set_params(p);
        g.reset();
        Box::new(g)
    }
}

// ============================================================== Reduce Vocals

/// FastPlay's center canceller. Positive amounts remove the center (vocals):
/// in a 4096-point STFT with 75% overlap and Hann windows, each bin's mid is
/// turned down by how "central" the bin is (mid/side magnitude blended 70/30
/// with the L/R phase agreement). Negative amounts isolate the center by
/// turning the side down. Zero leaves the sound alone.
///
/// FastPlay ran negative amounts in the time domain and positive ones through
/// the FFT, so its delay jumped as the amount crossed zero; here every amount
/// goes through the FFT (FastPlay's own frequency-domain extract branch,
/// which is the same linear operation), so the delay is constant: 4095
/// frames for stereo. Mono passes through unchanged with no delay; channels
/// past the stereo pair are delayed to stay in step.
pub struct ReduceVocals;
const CC_FFT: usize = 4096;
const CC_HOP: usize = CC_FFT / 4;
static CC_PARAMS: [ParamSpec; 1] =
    [ParamSpec::number("amount", "Vocal removal (negative isolates vocals)", "%", -100.0, 100.0, 0.0, 10.0, 0)];

#[derive(Clone, Copy, Default)]
struct Cx {
    re: f32,
    im: f32,
}

impl Cx {
    fn add(self, o: Cx) -> Cx {
        Cx { re: self.re + o.re, im: self.im + o.im }
    }
    fn sub(self, o: Cx) -> Cx {
        Cx { re: self.re - o.re, im: self.im - o.im }
    }
    fn mul(self, o: Cx) -> Cx {
        Cx { re: self.re * o.re - self.im * o.im, im: self.re * o.im + self.im * o.re }
    }
    fn scale(self, s: f32) -> Cx {
        Cx { re: self.re * s, im: self.im * s }
    }
    fn conj(self) -> Cx {
        Cx { re: self.re, im: -self.im }
    }
    fn abs(self) -> f32 {
        self.re.hypot(self.im)
    }
    fn arg(self) -> f32 {
        self.im.atan2(self.re)
    }
}

/// FastPlay's iterative radix-2 FFT, with a precomputed twiddle table
/// (`tw[k] = e^(-2 pi i k / n)` for k < n/2) instead of a running product.
fn fft(data: &mut [Cx], tw: &[Cx], inverse: bool) {
    let n = data.len();
    let mut j = 0;
    for i in 0..n - 1 {
        if i < j {
            data.swap(i, j);
        }
        let mut k = n / 2;
        while k <= j {
            j -= k;
            k /= 2;
        }
        j += k;
    }
    let mut len = 2;
    while len <= n {
        let half = len / 2;
        let step = n / len;
        for start in (0..n).step_by(len) {
            for jj in 0..half {
                let w = if inverse { tw[jj * step].conj() } else { tw[jj * step] };
                let u = data[start + jj];
                let t = w.mul(data[start + jj + half]);
                data[start + jj] = u.add(t);
                data[start + jj + half] = u.sub(t);
            }
        }
        len *= 2;
    }
    if inverse {
        let s = 1.0 / n as f32;
        for d in data.iter_mut() {
            *d = d.scale(s);
        }
    }
}

struct CenterProc {
    stereo: bool,
    amount: f32,
    window: Vec<f32>,
    tw: Vec<Cx>,
    /// Overlap-add normalisation.
    scale: f32,
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    in_pos: usize,
    acc_l: Vec<f32>,
    acc_r: Vec<f32>,
    out_l: Vec<f32>,
    out_r: Vec<f32>,
    out_pos: usize,
    fft_l: Vec<Cx>,
    fft_r: Vec<Cx>,
    /// Delay lines (`CC_FFT - 1` long) for channels past the stereo pair.
    extra: Vec<Vec<f32>>,
    extra_pos: usize,
}

impl CenterProc {
    /// FastPlay's `ProcessFrame`, then the next hop of finished output.
    fn frame(&mut self) {
        for i in 0..CC_FFT {
            self.fft_l[i] = Cx { re: self.in_l[i] * self.window[i], im: 0.0 };
            self.fft_r[i] = Cx { re: self.in_r[i] * self.window[i], im: 0.0 };
        }
        fft(&mut self.fft_l, &self.tw, false);
        fft(&mut self.fft_r, &self.tw, false);

        let amount = self.amount;
        let cancel = amount > 0.0;
        let strength = amount.abs();
        for i in 0..=CC_FFT / 2 {
            let (l, r) = (self.fft_l[i], self.fft_r[i]);
            let mid = l.add(r).scale(0.5);
            let side = l.sub(r).scale(0.5);
            let (mag_mid, mag_side) = (mid.abs(), side.abs());
            if mag_mid + mag_side < 1e-10 {
                continue; // silent bin
            }
            // How central the bin is: mid against side, and L/R phase agreement
            let mut centerness = mag_mid / (mag_mid + mag_side + 1e-10);
            let mut phase_diff = l.arg() - r.arg();
            while phase_diff > std::f32::consts::PI {
                phase_diff -= 2.0 * std::f32::consts::PI;
            }
            while phase_diff < -std::f32::consts::PI {
                phase_diff += 2.0 * std::f32::consts::PI;
            }
            let correlation = phase_diff.cos() * 0.5 + 0.5;
            centerness = centerness * 0.7 + correlation * 0.3;

            let (new_l, new_r) = if cancel {
                let mid_gain = (1.0 - centerness * strength).max(0.0);
                let m = mid.scale(mid_gain);
                (m.add(side), m.sub(side))
            } else {
                let side_gain = (1.0 - strength).max(0.0);
                let s = side.scale(side_gain);
                (mid.add(s), mid.sub(s))
            };
            self.fft_l[i] = new_l;
            self.fft_r[i] = new_r;
            if i > 0 && i < CC_FFT / 2 {
                self.fft_l[CC_FFT - i] = new_l.conj();
                self.fft_r[CC_FFT - i] = new_r.conj();
            }
        }

        fft(&mut self.fft_l, &self.tw, true);
        fft(&mut self.fft_r, &self.tw, true);
        for i in 0..CC_FFT {
            let w = self.window[i] * self.scale;
            self.acc_l[i] += self.fft_l[i].re * w;
            self.acc_r[i] += self.fft_r[i].re * w;
        }

        // The first hop is complete: out it goes, and everything moves along
        self.out_l.copy_from_slice(&self.acc_l[..CC_HOP]);
        self.out_r.copy_from_slice(&self.acc_r[..CC_HOP]);
        self.out_pos = 0;
        for acc in [&mut self.acc_l, &mut self.acc_r] {
            acc.copy_within(CC_HOP.., 0);
            acc[CC_FFT - CC_HOP..].fill(0.0);
        }
        for inp in [&mut self.in_l, &mut self.in_r] {
            inp.copy_within(CC_HOP.., 0);
        }
        self.in_pos = CC_FFT - CC_HOP;
    }
}

impl Processor for CenterProc {
    fn latency(&self) -> usize {
        if self.stereo { CC_FFT - 1 } else { 0 }
    }
    fn set_params(&mut self, p: &[f32]) {
        // Taken up at each frame; the overlapping windows crossfade it.
        self.amount = (p[0] / 100.0).clamp(-1.0, 1.0);
    }
    fn reset(&mut self) {
        // As if silence had been playing, so the first frames are complete
        self.in_l.fill(0.0);
        self.in_r.fill(0.0);
        self.acc_l.fill(0.0);
        self.acc_r.fill(0.0);
        self.out_l.fill(0.0);
        self.out_r.fill(0.0);
        self.in_pos = CC_FFT - CC_HOP;
        self.out_pos = 0;
        for e in self.extra.iter_mut() {
            e.fill(0.0);
        }
        self.extra_pos = 0;
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        if !self.stereo || bufs.len() < 2 {
            return; // mono: nothing to cancel
        }
        let n = bufs[0].len();
        let elen = CC_FFT - 1;
        for i in 0..n {
            self.in_l[self.in_pos] = bufs[0][i];
            self.in_r[self.in_pos] = bufs[1][i];
            self.in_pos += 1;
            if self.in_pos == CC_FFT {
                self.frame();
            }
            bufs[0][i] = self.out_l[self.out_pos];
            bufs[1][i] = self.out_r[self.out_pos];
            self.out_pos += 1;
            for (b, e) in bufs[2..].iter_mut().zip(self.extra.iter_mut()) {
                let y = e[self.extra_pos];
                e[self.extra_pos] = b[i];
                b[i] = y;
            }
            self.extra_pos = (self.extra_pos + 1) % elen;
        }
    }
}

#[cfg(test)]
impl ReduceVocals {
    /// Frames the processor's output lags its input.
    pub fn latency(&self, ctx: &Ctx) -> usize {
        if ctx.channels >= 2 { CC_FFT - 1 } else { 0 }
    }
}

impl Effect for ReduceVocals {
    meta!("reduce_vocals", "&Reduce Vocals...", Channel);
    fn params(&self) -> &'static [ParamSpec] {
        &CC_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let stereo = ctx.channels >= 2;
        // Only a stereo canceller needs its FFT buffers.
        let size = if stereo { CC_FFT } else { 0 };
        let window: Vec<f32> =
            (0..size).map(|i| (0.5 * (1.0 - (2.0 * PI * i as f64 / (CC_FFT - 1) as f64).cos())) as f32).collect();
        // FastPlay normalised by 1 / (fft / hop * 0.5), which leaves the
        // squared Hann overlap-add at 0.75; this brings it to unity.
        let sum_sq: f64 = window.iter().map(|&w| (w as f64) * (w as f64)).sum();
        let scale = if sum_sq > 0.0 { (CC_HOP as f64 / sum_sq) as f32 } else { 1.0 };
        let tw = (0..size / 2)
            .map(|k| {
                let a = -2.0 * PI * k as f64 / CC_FFT as f64;
                Cx { re: a.cos() as f32, im: a.sin() as f32 }
            })
            .collect();
        let hop = if stereo { CC_HOP } else { 0 };
        let extra = if stereo { ctx.channels - 2 } else { 0 };
        let mut c = CenterProc {
            stereo,
            amount: 0.0,
            window,
            tw,
            scale,
            in_l: vec![0.0; size],
            in_r: vec![0.0; size],
            in_pos: 0,
            acc_l: vec![0.0; size],
            acc_r: vec![0.0; size],
            out_l: vec![0.0; hop],
            out_r: vec![0.0; hop],
            out_pos: 0,
            fft_l: vec![Cx::default(); size],
            fft_r: vec![Cx::default(); size],
            extra: (0..extra).map(|_| vec![0.0; CC_FFT - 1]).collect(),
            extra_pos: 0,
        };
        c.set_params(p);
        c.reset();
        Box::new(c)
    }
}

// =============================================================== Stereo Width

/// FastPlay's mid/side width: 0% is mono, 100% unchanged, 200% extra wide.
/// Mono and channels past the stereo pair pass through.
pub struct StereoWidth;
/// Negative widths mirror the image (-100% swaps left and right).
static WIDTH_PARAMS: [ParamSpec; 1] =
    [ParamSpec::number("width", "Width", "%", 0.0, 200.0, 100.0, 10.0, 0).limits(-200.0, 1000.0)];

struct WidthProc {
    width: Smooth,
}

impl Processor for WidthProc {
    fn set_params(&mut self, p: &[f32]) {
        self.width.set(p[0] / 100.0);
    }
    fn reset(&mut self) {
        self.width.snap();
    }
    fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
        if bufs.len() < 2 {
            return;
        }
        let (l, rest) = bufs.split_at_mut(1);
        let (l, r) = (&mut *l[0], &mut *rest[0]);
        for (a, b) in l.iter_mut().zip(r.iter_mut()) {
            let width = self.width.next();
            let mid = (*a + *b) * 0.5;
            let side = (*a - *b) * 0.5 * width;
            *a = mid + side;
            *b = mid - side;
        }
    }
}

impl Effect for StereoWidth {
    meta!("width", "Stereo &Width...", Channel);
    fn params(&self) -> &'static [ParamSpec] {
        &WIDTH_PARAMS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let mut w = WidthProc { width: Smooth::new(1.0, ctx.rate) };
        w.set_params(p);
        w.reset();
        Box::new(w)
    }
}

// ====================================================================== Tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ParamKind;

    const RATE: f32 = 44100.0;

    fn all() -> [&'static dyn Effect; 6] {
        [&Echo, &Equalizer, &Compressor, &AutoGain, &ReduceVocals, &StereoWidth]
    }

    fn ctx(channels: usize, len: usize) -> Ctx {
        Ctx { rate: RATE, channels, range_len: len as u64, peak: vec![1.0; channels] }
    }

    /// Deterministic noise in -amp..amp.
    fn noise(len: usize, seed: u32, amp: f32) -> Vec<f32> {
        let mut s = seed.wrapping_mul(2654435761).wrapping_add(1);
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                ((s >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0) * amp
            })
            .collect()
    }

    fn sine(len: usize, hz: f32, amp: f32) -> Vec<f32> {
        (0..len).map(|i| (2.0 * std::f32::consts::PI * hz * i as f32 / RATE).sin() * amp).collect()
    }

    /// Run a processor over planar channels in blocks of `block`.
    fn run(proc: &mut dyn Processor, chans: &mut [Vec<f32>], block: usize) {
        let len = chans[0].len();
        let mut pos = 0;
        while pos < len {
            let n = block.min(len - pos);
            let mut bufs: Vec<&mut [f32]> = chans.iter_mut().map(|c| &mut c[pos..pos + n]).collect();
            proc.process(pos as u64, &mut bufs);
            pos += n;
        }
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    fn peak(x: &[f32]) -> f32 {
        x.iter().fold(0.0f32, |m, v| m.max(v.abs()))
    }

    #[test]
    fn metadata() {
        let ids: Vec<_> = all().iter().map(|e| (e.id(), e.name(), e.category())).collect();
        assert_eq!(
            ids,
            [
                ("echo", "&Echo...", Category::Delay),
                ("equalizer", "&Equalizer...", Category::Filter),
                ("compressor", "&Compressor...", Category::Dynamics),
                ("auto_gain", "&Auto Gain...", Category::Volume),
                ("reduce_vocals", "&Reduce Vocals...", Category::Channel),
                ("width", "Stereo &Width...", Category::Channel),
            ]
        );
        for e in all() {
            for p in e.params() {
                if let ParamKind::Number { min, max, .. } = p.kind {
                    assert!(min <= p.default && p.default <= max, "{} {}", e.id(), p.id);
                }
            }
        }
    }

    #[test]
    fn silence_in_silence_out() {
        for e in all() {
            for nch in [1, 2, 3] {
                let len = 20_000;
                let mut chans = vec![vec![0.0f32; len]; nch];
                let mut p = e.create(&ctx(nch, len), &e.defaults());
                run(&mut *p, &mut chans, 1000);
                for c in &chans {
                    assert!(peak(c) < 1e-6, "{} with {nch} channels", e.id());
                }
            }
        }
    }

    #[test]
    fn finite_with_parameters_changing_between_blocks() {
        for e in all() {
            for nch in [1, 2, 3] {
                let len = 30_000;
                let mut chans: Vec<Vec<f32>> = (0..nch).map(|c| noise(len, c as u32 + 7, 0.9)).collect();
                let mut p = e.create(&ctx(nch, len), &e.defaults());
                let blocks = [1usize, 37, 512, 4096, 3000, 999];
                let mut pos = 0;
                let mut k = 0;
                while pos < len {
                    let n = blocks[k % blocks.len()].min(len - pos);
                    let vals: Vec<f32> = e
                        .params()
                        .iter()
                        .enumerate()
                        .map(|(j, s)| match s.kind {
                            ParamKind::Number { min, max, .. } => match (k + j) % 3 {
                                0 => min,
                                1 => max,
                                _ => s.default,
                            },
                            _ => s.default,
                        })
                        .collect();
                    p.set_params(&vals);
                    let mut bufs: Vec<&mut [f32]> = chans.iter_mut().map(|c| &mut c[pos..pos + n]).collect();
                    p.process(pos as u64, &mut bufs);
                    pos += n;
                    k += 1;
                }
                for c in &chans {
                    assert!(c.iter().all(|s| s.is_finite()), "{} with {nch} channels", e.id());
                }
            }
        }
    }

    #[test]
    fn echo_repeats_at_the_delay_and_bounces() {
        let d = (300.0 * 0.001 * RATE) as usize; // the default delay
        let len = d * 4 + 10;
        // A centred click (same on both sides), the case that used to come
        // back as a mono echo.
        let mut chans = vec![vec![0.0f32; len], vec![0.0f32; len]];
        chans[0][0] = 1.0;
        chans[1][0] = 1.0;
        let mut p = Echo.create(&ctx(2, len), &Echo.defaults());
        run(&mut *p, &mut chans, 512);
        // Dry 70%, wet 30%, feedback 40%: left, then right, then left.
        assert!((chans[0][0] - 0.7).abs() < 1e-6 && (chans[1][0] - 0.7).abs() < 1e-6);
        assert!((chans[0][d] - 0.3).abs() < 1e-6, "{}", chans[0][d]);
        assert!(chans[1][d].abs() < 1e-6, "{}", chans[1][d]);
        assert!((chans[1][2 * d] - 0.12).abs() < 1e-6, "{}", chans[1][2 * d]);
        assert!(chans[0][2 * d].abs() < 1e-6);
        assert!((chans[0][3 * d] - 0.048).abs() < 1e-6, "{}", chans[0][3 * d]);
        assert!(chans[1][3 * d].abs() < 1e-6);
        assert!(peak(&chans[0][1..d]) < 1e-9);

        // Mono: a plain echo
        let mut mono = vec![vec![0.0f32; len]];
        mono[0][0] = 1.0;
        let mut p = Echo.create(&ctx(1, len), &Echo.defaults());
        run(&mut *p, &mut mono, 700);
        assert!((mono[0][d] - 0.3).abs() < 1e-6);
        assert!((mono[0][2 * d] - 0.12).abs() < 1e-6);
    }

    #[test]
    fn echo_with_stereo_off_stays_on_its_side() {
        let d = (300.0 * 0.001 * RATE) as usize;
        let len = d * 3 + 10;
        let mut chans = vec![vec![0.0f32; len], vec![0.0f32; len]];
        chans[0][0] = 1.0;
        let mut params = Echo.defaults();
        params[3] = 0.0;
        let mut p = Echo.create(&ctx(2, len), &params);
        run(&mut *p, &mut chans, 512);
        // A left click repeats only on the left; the right stays silent.
        assert!((chans[0][d] - 0.3).abs() < 1e-6, "{}", chans[0][d]);
        assert!((chans[0][2 * d] - 0.12).abs() < 1e-6, "{}", chans[0][2 * d]);
        assert!(peak(&chans[1]) < 1e-9);

        // Ping-pong at 0% width: every repeat lands in the centre, at half
        // level on each side.
        let mut chans = vec![vec![0.0f32; len], vec![0.0f32; len]];
        chans[0][0] = 1.0;
        chans[1][0] = 1.0;
        let mut narrow = Echo.defaults();
        narrow[4] = 0.0;
        let mut p = Echo.create(&ctx(2, len), &narrow);
        run(&mut *p, &mut chans, 512);
        assert!((chans[0][d] - 0.15).abs() < 1e-6 && (chans[1][d] - 0.15).abs() < 1e-6, "{} {}", chans[0][d], chans[1][d]);
        assert!((chans[0][2 * d] - 0.06).abs() < 1e-6 && (chans[1][2 * d] - 0.06).abs() < 1e-6);

        // A centred click echoes identically on both sides.
        let mut chans = vec![vec![0.0f32; len], vec![0.0f32; len]];
        chans[0][0] = 1.0;
        chans[1][0] = 1.0;
        let mut p = Echo.create(&ctx(2, len), &params);
        run(&mut *p, &mut chans, 512);
        assert!((chans[0][d] - 0.3).abs() < 1e-6 && (chans[1][d] - 0.3).abs() < 1e-6);
    }

    #[test]
    fn eq_flat_is_transparent() {
        for nch in [1, 2] {
            let len = 20_000;
            let input: Vec<Vec<f32>> = (0..nch).map(|c| noise(len, c as u32, 0.8)).collect();
            let mut chans = input.clone();
            let mut p = Equalizer.create(&ctx(nch, len), &Equalizer.defaults());
            run(&mut *p, &mut chans, 1024);
            for (a, b) in chans.iter().zip(&input) {
                assert!(a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6));
            }
        }
    }

    #[test]
    fn eq_bass_boost_lifts_the_bass_band() {
        let len = 44_100;
        let mut vals = Equalizer.defaults();
        vals[1] = 12.0;
        let mut chans = vec![sine(len, 50.0, 0.1)];
        let mut p = Equalizer.create(&ctx(1, len), &vals);
        run(&mut *p, &mut chans, 1024);
        let gain = crate::gain_to_db(rms(&chans[0][len / 2..]) / rms(&sine(len, 50.0, 0.1)[len / 2..]));
        assert!((gain - 12.0).abs() < 0.3, "{gain} dB");
    }

    #[test]
    fn compressor_reduces_loud_signal() {
        let len = 44_100;
        let input = sine(len, 1000.0, 1.0);
        let mut chans = vec![input.clone(), input.clone()];
        let mut p = Compressor.create(&ctx(2, len), &Compressor.defaults());
        run(&mut *p, &mut chans, 512);
        let out = peak(&chans[0][len / 2..]);
        assert!(out < 0.5, "peak {out}");
        // Both sides reduced together
        assert_eq!(chans[0], chans[1]);
        // Quiet material below the threshold is left alone
        let quiet = sine(len, 1000.0, 0.01);
        let mut chans = vec![quiet.clone()];
        let mut p = Compressor.create(&ctx(1, len), &Compressor.defaults());
        run(&mut *p, &mut chans, 512);
        assert!(chans[0].iter().zip(&quiet).all(|(a, b)| (a - b).abs() < 1e-6));
    }

    #[test]
    fn auto_gain_raises_quiet_signal_in_time() {
        let len = 6 * RATE as usize;
        let input = sine(len, 437.0, 0.01);
        for nch in [1, 2] {
            let c = ctx(nch, len);
            let vals = AutoGain.defaults();
            let latency = AutoGain.latency(&c, &vals);
            assert_eq!(latency, (RATE * 0.05) as usize);
            let mut chans = vec![input.clone(); nch];
            let mut p = AutoGain.create(&c, &vals);
            process_aligned(&mut *p, latency, &mut chans);
            // Turned up by the most it may (20 dB) toward the -3 dB target
            let end = peak(&chans[0][len - RATE as usize..]);
            assert!(end > 0.09 && end < 0.105, "peak {end}");
            // Time-aligned: never out of step with the input
            for (o, i) in chans[0].iter().zip(&input) {
                if i.abs() > 1e-3 {
                    assert!(o * i > 0.0);
                }
            }
            let ratio = chans[0][len - 1000] / input[len - 1000];
            assert!(ratio > 9.0 && ratio < 10.5, "{ratio}");
        }

        // Without compensation the processor runs late by its lookahead
        let mut raw = vec![input.clone()];
        let mut p = AutoGain.create(&ctx(1, len), &AutoGain.defaults());
        run(&mut *p, &mut raw, 4096);
        assert!(peak(&raw[0][..2205]) == 0.0 && raw[0][2206] != 0.0);
    }

    #[test]
    fn auto_gain_brings_loud_peaks_down_before_they_arrive() {
        let len = 2 * RATE as usize;
        let mut input = sine(len, 437.0, 0.05);
        for v in input[RATE as usize..].iter_mut() {
            *v *= 20.0; // a jump to 1.0
        }
        let mut chans = vec![input];
        let mut p = AutoGain.create(&ctx(1, len), &AutoGain.defaults());
        process_aligned(&mut *p, AutoGain.latency(&ctx(1, len), &AutoGain.defaults()), &mut chans);
        // Turned up about 6.7 times by then; the lookahead has it most of the
        // way down to the target (0.71) when the jump arrives
        let after = peak(&chans[0][RATE as usize..]);
        assert!(after < 0.9, "peak {after}");
        let settled = peak(&chans[0][len - 4410..]);
        assert!((settled - 0.708).abs() < 0.01, "peak {settled}");
    }

    #[test]
    fn reduce_vocals_removes_the_center() {
        let len = RATE as usize;
        let c = ctx(2, len);
        let lat = ReduceVocals.latency(&c);
        assert_eq!(lat, CC_FFT - 1);
        let center: Vec<f32> = sine(len, 440.0, 0.5).iter().zip(noise(len, 3, 0.2)).map(|(a, b)| a + b).collect();

        let mut chans = vec![center.clone(), center.clone()];
        let mut p = ReduceVocals.create(&c, &[100.0]);
        process_aligned(&mut *p, lat, &mut chans);
        let ratio = rms(&chans[0]) / rms(&center);
        assert!(ratio < 0.01, "center left at {ratio}");

        // Side (out of phase) content goes through at unity and in time
        let neg: Vec<f32> = center.iter().map(|v| -v).collect();
        let mut chans = vec![center.clone(), neg.clone()];
        let mut p = ReduceVocals.create(&c, &[100.0]);
        process_aligned(&mut *p, lat, &mut chans);
        let err = chans[0].iter().zip(&center).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
        assert!(err < 0.01, "side error {err}");
        let err = chans[1].iter().zip(&neg).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
        assert!(err < 0.01, "side error {err}");

        // Fully negative isolates the center: both sides the same
        let mut chans = vec![sine(len, 440.0, 0.5), noise(len, 9, 0.5)];
        let mut p = ReduceVocals.create(&c, &[-100.0]);
        process_aligned(&mut *p, lat, &mut chans);
        let err = chans[0].iter().zip(&chans[1]).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
        assert!(err < 1e-4, "{err}");

        // Mono passes through untouched
        let mut mono = vec![center.clone()];
        let mut p = ReduceVocals.create(&ctx(1, len), &[100.0]);
        run(&mut *p, &mut mono, 1000);
        assert_eq!(mono[0], center);
    }

    #[test]
    fn stereo_width_neutral_is_identity() {
        let len = 10_000;
        for nch in [1, 2, 3] {
            let input: Vec<Vec<f32>> = (0..nch).map(|c| noise(len, c as u32 + 11, 0.9)).collect();
            let mut chans = input.clone();
            let mut p = StereoWidth.create(&ctx(nch, len), &StereoWidth.defaults());
            run(&mut *p, &mut chans, 333);
            for (a, b) in chans.iter().zip(&input) {
                assert!(a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-6));
            }
        }
        // 0% is mono
        let mut chans = vec![noise(len, 1, 0.5), noise(len, 2, 0.5)];
        let mut p = StereoWidth.create(&ctx(2, len), &[0.0]);
        run(&mut *p, &mut chans, 512);
        assert_eq!(chans[0], chans[1]);
    }
}
