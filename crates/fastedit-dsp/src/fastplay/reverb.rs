//! FastPlay's "Simple" reverb: a 16 line feedback delay network (port of
//! fastplay/src/reverb/reverb.{h,cpp}, with the glue from effect_chain.cpp).
//!
//! The input is smeared by four short allpass diffusers, then fed into sixteen delay lines of prime lengths
//! spread from 30 to 82 ms, mixed back into each other every pass through a 16 x 16 Hadamard matrix. Every
//! line is slowly modulated at its own rate, a few samples either way, and loses energy and treble in
//! proportion to its own length. Together that keeps the tail dense and even: no one short delay rings out,
//! no mode stands still long enough to sound metallic, and every part of the tail dies away at the same rate.
//!
//! room_size sets the decay time (about 0.6 s at 0, 1.3 s at 0.5, 11 s at 1), damping how much faster the
//! treble dies, and wet is scaled so 1/3 is unity. Extras, off by default: a pre-delay and a low cut / high
//! cut on the wet signal.
//!
//! Differences from the C++, all for live parameter changes on the audio thread (steady state output is
//! the same): parameters glide over 50 ms instead of jumping, the pre-delay is read at a fractional,
//! gliding position, and the low/high cut filters run all the time and fade in and out instead of
//! switching (so turning one on does not start it from stale state).

use super::dsp::{self, Smoother};
use crate::biquad::{Coefs, Shape, State};
use crate::{Category, Ctx, Effect, ParamSpec, Preset, Processor, Render};

pub const LINES: usize = 16;
pub const DIFFUSERS: usize = 4;

// Delay line lengths in samples at 48 kHz: primes from 30 to 82 ms, so no two lines share a period.
const LINE_TUNING: [i32; LINES] =
    [1423, 1597, 1777, 1889, 2029, 2213, 2381, 2539, 2713, 2887, 3049, 3221, 3389, 3571, 3761, 3947];
// Each line's modulation rate (Hz), all different so the lines never sway together.
const MOD_RATE: [f32; LINES] =
    [0.13, 0.71, 0.29, 0.87, 0.41, 0.19, 0.61, 0.37, 0.83, 0.23, 0.53, 0.91, 0.31, 0.67, 0.47, 0.79];
// Input diffusers (samples at 48 kHz, gain), a slightly different set for the right channel.
const DIFF_TUNING_L: [i32; DIFFUSERS] = [229, 173, 611, 447];
const DIFF_TUNING_R: [i32; DIFFUSERS] = [241, 163, 587, 463];
const DIFF_GAIN: [f32; DIFFUSERS] = [0.75, 0.75, 0.625, 0.625];
// Which way round each line feeds each output channel: two rows of the Hadamard matrix, so the two
// channels hear the same tail through different mixes and come out decorrelated.
const OUT_L: [f32; LINES] = [1., -1., 1., -1., 1., -1., 1., -1., 1., -1., 1., -1., 1., -1., 1., -1.];
const OUT_R: [f32; LINES] = [1., 1., -1., -1., 1., 1., -1., -1., 1., 1., -1., -1., 1., 1., -1., -1.];

// Decay time for a room size: 0.6 s at 0, 1.3 s at 0.5, 11 s at 1.
const REF_PASS: f64 = 1378.0 / 44100.0; // seconds, the pass the scale was defined on
fn decay_seconds(room_size: f32) -> f64 {
    let fb = room_size as f64 * 0.28 + 0.7;
    3.0 * REF_PASS / -fb.log10()
}
// Treble loss per reference pass, as a one pole lowpass coefficient, for a damping setting.
fn damping_coefficient(damping: f32) -> f32 {
    damping * 0.8
}
// Level calibration, measured on noise. A longer room comes out a little quieter from a network this
// dense, so it gets a little more input.
const INPUT_GAIN: f32 = 0.173;
const ROOM_GAIN_DB: f32 = 4.7;
const OUTPUT_SCALE: f32 = 0.25;
const SCALE_WET: f32 = 3.0;
const SCALE_DRY: f32 = 2.0;
/// The high cut's frequency while it is off (FastPlay's "off" setting).
const HIGH_CUT_OFF_HZ: f32 = 20000.0;
/// Hard limits beyond FastPlay's ranges. Room size: -2 is a 0.1 s decay, 1.04 about 24 s (1.07 would never
/// decay). Damping past 1.25 changes nothing. The pre-delay buffer is sized for its limit.
const ROOM_MIN: f32 = -2.0;
const ROOM_MAX: f32 = 1.04;
const DAMPING_MAX: f32 = 1.2;
const WIDTH_MAX: f32 = 2.0;
const PRE_DELAY_LIMIT_MS: f32 = 2000.0;

fn scaled(rate: i32, value: i32) -> i32 {
    ((value as f64 * rate as f64 / 48000.0) as i32).max(1)
}
fn next_pow2(v: i32) -> i32 {
    (v.max(1) as u32).next_power_of_two() as i32
}

/// In place 16 point fast Walsh-Hadamard transform, scaled to keep energy.
#[inline]
fn hadamard16(v: &mut [f32; LINES]) {
    let mut h = 1;
    while h < 16 {
        let mut i = 0;
        while i < 16 {
            for j in i..i + h {
                let (a, b) = (v[j], v[j + h]);
                v[j] = a + b;
                v[j + h] = a - b;
            }
            i += h << 1;
        }
        h <<= 1;
    }
    for x in v.iter_mut() {
        *x *= 0.25;
    }
}

/// The engine's settings (FastPlay's ReverbParams).
#[derive(Debug, Clone, Copy)]
pub struct ReverbParams {
    /// 0 .. 1: the decay time, from about 0.6 s to 11 s (hard limits -2 .. 1.04: 0.1 s to 24 s).
    pub room_size: f32,
    /// 0 .. 1 (up to 1.2): how much faster high frequencies die away.
    pub damping: f32,
    /// Wet gain (scaled by 3, so 1/3 is unity).
    pub wet: f32,
    /// Dry pass-through (scaled by 2; 0 when used as a send effect).
    pub dry: f32,
    /// 0 .. 1 (up to 2, wider than the speakers): stereo width of the tail.
    pub width: f32,
    /// 0 sums the input to mono; above 0 keeps (and widens) its stereo image.
    pub input_width: f32,
    /// Infinite hold: no decay, no damping, no new input.
    pub freeze: bool,
    /// 0 .. 250 (up to 2000).
    pub pre_delay_ms: f32,
    /// High pass on the wet signal, 0 = off.
    pub low_cut_hz: f32,
    /// Low pass on the wet signal, 0 = off.
    pub high_cut_hz: f32,
}

impl Default for ReverbParams {
    fn default() -> Self {
        Self {
            room_size: 0.5,
            damping: 0.25,
            wet: 1.0 / 3.0,
            dry: 0.0,
            width: 1.0,
            input_width: 0.0,
            freeze: false,
            pre_delay_ms: 0.0,
            low_cut_hz: 0.0,
            high_cut_hz: 0.0,
        }
    }
}

/// The wet signal's low or high cut: an RBJ biquad (as FastPlay's) in double precision. The "off" low cut sits
/// at 1 Hz, where a single precision filter has a pole outside the unit circle at 44.1 kHz and slowly blows up.
#[derive(Clone, Copy, Default)]
struct Cut {
    c: Coefs,
    s: State,
}

impl Cut {
    fn set(&mut self, shape: Shape, freq: f32, rate: f32) {
        self.c = Coefs::new(shape, rate as f64, freq as f64, 0.707);
    }
    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        self.s.tick(&self.c, x)
    }
    fn reset(&mut self) {
        self.s = State::default();
    }
}

/// A delay line read slightly behind its nominal length, the read point swaying slowly.
struct Line {
    buf: Vec<f32>,
    mask: i32,
    write: i32,
    length: f32, // nominal delay in samples
    gain: f32,   // per pass decay for the current decay time
    damp: f32,   // one pole lowpass coefficient for the current damping
    lp: f32,     // lowpass state
    mod_sin: f32,
    mod_cos: f32,
    mod_step_sin: f32,
    mod_step_cos: f32,
}

struct Diffuser {
    buf: Vec<f32>,
    idx: usize,
    gain: f32,
}

impl Diffuser {
    #[inline]
    fn process(&mut self, input: f32) -> f32 {
        let d = dsp::undenormal(self.buf[self.idx]);
        let v = input + d * self.gain;
        self.buf[self.idx] = v;
        self.idx += 1;
        if self.idx >= self.buf.len() {
            self.idx = 0;
        }
        d - v * self.gain
    }
}

/// The 16 line FDN (FastPlay's `fastplay::audio::Reverb`). All buffers are allocated by [`Fdn::new`];
/// nothing after that allocates.
pub struct Fdn {
    rate: i32,
    p: ReverbParams,
    idle: bool,
    lines: Vec<Line>,
    diff_l: Vec<Diffuser>,
    diff_r: Vec<Diffuser>,
    mod_depth: f32, // samples either side
    input_gain: f32,
    pre_l: Vec<f32>,
    pre_r: Vec<f32>,
    pre_mask: i32,
    pre_write: i32,
    pre_len: i32,          // the pre-delay in whole samples, as FastPlay has it
    pre_glide: Smoother,   // the read position, gliding to pre_len
    silent_frames: i32,    // input frames since the last non-silent one
    quiet_frames: i32,     // output frames since the tail was last above the idle threshold
    settle_frames: i32,    // longest path from input to output (diffusers + longest line), in frames
    low_cut: [Cut; 2],
    high_cut: [Cut; 2],
    low_on: Smoother,  // 0..1 fade between the unfiltered and low cut wet signal
    high_on: Smoother, // likewise for the high cut
    wet1: Smoother,
    wet2: Smoother,
    dry: Smoother,
}

#[allow(dead_code)] // params()/idle() kept from FastPlay's engine API
impl Fdn {
    /// FastPlay's `init`: allocate everything for `sample_rate`.
    pub fn new(sample_rate: i32) -> Self {
        let rate = sample_rate.max(1);
        let mod_depth = 6.0 * rate as f32 / 48000.0;
        let lines = (0..LINES)
            .map(|i| {
                let length = scaled(rate, LINE_TUNING[i]) as f32;
                let size = next_pow2((length + mod_depth) as i32 + 4);
                let step = 2.0 * std::f64::consts::PI * MOD_RATE[i] as f64 / rate as f64;
                Line {
                    buf: vec![0.0; size as usize],
                    mask: size - 1,
                    write: 0,
                    length,
                    gain: 0.0,
                    damp: 0.0,
                    lp: 0.0,
                    mod_sin: 0.0,
                    mod_cos: 1.0,
                    mod_step_sin: step.sin() as f32,
                    mod_step_cos: step.cos() as f32,
                }
            })
            .collect::<Vec<_>>();
        let diffusers = |tuning: &[i32; DIFFUSERS]| {
            (0..DIFFUSERS)
                .map(|i| Diffuser { buf: vec![0.0; scaled(rate, tuning[i]) as usize], idx: 0, gain: DIFF_GAIN[i] })
                .collect::<Vec<_>>()
        };
        let diff_l = diffusers(&DIFF_TUNING_L);
        let diff_r = diffusers(&DIFF_TUNING_R);
        // The longest way from the input to the output: every diffuser, then the longest line at its furthest sway.
        let diffusion_l: usize = diff_l.iter().map(|d| d.buf.len()).sum();
        let diffusion_r: usize = diff_r.iter().map(|d| d.buf.len()).sum();
        let settle_frames =
            diffusion_l.max(diffusion_r) as i32 + (lines[LINES - 1].length + mod_depth) as i32 + 2;
        let pre_size = next_pow2((PRE_DELAY_LIMIT_MS * 0.001 * rate as f32) as i32 + 8);
        let mut r = Fdn {
            rate,
            p: ReverbParams::default(),
            idle: true,
            lines,
            diff_l,
            diff_r,
            mod_depth,
            input_gain: 0.0,
            pre_l: vec![0.0; pre_size as usize],
            pre_r: vec![0.0; pre_size as usize],
            pre_mask: pre_size - 1,
            pre_write: 0,
            pre_len: 0,
            pre_glide: Smoother::new(0.0),
            silent_frames: 0,
            quiet_frames: 0,
            settle_frames,
            low_cut: [Cut::default(); 2],
            high_cut: [Cut::default(); 2],
            low_on: Smoother::new(0.0),
            high_on: Smoother::new(0.0),
            wet1: Smoother::new(0.0),
            wet2: Smoother::new(0.0),
            dry: Smoother::new(0.0),
        };
        r.reset();
        r.update_derived(0);
        r.snap();
        r
    }

    pub fn params(&self) -> &ReverbParams {
        &self.p
    }

    /// True when the tail has decayed to silence and there was no recent input.
    pub fn idle(&self) -> bool {
        self.idle
    }

    /// Clear the delay lines and filters (FastPlay's `reset`).
    pub fn reset(&mut self) {
        for (i, l) in self.lines.iter_mut().enumerate() {
            l.buf.fill(0.0);
            l.write = 0;
            l.lp = 0.0;
            // Start every line's sway at a different point, so they are spread from the first sample.
            let phase = 2.0 * std::f64::consts::PI * i as f64 / LINES as f64;
            l.mod_sin = phase.sin() as f32;
            l.mod_cos = phase.cos() as f32;
        }
        for d in self.diff_l.iter_mut().chain(self.diff_r.iter_mut()) {
            d.buf.fill(0.0);
            d.idx = 0;
        }
        self.pre_l.fill(0.0);
        self.pre_r.fill(0.0);
        self.pre_write = 0;
        self.silent_frames = 0;
        self.quiet_frames = 0;
        for f in self.low_cut.iter_mut().chain(self.high_cut.iter_mut()) {
            f.reset();
        }
        self.idle = true;
    }

    /// Jump every internal ramp (gains, pre-delay position, filter fades) to its target.
    pub fn snap(&mut self) {
        for s in [&mut self.wet1, &mut self.wet2, &mut self.dry, &mut self.low_on, &mut self.high_on, &mut self.pre_glide]
        {
            s.reset(s.target());
        }
    }

    /// Apply new settings. `ramp` is how many samples the pre-delay read position takes to glide to its
    /// new place (0 jumps). Realtime safe.
    pub fn set_params(&mut self, p: &ReverbParams, ramp: i32) {
        let mut p = *p;
        p.room_size = dsp::clampf(p.room_size, ROOM_MIN, ROOM_MAX);
        p.damping = dsp::clampf(p.damping, 0.0, DAMPING_MAX);
        p.width = dsp::clampf(p.width, 0.0, WIDTH_MAX);
        p.input_width = p.input_width.max(0.0);
        p.wet = p.wet.max(0.0);
        p.dry = p.dry.max(0.0);
        p.pre_delay_ms = dsp::clampf(p.pre_delay_ms, 0.0, PRE_DELAY_LIMIT_MS);
        self.p = p;
        self.update_derived(ramp);
    }

    fn update_derived(&mut self, ramp: i32) {
        let p = self.p;
        let rate = self.rate;
        let decay = decay_seconds(p.room_size);
        let ref_damp = damping_coefficient(p.damping) as f64;
        // The treble loss of one reference pass at Nyquist, in dB; each line loses its share by its own length.
        let ref_loss_db = 20.0 * ((1.0 - ref_damp) / (1.0 + ref_damp)).max(1e-6).log10();
        let ref_samples = REF_PASS * rate as f64;
        for l in self.lines.iter_mut() {
            if p.freeze {
                l.gain = 1.0;
                l.damp = 0.0;
                continue;
            }
            let len = l.length as f64;
            l.gain = 10f64.powf(-3.0 * len / (decay * rate as f64)) as f32;
            let h = 10f64.powf(ref_loss_db * len / ref_samples / 20.0);
            l.damp = ((1.0 - h) / (1.0 + h)) as f32;
        }
        self.input_gain = if p.freeze { 0.0 } else { INPUT_GAIN * dsp::db_to_gain(ROOM_GAIN_DB * p.room_size) };
        let wet = p.wet * SCALE_WET;
        let gain_ramp = rate / 50; // 20 ms, so live changes do not click
        self.wet1.set_target(wet * (p.width / 2.0 + 0.5), gain_ramp);
        self.wet2.set_target(wet * ((1.0 - p.width) / 2.0), gain_ramp);
        self.dry.set_target(p.dry * SCALE_DRY, gain_ramp);
        self.pre_len = ((p.pre_delay_ms * rate as f32 / 1000.0) as i32).min(self.pre_mask);
        self.pre_glide.set_target(self.pre_len as f32, ramp);
        // The filters are always set and run (an "off" filter at its off frequency), and fade in and out.
        let fs = rate as f32;
        let low = if p.low_cut_hz > 0.0 { p.low_cut_hz } else { 0.0 };
        let high = if p.high_cut_hz > 0.0 { p.high_cut_hz } else { HIGH_CUT_OFF_HZ };
        for c in 0..2 {
            self.low_cut[c].set(Shape::HighPass, low, fs);
            self.high_cut[c].set(Shape::LowPass, high, fs);
        }
        self.low_on.set_target(if p.low_cut_hz > 0.0 { 1.0 } else { 0.0 }, gain_ramp);
        self.high_on.set_target(if p.high_cut_hz > 0.0 { 1.0 } else { 0.0 }, gain_ramp);
    }

    /// out_l/out_r += dry * in + wet. All four slices must be the same length.
    pub fn process(&mut self, in_l: &[f32], in_r: &[f32], out_l: &mut [f32], out_r: &mut [f32]) {
        let frames = in_l.len().min(in_r.len()).min(out_l.len()).min(out_r.len());
        let in_peak = (0..frames).fold(0.0f32, |m, i| m.max(in_l[i].abs()).max(in_r[i].abs()));
        if in_peak > 1e-7 {
            self.idle = false;
            self.silent_frames = 0;
        } else {
            self.silent_frames = (self.silent_frames + frames as i32).min(1 << 30);
            if self.idle && !self.p.freeze {
                if self.dry.current() != 0.0 || self.dry.is_ramping() {
                    for i in 0..frames {
                        let d = self.dry.next();
                        out_l[i] += in_l[i] * d;
                        out_r[i] += in_r[i] * d;
                    }
                }
                return;
            }
        }

        // Stereo input: summed to mono, or kept as mid/side scaled by input_width.
        let stereo_in = self.p.input_width > 0.0;
        let tmp = 1.0 / (1.0 + self.p.input_width).max(2.0);
        let (coef_mid, coef_side) = (tmp, self.p.input_width * tmp);
        let mut tail_peak = 0.0f32;
        let mut v = [0.0f32; LINES];

        for n in 0..frames {
            // Optional pre-delay in front of the whole reverb, read at its gliding position.
            let w = self.pre_write;
            self.pre_l[w as usize] = in_l[n];
            self.pre_r[w as usize] = in_r[n];
            let d = self.pre_glide.next();
            let d0 = d as i32;
            let frac = d - d0 as f32;
            let r0 = ((w - d0) & self.pre_mask) as usize;
            let (mut xl, mut xr) = (self.pre_l[r0], self.pre_r[r0]);
            if frac > 0.0 {
                let r1 = ((w - d0 - 1) & self.pre_mask) as usize;
                xl += (self.pre_l[r1] - xl) * frac;
                xr += (self.pre_r[r1] - xr) * frac;
            }
            self.pre_write = (w + 1) & self.pre_mask;

            let (mut input_left, mut input_right);
            if stereo_in {
                let mid = (xl + xr) * coef_mid;
                let side = (xr - xl) * coef_side;
                input_left = (mid - side) * (self.input_gain * 2.0);
                input_right = (mid + side) * (self.input_gain * 2.0);
            } else {
                input_left = (xl + xr) * self.input_gain;
                input_right = input_left;
            }
            for i in 0..DIFFUSERS {
                input_left = self.diff_l[i].process(input_left);
                input_right = self.diff_r[i].process(input_right);
            }

            // Read every line at its swaying delay, and take the outputs from what comes back.
            let (mut ol, mut orr) = (0.0f32, 0.0f32);
            for (i, l) in self.lines.iter_mut().enumerate() {
                let s = l.mod_sin * l.mod_step_cos + l.mod_cos * l.mod_step_sin;
                l.mod_cos = l.mod_cos * l.mod_step_cos - l.mod_sin * l.mod_step_sin;
                l.mod_sin = s;
                let pos = l.write as f32 - l.length - self.mod_depth * s;
                let fl = pos.floor();
                let i0 = (fl as i32) & l.mask;
                let frac = pos - fl;
                let a = l.buf[i0 as usize];
                let b = l.buf[((i0 + 1) & l.mask) as usize];
                let out = dsp::undenormal(a + (b - a) * frac);
                ol += out * OUT_L[i];
                orr += out * OUT_R[i];
                // Lose this pass's share of energy and treble.
                l.lp = dsp::undenormal(out + (l.lp - out) * l.damp);
                v[i] = l.lp * l.gain;
            }
            hadamard16(&mut v);
            for (i, l) in self.lines.iter_mut().enumerate() {
                l.buf[l.write as usize] = v[i] + if i & 1 != 0 { input_right } else { input_left };
                l.write = (l.write + 1) & l.mask;
            }
            ol *= OUTPUT_SCALE;
            orr *= OUTPUT_SCALE;

            let (w1, w2) = (self.wet1.next(), self.wet2.next());
            let mut wl = ol * w1 + orr * w2;
            let mut wr = orr * w1 + ol * w2;
            let lo = self.low_on.next();
            let (fl, fr) = (self.low_cut[0].process(wl), self.low_cut[1].process(wr));
            wl = fl * lo + wl * (1.0 - lo);
            wr = fr * lo + wr * (1.0 - lo);
            let hi = self.high_on.next();
            let (fl, fr) = (self.high_cut[0].process(wl), self.high_cut[1].process(wr));
            wl = fl * hi + wl * (1.0 - hi);
            wr = fr * hi + wr * (1.0 - hi);
            tail_peak = tail_peak.max(wl.abs()).max(wr.abs());

            let d = self.dry.next();
            out_l[n] += in_l[n] * d + wl;
            out_r[n] += in_r[n] * d + wr;
        }
        // Keep the swaying on the unit circle.
        for l in self.lines.iter_mut() {
            let r = 1.0 / (l.mod_sin * l.mod_sin + l.mod_cos * l.mod_cos).sqrt();
            l.mod_sin *= r;
            l.mod_cos *= r;
        }

        // Idle once the input has been silent long enough to have passed the pre-delay, the diffusers and the
        // longest line, and the tail has stayed below -140 dB for as long.
        self.quiet_frames = if tail_peak < 1e-7 { (self.quiet_frames + frames as i32).min(1 << 30) } else { 0 };
        if in_peak <= 1e-7
            && self.silent_frames > self.pre_len + self.settle_frames
            && self.quiet_frames > self.settle_frames
            && !self.p.freeze
            && !self.pre_glide.is_ramping()
        {
            self.idle = true;
        }
    }
}

// ============================================================ FastEdit effect

/// FastPlay's Simple reverb as a FastEdit effect.
pub struct Reverb;

const MIX: usize = 0;
const ROOM: usize = 1;
const DAMP: usize = 2;
const WIDTH: usize = 3;
const PRE_DELAY: usize = 4;
const LOW_CUT: usize = 5;
const HIGH_CUT: usize = 6;
const LEVEL: usize = 7;
const NPARAMS: usize = 8;

// Ranges, defaults and steps as FastPlay's parameter table. "Reverb level" is the presets' own wet level,
// which FastPlay keeps with the preset rather than as a control. The hard limits go further.
static PARAMS: [ParamSpec; NPARAMS] = [
    ParamSpec::number("mix", "Wet/dry mix", "%", 0.0, 100.0, 30.0, 5.0, 0),
    ParamSpec::number("room", "Room size", "%", 0.0, 100.0, 50.0, 5.0, 0).limits(ROOM_MIN * 100.0, ROOM_MAX * 100.0),
    ParamSpec::number("damping", "Damping", "%", 0.0, 100.0, 25.0, 5.0, 0).limits(0.0, DAMPING_MAX * 100.0),
    ParamSpec::number("width", "Stereo width", "%", 0.0, 100.0, 100.0, 10.0, 0).limits(0.0, WIDTH_MAX * 100.0),
    ParamSpec::number("pre_delay", "Pre-delay", "ms", 0.0, 250.0, 0.0, 5.0, 0).limits(0.0, PRE_DELAY_LIMIT_MS),
    ParamSpec::number("low_cut", "Low cut, 0 is off", "Hz", 0.0, 1000.0, 0.0, 20.0, 0).limits(0.0, 20000.0),
    // Not above 20000, which means off.
    ParamSpec::number("high_cut", "High cut, 20000 is off", "Hz", 1000.0, 20000.0, 20000.0, 1000.0, 0)
        .limits(20.0, HIGH_CUT_OFF_HZ),
    ParamSpec::number("level", "Reverb level", "%", 0.0, 200.0, 100.0, 5.0, 0).limits(0.0, 1000.0),
];

macro_rules! room {
    ($name:literal, $room:expr, $damp:expr, $pre:expr, $width:expr, $low:expr, $high:expr, $level:expr) => {
        Preset { name: $name, values: &[30.0, $room, $damp, $width, $pre, $low, $high, $level] }
    };
}

// FastPlay's rooms (g_simpleReverbPresets), in its units: room, damping, pre-delay (ms), width, low cut,
// high cut (20000 = off), level. Mix stays at its default.
static PRESETS: [Preset; 22] = [
    room!("Generic", 50.0, 25.0, 0.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Small room", 0.0, 60.0, 4.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Medium room", 39.0, 50.0, 8.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Large room", 67.0, 45.0, 14.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Bathroom", 57.0, 10.0, 3.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Living room", 0.0, 80.0, 6.0, 100.0, 0.0, 6000.0, 75.0),
    room!("Stone room", 74.0, 20.0, 10.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Hallway", 60.0, 40.0, 7.0, 70.0, 0.0, 20000.0, 100.0),
    room!("Carpeted hallway", 0.0, 90.0, 7.0, 100.0, 0.0, 4000.0, 60.0),
    room!("Auditorium", 84.0, 40.0, 20.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Concert hall", 88.0, 35.0, 24.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Cave", 82.0, 15.0, 15.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Arena", 97.0, 30.0, 30.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Hangar", 100.0, 35.0, 30.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Forest", 60.0, 80.0, 40.0, 100.0, 0.0, 5000.0, 45.0),
    room!("City", 60.0, 70.0, 20.0, 100.0, 0.0, 6000.0, 45.0),
    room!("Mountains", 60.0, 70.0, 120.0, 100.0, 0.0, 20000.0, 30.0),
    room!("Parking lot", 64.0, 50.0, 25.0, 100.0, 0.0, 20000.0, 60.0),
    room!("Sewer pipe", 81.0, 20.0, 10.0, 40.0, 150.0, 5000.0, 100.0),
    room!("Underwater", 60.0, 100.0, 5.0, 100.0, 0.0, 1200.0, 100.0),
    room!("Cathedral", 95.0, 30.0, 35.0, 100.0, 0.0, 20000.0, 100.0),
    room!("Plate", 71.0, 20.0, 0.0, 100.0, 0.0, 20000.0, 100.0),
];

/// Frames per inner block: parameter glides step at this rate.
const CHUNK: usize = 64;
/// How long a parameter change takes to glide in.
const GLIDE_SECONDS: f32 = 0.05;

/// FastPlay's mix control: 0% is dry only, 50% is the dry signal at full level with the reverb at its
/// natural level, 100% is the reverb only. Returns (dry, wet).
pub(super) fn mix_gains(mix_percent: f32) -> (f32, f32) {
    let m = dsp::clampf(mix_percent / 100.0, 0.0, 1.0);
    ((2.0 * (1.0 - m)).min(1.0), (2.0 * m).min(1.0))
}

/// The engine settings and dry gain for a set of control values (FastPlay's UpdateReverb).
fn engine_params(v: &[f32; NPARAMS]) -> (ReverbParams, f32) {
    let (dry, wet) = mix_gains(v[MIX]);
    let p = ReverbParams {
        room_size: v[ROOM] / 100.0,
        damping: v[DAMP] / 100.0,
        width: v[WIDTH] / 100.0,
        pre_delay_ms: v[PRE_DELAY],
        low_cut_hz: v[LOW_CUT],
        high_cut_hz: if v[HIGH_CUT] >= HIGH_CUT_OFF_HZ { 0.0 } else { v[HIGH_CUT] },
        wet: wet * (v[LEVEL] / 100.0) / 3.0, // the reverb's wet is scaled so 1/3 is unity
        dry: 0.0,                            // the dry signal is mixed here, not by the reverb
        ..ReverbParams::default()
    };
    (p, dry)
}

struct ReverbProc {
    fdn: Fdn,
    glide_samples: i32,
    target: [f32; NPARAMS],
    glide: [Smoother; NPARAMS],
    dry: Smoother,
}

impl ReverbProc {
    fn current(&self) -> [f32; NPARAMS] {
        std::array::from_fn(|i| self.glide[i].current())
    }
    /// Hand the gliding values to the engine; internal ramps take `ramp` samples.
    fn apply(&mut self, ramp: i32) {
        let (p, dry) = engine_params(&self.current());
        self.fdn.set_params(&p, ramp);
        self.dry.set_target(dry, ramp);
    }
    fn snap(&mut self) {
        for (g, &t) in self.glide.iter_mut().zip(self.target.iter()) {
            g.reset(t);
        }
        self.apply(0);
        self.fdn.snap();
        self.dry.reset(self.dry.target());
    }
}

impl Processor for ReverbProc {
    fn set_params(&mut self, params: &[f32]) {
        for (i, spec) in PARAMS.iter().enumerate() {
            let Some(&v) = params.get(i) else { break };
            if !v.is_finite() {
                continue;
            }
            let v = spec.clamp(v);
            if v != self.target[i] {
                self.target[i] = v;
                self.glide[i].set_target(v, self.glide_samples);
            }
        }
    }

    fn reset(&mut self) {
        self.fdn.reset();
        self.snap();
    }

    fn process(&mut self, _pos: u64, bufs: &mut [&mut [f32]]) {
        let nch = bufs.len();
        if nch == 0 {
            return;
        }
        let n = bufs.iter().map(|b| b.len()).min().unwrap_or(0);
        let mut off = 0;
        while off < n {
            let m = CHUNK.min(n - off);
            if self.glide.iter().any(Smoother::is_ramping) {
                self.glide.iter_mut().for_each(|g| g.skip(m as i32));
                self.apply(m as i32);
            }
            let mut il = [0.0f32; CHUNK];
            let mut ir = [0.0f32; CHUNK];
            let mut ol = [0.0f32; CHUNK];
            let mut or = [0.0f32; CHUNK];
            il[..m].copy_from_slice(&bufs[0][off..off + m]);
            ir[..m].copy_from_slice(&bufs[if nch > 1 { 1 } else { 0 }][off..off + m]);
            self.fdn.process(&il[..m], &ir[..m], &mut ol[..m], &mut or[..m]);
            if nch == 1 {
                for i in 0..m {
                    let d = self.dry.next();
                    bufs[0][off + i] = il[i] * d + (ol[i] + or[i]) * 0.5;
                }
            } else {
                for i in 0..m {
                    let d = self.dry.next();
                    bufs[0][off + i] = il[i] * d + ol[i];
                    bufs[1][off + i] = ir[i] * d + or[i];
                }
            }
            off += m;
        }
    }
}

impl Effect for Reverb {
    fn id(&self) -> &'static str {
        "reverb"
    }
    fn name(&self) -> &'static str {
        "Re&verb..."
    }
    fn category(&self) -> Category {
        Category::Delay
    }
    fn params(&self) -> &'static [ParamSpec] {
        &PARAMS
    }
    fn presets(&self) -> &'static [Preset] {
        &PRESETS
    }
    fn render(&self) -> Render {
        // Room size 104% (the hard limit) decays 60 dB in about 24 s, after up to 2 s of pre-delay; leave
        // room for a loud input to fall below the floor.
        Render::Tail(50.0)
    }
    fn create(&self, ctx: &Ctx, params: &[f32]) -> Box<dyn Processor> {
        let rate = ctx.rate.round().max(1.0) as i32;
        let defaults: [f32; NPARAMS] = std::array::from_fn(|i| PARAMS[i].default);
        let mut p = ReverbProc {
            fdn: Fdn::new(rate),
            glide_samples: (GLIDE_SECONDS * rate as f32) as i32,
            target: defaults,
            glide: defaults.map(Smoother::new),
            dry: Smoother::new(1.0),
        };
        p.set_params(params);
        p.snap();
        Box::new(p)
    }
}

#[cfg(test)]
mod tests {
    use super::super::dsp::test_support as ts;
    use super::*;

    #[test]
    fn silence_in_silence_out() {
        ts::silence_in_silence_out(&Reverb);
    }

    #[test]
    fn impulse_decays() {
        ts::impulse_decays(&Reverb, &Reverb.defaults());
        // The longest room, undamped, no cut.
        ts::impulse_decays(&Reverb, &[100.0, 100.0, 0.0, 100.0, 250.0, 0.0, 20000.0, 200.0]);
    }

    #[test]
    fn every_preset_decays() {
        for p in Reverb.presets() {
            ts::impulse_decays(&Reverb, p.values);
        }
    }

    #[test]
    fn live_parameter_changes_stay_finite() {
        ts::live_parameter_changes(&Reverb);
    }

    #[test]
    fn presets_fit_params() {
        ts::presets_fit_params(&Reverb);
    }

    #[test]
    fn mix_law() {
        assert_eq!(mix_gains(0.0), (1.0, 0.0));
        assert_eq!(mix_gains(50.0), (1.0, 1.0));
        assert_eq!(mix_gains(100.0), (0.0, 1.0));
    }

    #[test]
    fn decay_scale_matches_fastplay() {
        assert!((decay_seconds(0.0) - 0.6).abs() < 0.05);
        assert!((decay_seconds(0.5) - 1.3).abs() < 0.1);
        assert!((decay_seconds(1.0) - 11.0).abs() < 0.5);
    }

    /// The dry path at 0% mix is the input untouched, once any ramps have settled.
    #[test]
    fn zero_mix_is_dry() {
        let mut v = Reverb.defaults();
        v[MIX] = 0.0;
        let out = ts::run(&Reverb, 48000.0, 2, &v, 4800, |ch, i| ((i + ch) as f32 * 0.01).sin() * 0.5);
        for (ch, b) in out.iter().enumerate() {
            for (i, &y) in b.iter().enumerate() {
                let x = ((i + ch) as f32 * 0.01).sin() * 0.5;
                assert!((y - x).abs() < 1e-6);
            }
        }
    }
}
