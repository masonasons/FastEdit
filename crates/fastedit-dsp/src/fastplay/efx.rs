//! FastPlay's "Advanced" reverb: the parameter set of the OpenAL EFX / EAX reverb, rendered by its own
//! network (port of fastplay/src/reverb/efx_reverb.{h,cpp}, with the glue and environment presets from
//! effect_chain.cpp).
//!
//! A reverb is two parts fed from one delay line after the input filters (gain, and shelves for gain_hf /
//! gain_lf):
//!
//!   early reflections  a tapped delay: four taps from reflections_delay on, spread wider as density grows,
//!                      each leaning to one side, then two more generations of the same taps through a 4 x 4
//!                      mix, each generation weaker by the decay time over its length. diffusion smears every
//!                      tap through two short allpasses. Level reflections_gain.
//!   late reverb        taken reflections_delay + late_reverb_delay after the input: an optional cyclic echo
//!                      (echo_time, echo_depth), four allpass diffusers (diffusion), then eight delay lines
//!                      mixed through an 8 x 8 matrix. The lines grow with density; each loses, per pass, what
//!                      makes the tail fall 60 dB in decay_time, and a low and a high shelf make the bands
//!                      around lf_reference and hf_reference fall in decay_time * decay_lf_ratio and
//!                      * decay_hf_ratio (the high ratio capped by the air absorption when decay_hf_limit is
//!                      set). The lines sway at modulation_time by modulation_depth. Level late_reverb_gain,
//!                      normalised so the level does not change with the decay time.
//!
//! Each part leaves through its pan vector (x is left/right), and everything through boost_db.
//!
//! Differences from the C++, all for live parameter changes on the audio thread (steady state output is
//! the same): parameters glide over 50 ms instead of jumping; every delay length (which density, diffusion,
//! the delays and the echo time move) and the modulation depth glide sample by sample, read at fractional
//! positions; filters that switch in and out (the input shelves, the lines' band filters, the echo) keep
//! running while out so they never restart from stale state; and decay_hf_limit is a 0..1 blend so the
//! toggle can glide too.

use super::dsp::{self, Biquad, BiquadType, Smoother};
use super::reverb::mix_gains;
use crate::{Category, Ctx, Effect, ParamSpec, Preset, Processor, Render};

const PI: f64 = std::f64::consts::PI;
const SPEED_OF_SOUND: f64 = 343.3; // m/s, for the air absorption limit on the HF decay

pub const LINES: usize = 8; // late network
pub const TAPS: usize = 4; // early reflections per generation
pub const DIFFUSERS: usize = 4; // late input allpasses

// ---- tuning ------------------------------------------------------------------------------------------------
// Times are at density 1; density shrinks them (size_scale). The generation loss, the diffuser gains, the
// onset and tail balance and the two levels were fitted in FastPlay so decay, smear and level measure like
// OpenAL Soft's rendering of the same settings.

// Early reflections: the first generation of taps (ms after reflections_delay) and the side each leans to.
const TAP_MS: [f32; TAPS] = [4.1, 8.9, 13.3, 19.7];
const TAP_LEFT: [bool; TAPS] = [true, false, false, true];
const LEAN_NEAR: f32 = 1.0;
const LEAN_FAR: f32 = 0.3;
// The two later generations: each tap again after this long (ms: a fixed part plus a part that scales with
// the room), mixed 4 x 4. The second generation is weaker by GEN_LOSS as well as by the decay.
const GEN_FIXED_MS: f32 = 7.0;
const GEN_MS: [[f32; TAPS]; 2] = [[11.9, 16.7, 22.9, 29.8], [28.9, 35.3, 41.9, 48.7]];
const GEN_LOSS: f32 = 0.5;
const GEN_OUT: [[[f32; TAPS]; 2]; 2] =
    [[[1., -1., 1., -1.], [1., 1., -1., -1.]], [[1., 1., -1., -1.], [1., -1., -1., 1.]]];
// Two allpasses smear each tap when diffusion is up.
const TAP_DIFF_MS: [[f32; 2]; TAPS] = [[0.9, 1.4], [1.1, 1.7], [1.3, 2.0], [1.6, 2.3]];
const TAP_DIFF_GAIN: f32 = 0.7;
// Late reverb: input diffusers (ms), the two onset taps (ms) and the eight lines (samples at 48 kHz, primes,
// 27 to 56 ms).
const DIFF_MS: [f32; DIFFUSERS] = [3.7, 5.9, 8.3, 12.7];
const DIFF_GAIN: f32 = 0.65;
// Onset taps (ms): at diffusion 0 two separate echoes, at diffusion 1 the smear from the start, offset a
// little between the sides to keep them apart.
const ONSET_MS: [[f32; 2]; 2] = [[12.0, 30.0], [0.0, 4.0]];
const LINE_TUNING: [i32; LINES] = [1277, 1439, 1601, 1777, 1979, 2203, 2447, 2711];
// The recirculating tail: fed this long (ms) after the onset starts, so it takes over as the onset dies
// away, and at this level against the onset (lower when diffusion is down).
const TAIL_START_MS: f32 = 75.0;
const TAIL_GAIN: f32 = 0.6;
const TAIL_GAIN_UNDIFFUSED: f32 = 0.8; // times TAIL_GAIN at diffusion 0
// Modulation depth 1 swings the pitch of the tail this much either way (0.3 %, about 5 cents).
const MOD_PITCH: f64 = 0.003;
const MOD_MAX_SECONDS: f64 = MOD_PITCH * 4.0 / (2.0 * PI); // the excursion at the longest period

// ---- hard limits ---------------------------------------------------------------------------------------------
// FastEdit lets typed values go past the EFX ranges; every buffer is sized for these.
const DENSITY_MAX: f32 = 8.0; // twice the size of the largest EFX room
const SIZE_MAX: f32 = 2.0; // size_scale(DENSITY_MAX)
const DECAY_MIN: f32 = 0.05;
const DECAY_MAX: f32 = 30.0;
const HF_RATIO_MIN: f32 = 0.05;
const HF_RATIO_MAX: f32 = 5.0;
const REFLECTIONS_GAIN_MAX: f32 = 16.0; // +24 dB
const LATE_GAIN_MAX: f32 = 32.0; // +30 dB
const REFLECTIONS_DELAY_MAX: f32 = 2.0; // s
const LATE_DELAY_MAX: f32 = 1.0; // s
const ECHO_TIME_MIN: f32 = 0.01; // s
const ECHO_TIME_MAX: f32 = 2.0; // s
const ECHO_DEPTH_MAX: f32 = 2.0;
const MOD_TIME_MIN: f32 = 0.01; // s
const MOD_TIME_MAX: f32 = 20.0; // s
const MOD_DEPTH_MAX: f32 = 10.0;
// The excursion at the deepest, slowest modulation (the lines' own length caps it further).
const MOD_LIMIT_SECONDS: f64 = MOD_PITCH * MOD_DEPTH_MAX as f64 * MOD_TIME_MAX as f64 / (2.0 * PI);
// The tail's own treble loss at 8 kHz (in 1 / decay seconds), on top of decay_hf_ratio.
const TREBLE_PER_SECOND: f64 = 0.22;
// Left and right leave with a correlation of 0.5, like a diffuse field on two speakers.
const WIDTH_MIX: f32 = 0.268;
const EARLY_WIDTH_MIX: f32 = 0.08; // the reflections, already apart by their lean, take less
// Levels against a centred dry sound, fitted to OpenAL Soft's output (boost 0).
const EARLY_LEVEL: f32 = 0.69;
const LATE_LEVEL: f32 = 1.0;
// The input shelves' Q, FastPlay's literal (not quite 1 / sqrt 2).
#[allow(clippy::approx_constant)]
const SHELF_Q: f32 = 0.7071;

// Every length scales with the cube root of density: density stands for the room's volume, lengths for
// its size.
fn size_scale(density: f32) -> f32 {
    density.cbrt().max(0.1)
}

fn next_pow2(v: i32) -> i32 {
    (v.max(1) as u32).next_power_of_two() as i32
}
fn ms_to_samples(ms: f64, rate: i32) -> i32 {
    ((ms * rate as f64 / 1000.0).round() as i32).max(1)
}
/// Gain per `samples` for a 60 dB fall in `seconds`.
fn decay_gain(samples: f64, seconds: f64, rate: i32) -> f64 {
    10f64.powf(-3.0 * samples / (seconds * rate as f64))
}

/// Coefficient a of the one pole lowpass (1 - a) / (1 - a z^-1) whose gain at w (radians) is r (< 1).
fn onepole_for_gain(r: f64, w: f64) -> f32 {
    if r >= 0.99999 {
        return 0.0;
    }
    let r = r.max(1e-6);
    let c = w.min(PI * 0.95).cos();
    let r2 = r * r;
    let b = 1.0 - r2 * c;
    let k = 1.0 - r2;
    let a = (b - (b * b - k * k).max(0.0).sqrt()) / k;
    a.clamp(0.0, 0.9999) as f32
}

#[inline]
fn hadamard4(v: &mut [f32; TAPS]) {
    let (a, b, c, d) = (v[0] + v[1], v[0] - v[1], v[2] + v[3], v[2] - v[3]);
    v[0] = (a + c) * 0.5;
    v[1] = (b + d) * 0.5;
    v[2] = (a - c) * 0.5;
    v[3] = (b - d) * 0.5;
}

/// An 8 x 8 skew symmetric matrix of +-1 off the diagonal whose rows are orthogonal (S S^T = 7 I), by
/// Paley's construction over the integers mod 7: row and column 0 border the quadratic residue pattern.
fn skew8() -> [[f32; 8]; 8] {
    let chi = |x: i32| {
        let x = x.rem_euclid(7);
        if x == 0 {
            0
        } else if x == 1 || x == 2 || x == 4 {
            1
        } else {
            -1
        }
    };
    std::array::from_fn(|i| {
        std::array::from_fn(|j| {
            let (i, j) = (i as i32, j as i32);
            (if i == j {
                0
            } else if i == 0 {
                1
            } else if j == 0 {
                -1
            } else {
                chi(j - i)
            }) as f32
        })
    })
}

/// Left/right gains of a part leaving through `pan` (EFX pan vector: x right, magnitude 0 = all around,
/// 1 = from that direction), with the width mix folded in. { ll, lr, rl, rr }: out_l = ll * l + lr * r.
fn output_mix(pan: &[f32; 3], level: f32, width_mix: f32) -> [f32; 4] {
    let mag = (pan[0] * pan[0] + pan[1] * pan[1] + pan[2] * pan[2]).sqrt().min(1.0);
    let x = if mag > 1e-6 { dsp::clampf(pan[0] / mag, -1.0, 1.0) } else { 0.0 };
    // Focused: the mono sum, constant power panned to x (unity each side at the centre).
    let theta = (x as f64 + 1.0) * PI / 4.0;
    let gl = (theta.cos() * 2f64.sqrt()) as f32;
    let gr = (theta.sin() * 2f64.sqrt()) as f32;
    let f = mag * std::f32::consts::FRAC_1_SQRT_2;
    let p = [(1.0 - mag) + f * gl, f * gl, f * gr, (1.0 - mag) + f * gr];
    // Width: each side takes a little of the other.
    let wn = 1.0 / (1.0 + width_mix * width_mix).sqrt();
    let w = [wn, width_mix * wn, width_mix * wn, wn];
    [
        level * (p[0] * w[0] + p[1] * w[2]),
        level * (p[0] * w[1] + p[1] * w[3]),
        level * (p[2] * w[0] + p[3] * w[2]),
        level * (p[2] * w[1] + p[3] * w[3]),
    ]
}

/// The EFX reverb's settings (FastPlay's EfxReverbParams).
#[derive(Debug, Clone, Copy)]
pub struct EfxReverbParams {
    // EFX ranges, then (in brackets) FastEdit's hard limits where they go further.
    pub density: f32,                // 0 .. 1 [8]
    pub diffusion: f32,              // 0 .. 1
    pub gain: f32,                   // 0 .. 1
    pub gain_hf: f32,                // 0 .. 1
    pub gain_lf: f32,                // 0 .. 1
    pub decay_time: f32,             // 0.1 .. 20 s [0.05 .. 30]
    pub decay_hf_ratio: f32,         // 0.1 .. 2 [0.05 .. 5]
    pub decay_lf_ratio: f32,         // 0.1 .. 2
    pub reflections_gain: f32,       // 0 .. 3.16 [16]
    pub reflections_delay: f32,      // 0 .. 0.3 s [2]
    pub reflections_pan: [f32; 3],   //
    pub late_reverb_gain: f32,       // 0 .. 10 [32]
    pub late_reverb_delay: f32,      // 0 .. 0.1 s [1]
    pub late_reverb_pan: [f32; 3],   //
    pub echo_time: f32,              // 0.075 .. 0.25 s [0.01 .. 2]
    pub echo_depth: f32,             // 0 .. 1 [2]
    pub modulation_time: f32,        // 0.04 .. 4 s [0.01 .. 20]
    pub modulation_depth: f32,       // 0 .. 1 [10]
    pub air_absorption_gain_hf: f32, // 0.892 .. 1
    pub hf_reference: f32,           // 1000 .. 20000 Hz
    pub lf_reference: f32,           // 20 .. 1000 Hz
    pub room_rolloff_factor: f32,    // 0 .. 10 (a per source distance setting in EFX; kept, not used here)
    /// 1 = on, 0 = off; values between blend the two (used while the setting glides).
    pub decay_hf_limit: f32,
    pub boost_db: f32, // -24 .. 24 dB on the whole output (OpenAL Soft's [reverb] boost)
}

impl Default for EfxReverbParams {
    fn default() -> Self {
        Self {
            density: 1.0,
            diffusion: 1.0,
            gain: 0.32,
            gain_hf: 0.89,
            gain_lf: 1.0,
            decay_time: 1.49,
            decay_hf_ratio: 0.83,
            decay_lf_ratio: 1.0,
            reflections_gain: 0.05,
            reflections_delay: 0.007,
            reflections_pan: [0.0; 3],
            late_reverb_gain: 1.26,
            late_reverb_delay: 0.011,
            late_reverb_pan: [0.0; 3],
            echo_time: 0.25,
            echo_depth: 0.0,
            modulation_time: 0.25,
            modulation_depth: 0.0,
            air_absorption_gain_hf: 0.994,
            hf_reference: 5000.0,
            lf_reference: 250.0,
            room_rolloff_factor: 0.0,
            decay_hf_limit: 1.0,
            boost_db: 0.0,
        }
    }
}

impl EfxReverbParams {
    /// The EFX "Generic" environment (OpenAL Soft's efx-presets.h), which FastPlay's glue starts from.
    pub fn generic() -> Self {
        Self {
            density: 1.0,
            diffusion: 1.0,
            gain: 0.3162,
            gain_hf: 0.8913,
            gain_lf: 1.0,
            decay_time: 1.49,
            decay_hf_ratio: 0.83,
            decay_lf_ratio: 1.0,
            reflections_gain: 0.05,
            reflections_delay: 0.007,
            reflections_pan: [0.0; 3],
            late_reverb_gain: 1.2589,
            late_reverb_delay: 0.011,
            late_reverb_pan: [0.0; 3],
            echo_time: 0.25,
            echo_depth: 0.0,
            modulation_time: 0.25,
            modulation_depth: 0.0,
            air_absorption_gain_hf: 0.9943,
            hf_reference: 5000.0,
            lf_reference: 250.0,
            room_rolloff_factor: 0.0,
            decay_hf_limit: 1.0,
            boost_db: 0.0,
        }
    }
}

/// A power of two ring buffer.
struct Delay {
    buf: Vec<f32>,
    mask: i32,
    write: i32,
}

impl Delay {
    fn new(max_delay: i32) -> Self {
        let size = next_pow2(max_delay + 2);
        Delay { buf: vec![0.0; size as usize], mask: size - 1, write: 0 }
    }
    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.write = 0;
    }
    #[inline]
    fn push(&mut self, v: f32) {
        self.buf[self.write as usize] = v;
        self.write = (self.write + 1) & self.mask;
    }
    /// The sample written `delay` pushes ago (1 = the last one).
    #[inline]
    fn tap(&self, delay: i32) -> f32 {
        self.buf[((self.write - delay) & self.mask) as usize]
    }
    /// Linear interpolation between taps; exactly `tap` at whole delays.
    #[inline]
    fn tap_frac(&self, delay: f32) -> f32 {
        let i0 = delay as i32;
        let frac = delay - i0 as f32;
        let y0 = self.tap(i0);
        if frac == 0.0 { y0 } else { y0 + (self.tap(i0 + 1) - y0) * frac }
    }
}

/// A delay length in samples: the whole number FastPlay computes, and the position gliding to it.
#[derive(Clone, Copy, Default)]
struct Len {
    n: i32,
    pos: Smoother,
}

impl Len {
    fn set(&mut self, n: i32, ramp: i32) {
        self.n = n;
        self.pos.set_target(n as f32, ramp);
    }
    #[inline]
    fn next(&mut self) -> f32 {
        self.pos.next()
    }
    fn snap(&mut self) {
        self.pos.reset(self.n as f32);
    }
}

/// Schroeder allpass of a variable length within its buffer.
struct Allpass {
    d: Delay,
    len: Len,
    gain: f32,
}

impl Allpass {
    fn new(max_delay: i32) -> Self {
        Allpass { d: Delay::new(max_delay), len: Len::default(), gain: 0.0 }
    }
    #[inline]
    fn process(&mut self, input: f32) -> f32 {
        let z = self.d.tap_frac(self.len.next().max(1.0));
        let v = dsp::undenormal(input + z * self.gain);
        self.d.push(v);
        z - v * self.gain
    }
}

struct Line {
    d: Delay,
    len: Len,          // samples
    gain: f32,         // mid band gain per pass
    hf_coef: f32,      // one pole lowpass coefficient when the treble dies faster
    hf_lift: bool,     // or a first order high shelf when it dies slower
    hf_b0: f32,
    hf_b1: f32,
    hf_a1: f32,
    hf_x1: f32, // last input and output of the treble filter, kept whichever form it takes
    hf_y1: f32,
    lf_b0: f32, // first order low shelf for decay_lf_ratio
    lf_b1: f32,
    lf_a1: f32,
    lf_x1: f32,
    lf_y1: f32,
    mod_sin: f32,
    mod_cos: f32,
}

impl Line {
    fn new(max_delay: i32) -> Self {
        Line {
            d: Delay::new(max_delay),
            len: Len::default(),
            gain: 0.0,
            hf_coef: 0.0,
            hf_lift: false,
            hf_b0: 1.0,
            hf_b1: 0.0,
            hf_a1: 0.0,
            hf_x1: 0.0,
            hf_y1: 0.0,
            lf_b0: 1.0,
            lf_b1: 0.0,
            lf_a1: 0.0,
            lf_x1: 0.0,
            lf_y1: 0.0,
            mod_sin: 0.0,
            mod_cos: 1.0,
        }
    }
}

/// The EFX model reverb (FastPlay's `fastplay::audio::EfxReverb`). All buffers are allocated by
/// [`EfxReverb::new`]; nothing after that allocates.
pub struct EfxReverb {
    rate: i32,
    p: EfxReverbParams,
    idle: bool,
    silent_frames: i32,
    quiet_frames: i32,
    settle_frames: i32,

    shelf_hf: Biquad,
    shelf_lf: Biquad,
    use_hf_shelf: bool,
    use_lf_shelf: bool,
    input: Delay,
    // early reflections
    tap_delay: [Len; TAPS],
    er_diff: [[Allpass; 2]; TAPS],
    er_gen: [[Delay; TAPS]; 2],
    er_len: [[Len; TAPS]; 2],
    er_gen_gain: [[f32; TAPS]; 2],
    // late reverb
    late_delay: Len,
    echo: Delay,
    echo_len: Len,
    echo_fb: f32,
    echo_mix: f32,
    echo_norm: f32,
    diff: [Allpass; DIFFUSERS],
    onset: Delay, // the diffused input, tapped twice to start the late reverb
    onset_len: [Len; 2],
    tail_start: Len, // where the lines are fed from
    lines: [Line; LINES],
    mix: [[f32; LINES]; LINES], // feedback matrix: diffusion turns it from a ring into a full mix
    inject_gain: [f32; LINES],  // how the input enters the lines
    tail_gain: f32,             // the recirculating tail against the onset
    raw_mix: f32,
    diffused_mix: f32,
    mod_depth: Smoother, // samples
    mod_step_sin: f32,
    mod_step_cos: f32,
    lf_on: bool,
    // Output mixes: (left, right) of each part to (left, right) out, gains, pan and width folded in.
    early_mix: [Smoother; 4],
    late_mix: [Smoother; 4],
}

#[allow(dead_code)] // params()/idle() kept from FastPlay's engine API
impl EfxReverb {
    /// FastPlay's `init`: allocate everything for `sample_rate`.
    pub fn new(sample_rate: i32) -> Self {
        let rate = sample_rate.max(1);
        let ms = rate as f64 / 1000.0;
        let size = SIZE_MAX as f64;
        let mod_max = (MOD_LIMIT_SECONDS * rate as f64) as i32 + 2;
        let mut r = EfxReverb {
            rate,
            p: EfxReverbParams::default(),
            idle: true,
            silent_frames: 0,
            quiet_frames: 0,
            settle_frames: 0,
            shelf_hf: Biquad::default(),
            shelf_lf: Biquad::default(),
            use_hf_shelf: false,
            use_lf_shelf: false,
            input: Delay::new(
                (((REFLECTIONS_DELAY_MAX + LATE_DELAY_MAX) as f64 * 1000.0 + TAP_MS[TAPS - 1] as f64 * size) * ms) as i32
                    + 4,
            ),
            tap_delay: [Len::default(); TAPS],
            er_diff: std::array::from_fn(|k| {
                std::array::from_fn(|j| Allpass::new((TAP_DIFF_MS[k][j] as f64 * size * ms) as i32 + 2))
            }),
            er_gen: std::array::from_fn(|g| {
                std::array::from_fn(|k| Delay::new(((GEN_FIXED_MS as f64 + GEN_MS[g][k] as f64 * size) * ms) as i32 + 2))
            }),
            er_len: [[Len::default(); TAPS]; 2],
            er_gen_gain: [[0.0; TAPS]; 2],
            late_delay: Len::default(),
            echo: Delay::new((ECHO_TIME_MAX as f64 * rate as f64) as i32 + 2),
            echo_len: Len::default(),
            echo_fb: 0.0,
            echo_mix: 0.0,
            echo_norm: 1.0,
            diff: std::array::from_fn(|i| Allpass::new((DIFF_MS[i] as f64 * size * ms) as i32 + 2)),
            onset: Delay::new((ONSET_MS[0][1].max(TAIL_START_MS) as f64 * size * ms) as i32 + 2),
            onset_len: [Len::default(); 2],
            tail_start: Len::default(),
            lines: std::array::from_fn(|i| {
                Line::new((LINE_TUNING[i] as f64 * rate as f64 / 48000.0 * size) as i32 + mod_max + 2)
            }),
            mix: [[0.0; LINES]; LINES],
            inject_gain: [0.0; LINES],
            tail_gain: 0.0,
            raw_mix: 0.0,
            diffused_mix: 1.0,
            mod_depth: Smoother::new(0.0),
            mod_step_sin: 0.0,
            mod_step_cos: 1.0,
            lf_on: false,
            early_mix: [Smoother::new(0.0); 4],
            late_mix: [Smoother::new(0.0); 4],
        };
        r.reset();
        r.update_derived(0);
        r.snap();
        r
    }

    pub fn params(&self) -> &EfxReverbParams {
        &self.p
    }

    /// True when the tail has decayed to silence and there was no recent input.
    pub fn idle(&self) -> bool {
        self.idle
    }

    /// Clear the delay lines and filters (FastPlay's `reset`).
    pub fn reset(&mut self) {
        self.input.clear();
        self.echo.clear();
        self.onset.clear();
        for a in self.er_diff.iter_mut().flatten() {
            a.d.clear();
        }
        for d in self.er_gen.iter_mut().flatten() {
            d.clear();
        }
        for d in self.diff.iter_mut() {
            d.d.clear();
        }
        for (i, l) in self.lines.iter_mut().enumerate() {
            l.d.clear();
            l.hf_x1 = 0.0;
            l.hf_y1 = 0.0;
            l.lf_x1 = 0.0;
            l.lf_y1 = 0.0;
            // Every line sways from its own point of the cycle.
            let phase = 2.0 * PI * i as f64 / LINES as f64;
            l.mod_sin = phase.sin() as f32;
            l.mod_cos = phase.cos() as f32;
        }
        self.shelf_hf.reset();
        self.shelf_lf.reset();
        self.silent_frames = 0;
        self.quiet_frames = 0;
        self.idle = true;
    }

    /// Jump every internal glide (delay lengths, modulation depth, output gains) to its target.
    pub fn snap(&mut self) {
        let lens = self
            .tap_delay
            .iter_mut()
            .chain(self.er_diff.iter_mut().flatten().map(|a| &mut a.len))
            .chain(self.er_len.iter_mut().flatten())
            .chain(std::iter::once(&mut self.late_delay))
            .chain(std::iter::once(&mut self.echo_len))
            .chain(self.diff.iter_mut().map(|a| &mut a.len))
            .chain(self.onset_len.iter_mut())
            .chain(std::iter::once(&mut self.tail_start))
            .chain(self.lines.iter_mut().map(|l| &mut l.len));
        for l in lens {
            l.snap();
        }
        for s in self.early_mix.iter_mut().chain(self.late_mix.iter_mut()).chain(std::iter::once(&mut self.mod_depth)) {
            s.reset(s.target());
        }
    }

    /// Apply new settings. `ramp` is how many samples the delay lengths and modulation depth take to glide
    /// to their new values (0 jumps). Realtime safe.
    pub fn set_params(&mut self, input: &EfxReverbParams, ramp: i32) {
        let mut p = *input;
        p.density = dsp::clampf(p.density, 0.0, DENSITY_MAX);
        p.diffusion = dsp::clampf(p.diffusion, 0.0, 1.0);
        p.gain = dsp::clampf(p.gain, 0.0, 1.0);
        p.gain_hf = dsp::clampf(p.gain_hf, 0.0, 1.0);
        p.gain_lf = dsp::clampf(p.gain_lf, 0.0, 1.0);
        p.decay_time = dsp::clampf(p.decay_time, DECAY_MIN, DECAY_MAX);
        p.decay_hf_ratio = dsp::clampf(p.decay_hf_ratio, HF_RATIO_MIN, HF_RATIO_MAX);
        p.decay_lf_ratio = dsp::clampf(p.decay_lf_ratio, 0.1, 2.0);
        p.reflections_gain = dsp::clampf(p.reflections_gain, 0.0, REFLECTIONS_GAIN_MAX);
        p.reflections_delay = dsp::clampf(p.reflections_delay, 0.0, REFLECTIONS_DELAY_MAX);
        p.late_reverb_gain = dsp::clampf(p.late_reverb_gain, 0.0, LATE_GAIN_MAX);
        p.late_reverb_delay = dsp::clampf(p.late_reverb_delay, 0.0, LATE_DELAY_MAX);
        p.echo_time = dsp::clampf(p.echo_time, ECHO_TIME_MIN, ECHO_TIME_MAX);
        p.echo_depth = dsp::clampf(p.echo_depth, 0.0, ECHO_DEPTH_MAX);
        p.modulation_time = dsp::clampf(p.modulation_time, MOD_TIME_MIN, MOD_TIME_MAX);
        p.modulation_depth = dsp::clampf(p.modulation_depth, 0.0, MOD_DEPTH_MAX);
        p.air_absorption_gain_hf = dsp::clampf(p.air_absorption_gain_hf, 0.892, 1.0);
        p.hf_reference = dsp::clampf(p.hf_reference, 1000.0, 20000.0);
        p.lf_reference = dsp::clampf(p.lf_reference, 20.0, 1000.0);
        p.room_rolloff_factor = dsp::clampf(p.room_rolloff_factor, 0.0, 10.0);
        p.decay_hf_limit = dsp::clampf(p.decay_hf_limit, 0.0, 1.0);
        p.boost_db = dsp::clampf(p.boost_db, -24.0, 24.0);
        for i in 0..3 {
            p.reflections_pan[i] = dsp::clampf(p.reflections_pan[i], -1.0, 1.0);
            p.late_reverb_pan[i] = dsp::clampf(p.late_reverb_pan[i], -1.0, 1.0);
        }
        self.p = p;
        self.update_derived(ramp);
    }

    fn update_derived(&mut self, ramp: i32) {
        let p = self.p;
        let rate_i = self.rate;
        let rate = rate_i as f32;
        let t_mid = p.decay_time as f64;
        let size = size_scale(p.density);

        // Input shelves: gain_hf is the gain at hf_reference, going on down to its square above (gain_lf
        // likewise). Set (and run) even while unused, so switching one in starts from live state.
        self.use_hf_shelf = p.gain_hf < 0.9999;
        self.shelf_hf.set(
            BiquadType::HighShelf,
            p.hf_reference.min(rate * 0.45),
            SHELF_Q,
            40.0 * p.gain_hf.max(1e-3).log10(),
            rate,
        );
        self.use_lf_shelf = p.gain_lf < 0.9999;
        self.shelf_lf.set(BiquadType::LowShelf, p.lf_reference, SHELF_Q, 40.0 * p.gain_lf.max(1e-3).log10(), rate);

        // Early reflections.
        let pre = (p.reflections_delay * rate).round() as i32;
        for k in 0..TAPS {
            self.tap_delay[k].set(pre + ms_to_samples((TAP_MS[k] * size) as f64, rate_i), ramp);
            for j in 0..2 {
                self.er_diff[k][j].len.set(ms_to_samples((TAP_DIFF_MS[k][j] * size) as f64, rate_i), ramp);
                self.er_diff[k][j].gain = TAP_DIFF_GAIN * p.diffusion;
            }
            for g in 0..2 {
                let len = ms_to_samples((GEN_FIXED_MS + GEN_MS[g][k] * size) as f64, rate_i);
                self.er_len[g][k].set(len, ramp);
                self.er_gen_gain[g][k] =
                    (decay_gain(len as f64, t_mid, rate_i) * if g == 0 { GEN_LOSS as f64 } else { 1.0 }) as f32;
            }
        }

        // Late reverb: echo, diffusers, onset.
        self.late_delay.set((((p.reflections_delay + p.late_reverb_delay) * rate).round() as i32).max(1), ramp);
        let echo_len = ((p.echo_time * rate).round() as i32).max(1);
        self.echo_len.set(echo_len, ramp);
        self.echo_fb = decay_gain(echo_len as f64, t_mid, rate_i) as f32;
        self.echo_mix = p.echo_depth;
        self.echo_norm = 1.0
            / (1.0 + self.echo_mix * self.echo_mix / (1.0 - self.echo_fb * self.echo_fb).max(1e-3)).sqrt();
        for d in self.diff.iter_mut().zip(DIFF_MS) {
            d.0.len.set(ms_to_samples((d.1 * size) as f64, rate_i), ramp);
            d.0.gain = DIFF_GAIN * p.diffusion;
        }
        // Diffusion sets how long the allpasses smear, and crossfades each part between its plain taps and
        // their smeared version (at equal power), so at 0 nothing is smeared.
        self.raw_mix = (1.0 - p.diffusion).sqrt();
        self.diffused_mix = p.diffusion.sqrt();
        let tail_start = ms_to_samples((TAIL_START_MS * size) as f64, rate_i) + 1;
        self.tail_start.set(tail_start, ramp);
        for c in 0..2 {
            let onset_ms = dsp::lerp(ONSET_MS[0][c], ONSET_MS[1][c], p.diffusion) * size * rate;
            self.onset_len[c].set(((onset_ms as f64 / 1000.0).round() as i32).max(1) + 1, ramp);
        }

        // The lines. Band decay times: the HF one limited by what the air lets through when decay_hf_limit
        // is set.
        let mut t_hf = t_mid * p.decay_hf_ratio as f64;
        if p.decay_hf_limit > 0.0 && p.air_absorption_gain_hf < 1.0 {
            let db_per_second = -20.0 * (p.air_absorption_gain_hf as f64).log10() * SPEED_OF_SOUND;
            let limited = t_hf.min(60.0 / db_per_second);
            t_hf = if p.decay_hf_limit >= 1.0 { limited } else { t_hf + (limited - t_hf) * p.decay_hf_limit as f64 };
        }
        // The tail also loses treble on its own, rising with the square of frequency, as air takes it.
        let hf_ref = p.hf_reference.min(rate * 0.45);
        let hf_khz = hf_ref as f64 / 1000.0;
        t_hf = 1.0 / (1.0 / t_hf + TREBLE_PER_SECOND * (hf_khz / 8.0) * (hf_khz / 8.0));
        let t_lf = t_mid * p.decay_lf_ratio as f64;
        let w_hf = 2.0 * PI * hf_ref as f64 / rate_i as f64;
        let mod_max = (MOD_MAX_SECONDS * rate_i as f64) as i32;
        let mod_limit = (MOD_LIMIT_SECONDS * rate_i as f64) as i32;
        let mut mean_len = 0.0f64;
        self.lf_on = (p.decay_lf_ratio - 1.0).abs() > 1e-4;
        let mut shortest = 1 << 30;
        for (i, l) in self.lines.iter_mut().enumerate() {
            let length = ((LINE_TUNING[i] as f64 * (rate_i as f64 / 48000.0) * size as f64).round() as i32).max(16);
            l.len.set(length, ramp);
            shortest = shortest.min(length);
            mean_len += length as f64;
            let g = decay_gain(length as f64, t_mid, rate_i);
            l.gain = g as f32;
            let r_hf = decay_gain(length as f64, t_hf, rate_i) / g;
            if r_hf <= 1.0 {
                l.hf_lift = false;
                l.hf_coef = onepole_for_gain(r_hf, w_hf);
            } else {
                // HF dies slower than the mids: a first order high shelf with r_hf at hf_reference, its
                // midpoint, and r_hf^2 above, held below unity loop gain.
                l.hf_lift = true;
                l.hf_coef = 0.0;
                let shelf = (r_hf * r_hf).min(0.995 / g);
                let fp = (shelf.sqrt() * hf_ref as f64).min(rate as f64 * 0.45);
                let k = (PI * fp / rate_i as f64).tan();
                l.hf_b0 = ((shelf + k) / (1.0 + k)) as f32;
                l.hf_b1 = ((k - shelf) / (1.0 + k)) as f32;
                l.hf_a1 = ((k - 1.0) / (1.0 + k)) as f32;
            }
            // The low band likewise: a first order low shelf with r_lf at lf_reference, its midpoint, and
            // r_lf^2 below.
            let r_lf = decay_gain(length as f64, t_lf, rate_i) / g;
            let shelf = (r_lf * r_lf).min(0.995 / g);
            let k = (PI * p.lf_reference as f64 / shelf.sqrt() / rate_i as f64).tan();
            l.lf_b0 = ((1.0 + shelf * k) / (1.0 + k)) as f32;
            l.lf_b1 = ((shelf * k - 1.0) / (1.0 + k)) as f32;
            l.lf_a1 = ((k - 1.0) / (1.0 + k)) as f32;
        }
        mean_len /= LINES as f64;
        let depth = p.modulation_depth as f64 * MOD_PITCH * p.modulation_time as f64 * rate_i as f64 / (2.0 * PI);
        // FastPlay's cap (whole samples) up to its own deepest setting, exactly as there; past that the excess
        // carries on from it, continuously, up to what the lines hold.
        let depth = depth.min(mod_max as f64) + (depth - MOD_MAX_SECONDS * rate_i as f64).max(0.0);
        let depth = depth.min(mod_limit.min(shortest - 4) as f64);
        self.mod_depth.set_target(depth as f32, ramp);
        let step = 2.0 * PI / (p.modulation_time as f64 * rate_i as f64);
        self.mod_step_sin = step.sin() as f32;
        self.mod_step_cos = step.cos() as f32;

        // Feedback: each line feeds the next (a ring, one echo at a time: diffusion 0) turned towards a full
        // mix, the skew Hadamard matrix (I + S) / sqrt(8), as diffusion rises. cos(t) I + sin(t) S / sqrt(7)
        // stays orthogonal all the way, so diffusion changes the echo density and not the decay. The input
        // likewise goes from one line to all of them.
        let skew = skew8();
        let theta = p.diffusion as f64 * (1.0 / 8f64.sqrt()).acos();
        let cs = theta.cos() as f32;
        let sn = (theta.sin() / 7f64.sqrt()) as f32;
        for (i, row) in self.mix.iter_mut().enumerate() {
            let from = (i + LINES - 1) % LINES; // the ring: line i hears line i - 1
            for (j, m) in row.iter_mut().enumerate() {
                *m = (if from == j { cs } else { 0.0 }) + sn * skew[from][j];
            }
        }
        let mut norm = 0.0f64;
        let d = p.diffusion as f64;
        for (i, g) in self.inject_gain.iter_mut().enumerate() {
            *g = (d / 8f64.sqrt() + if i == 0 { 1.0 - d } else { 0.0 }) as f32;
            norm += *g as f64 * *g as f64;
        }
        // The feed starts the tail where the onset's decay would have brought it by then.
        let feed_gain = decay_gain(tail_start as f64, t_mid, rate_i);
        for g in self.inject_gain.iter_mut() {
            *g = (*g as f64 / norm.sqrt() * feed_gain) as f32;
        }

        // The late level: the onset plus a tail whose energy grows with the decay time as g^2 / (1 - g^2)
        // for the mean pass, normalised to the same total whatever the decay (reckoning the decay as the
        // geometric mean of the mid and treble decay times).
        let gm = decay_gain(mean_len, (t_mid * t_hf).sqrt(), rate_i);
        self.tail_gain = TAIL_GAIN * dsp::lerp(TAIL_GAIN_UNDIFFUSED, 1.0, p.diffusion);
        let tg = self.tail_gain as f64;
        let late_norm = (1.0 / (1.0 + tg * tg * feed_gain * feed_gain * 0.5 * gm * gm / (1.0 - gm * gm)).sqrt()) as f32;

        // Outputs.
        let out = p.gain * dsp::db_to_gain(p.boost_db);
        let gain_ramp = rate_i / 50;
        let m = output_mix(&p.reflections_pan, out * p.reflections_gain * EARLY_LEVEL, EARLY_WIDTH_MIX);
        for (s, v) in self.early_mix.iter_mut().zip(m) {
            s.set_target(v, gain_ramp);
        }
        let m = output_mix(&p.late_reverb_pan, out * p.late_reverb_gain * LATE_LEVEL * late_norm, WIDTH_MIX);
        for (s, v) in self.late_mix.iter_mut().zip(m) {
            s.set_target(v, gain_ramp);
        }

        // The longest way through, for going idle: input delay, the taps and their generations, the echo
        // (always, as it keeps running here), the diffusers, the onset and the longest line.
        let mut er_path = 0;
        for k in 0..TAPS {
            er_path = er_path.max(
                self.tap_delay[k].n
                    + self.er_diff[k][0].len.n
                    + self.er_diff[k][1].len.n
                    + self.er_len[0][k].n
                    + self.er_len[1][k].n,
            );
        }
        let mut late_path = self.late_delay.n
            + self.echo_len.n
            + self.onset_len[0].n.max(self.onset_len[1].n).max(self.tail_start.n);
        late_path += self.diff.iter().map(|d| d.len.n).sum::<i32>();
        late_path += self.lines[LINES - 1].len.n + depth as i32 + 2;
        self.settle_frames = er_path.max(late_path);
    }

    /// out_l/out_r += wet. The input is summed to mono. All four slices must be the same length.
    pub fn process(&mut self, in_l: &[f32], in_r: &[f32], out_l: &mut [f32], out_r: &mut [f32]) {
        let frames = in_l.len().min(in_r.len()).min(out_l.len()).min(out_r.len());
        let in_peak = (0..frames).fold(0.0f32, |m, i| m.max(in_l[i].abs()).max(in_r[i].abs()));
        if in_peak > 1e-7 {
            self.idle = false;
            self.silent_frames = 0;
        } else {
            self.silent_frames = (self.silent_frames + frames as i32).min(1 << 30);
            if self.idle {
                return;
            }
        }

        let mut modulated = false;
        let mut tail_peak = 0.0f32;
        let mut y = [0.0f32; LINES];
        for n in 0..frames {
            let mut x = (in_l[n] + in_r[n]) * 0.5;
            let shelved = self.shelf_hf.process(x);
            if self.use_hf_shelf {
                x = shelved;
            }
            let shelved = self.shelf_lf.process(x);
            if self.use_lf_shelf {
                x = shelved;
            }
            self.input.push(x);

            // Early reflections: the taps, smeared, then two more generations of them.
            let (mut el, mut er) = (0.0f32, 0.0f32);
            let mut a = [0.0f32; TAPS];
            let mut b = [0.0f32; TAPS];
            for k in 0..TAPS {
                let raw = self.input.tap_frac(self.tap_delay[k].next() + 1.0);
                let smeared = self.er_diff[k][0].process(raw);
                let t = raw * self.raw_mix + self.er_diff[k][1].process(smeared) * self.diffused_mix;
                a[k] = t;
                if TAP_LEFT[k] {
                    el += t * LEAN_NEAR;
                    er += t * LEAN_FAR;
                } else {
                    el += t * LEAN_FAR;
                    er += t * LEAN_NEAR;
                }
                b[k] = self.er_gen[0][k].tap_frac(self.er_len[0][k].next()) * self.er_gen_gain[0][k];
                let c = self.er_gen[1][k].tap_frac(self.er_len[1][k].next()) * self.er_gen_gain[1][k];
                el += b[k] * GEN_OUT[0][0][k] + c * GEN_OUT[1][0][k];
                er += b[k] * GEN_OUT[0][1][k] + c * GEN_OUT[1][1][k];
            }
            hadamard4(&mut a);
            hadamard4(&mut b);
            for k in 0..TAPS {
                self.er_gen[0][k].push(a[k]);
                self.er_gen[1][k].push(b[k]);
            }

            // Late reverb: echo, diffusers, the onset taps, then the lines. The echo runs even at depth 0
            // (where it adds nothing), so turning it up does not bring back stale echoes.
            let mut u = self.input.tap_frac(self.late_delay.next() + 1.0);
            let w = self.echo.tap_frac(self.echo_len.next());
            self.echo.push(dsp::undenormal(u + self.echo_fb * w));
            if self.echo_mix > 0.0 {
                u = (u + self.echo_mix * w) * self.echo_norm;
            }
            let mut smeared = u;
            for d in self.diff.iter_mut() {
                smeared = d.process(smeared);
            }
            u = u * self.raw_mix + smeared * self.diffused_mix;
            self.onset.push(u);
            let mut ol = self.onset.tap_frac(self.onset_len[0].next());
            let mut orr = self.onset.tap_frac(self.onset_len[1].next());
            let feed = self.onset.tap_frac(self.tail_start.next());
            let (mut tl, mut tr) = (0.0f32, 0.0f32);
            let depth = self.mod_depth.next();
            let modulate = depth > 0.0;
            modulated |= modulate;
            for (i, l) in self.lines.iter_mut().enumerate() {
                let len = l.len.next();
                let mut v = if modulate {
                    let s = l.mod_sin * self.mod_step_cos + l.mod_cos * self.mod_step_sin;
                    l.mod_cos = l.mod_cos * self.mod_step_cos - l.mod_sin * self.mod_step_sin;
                    l.mod_sin = s;
                    l.d.tap_frac((len - depth * s).max(1.0))
                } else {
                    l.d.tap_frac(len)
                };
                v = dsp::undenormal(v);
                // This pass's share of the decay, per band.
                if self.lf_on {
                    let shelved = dsp::undenormal(l.lf_b0 * v + l.lf_b1 * l.lf_x1 - l.lf_a1 * l.lf_y1);
                    l.lf_x1 = v;
                    l.lf_y1 = shelved;
                    v = shelved;
                } else {
                    l.lf_x1 = v;
                    l.lf_y1 = v;
                }
                let filtered = if l.hf_lift {
                    dsp::undenormal(l.hf_b0 * v + l.hf_b1 * l.hf_x1 - l.hf_a1 * l.hf_y1)
                } else if l.hf_coef > 0.0 {
                    dsp::undenormal(v + (l.hf_y1 - v) * l.hf_coef)
                } else {
                    v
                };
                l.hf_x1 = v;
                l.hf_y1 = filtered;
                y[i] = filtered * l.gain;
                if i & 1 != 0 {
                    tr += y[i];
                } else {
                    tl += y[i];
                }
            }
            for i in 0..LINES {
                let row = &self.mix[i];
                let mut acc = feed * self.inject_gain[i];
                for j in 0..LINES {
                    acc += row[j] * y[j];
                }
                self.lines[i].d.push(acc);
            }
            ol += tl * self.tail_gain;
            orr += tr * self.tail_gain;

            let [e0, e1, e2, e3] = [0, 1, 2, 3].map(|i| self.early_mix[i].next());
            let [l0, l1, l2, l3] = [0, 1, 2, 3].map(|i| self.late_mix[i].next());
            let wl = e0 * el + e1 * er + l0 * ol + l1 * orr;
            let wr = e2 * el + e3 * er + l2 * ol + l3 * orr;
            tail_peak = tail_peak.max(wl.abs()).max(wr.abs());
            out_l[n] += wl;
            out_r[n] += wr;
        }
        if modulated {
            for l in self.lines.iter_mut() {
                let r = 1.0 / (l.mod_sin * l.mod_sin + l.mod_cos * l.mod_cos).sqrt();
                l.mod_sin *= r;
                l.mod_cos *= r;
            }
        }

        // Idle once the input has been silent for longer than the longest way through and the tail has
        // stayed below -140 dB as long: a click shorter than the first reflection must still get its reverb.
        self.quiet_frames = if tail_peak < 1e-7 { (self.quiet_frames + frames as i32).min(1 << 30) } else { 0 };
        if in_peak <= 1e-7 && self.silent_frames > self.settle_frames && self.quiet_frames > self.settle_frames {
            self.idle = true;
        }
    }
}

// ============================================================ FastEdit effect

/// FastPlay's Advanced reverb as a FastEdit effect.
pub struct RoomReverb;

const MIX: usize = 0;
const DECAY: usize = 1;
const HF_RATIO: usize = 2;
const DENSITY: usize = 3;
const DIFFUSION: usize = 4;
const REFLECTIONS: usize = 5;
const LATE: usize = 6;
const REFL_DELAY: usize = 7;
const LATE_DELAY: usize = 8;
const GAIN_HF: usize = 9;
const ECHO_TIME: usize = 10;
const ECHO_DEPTH: usize = 11;
const MOD_TIME: usize = 12;
const MOD_DEPTH: usize = 13;
const HF_LIMIT: usize = 14;
const NPARAMS: usize = 15;

// The first nine are FastPlay's controls, with its ranges, defaults (the Generic environment) and steps.
// The rest are EFX settings FastPlay takes from the chosen environment without a control; they are
// parameters here so the environments can set them. The hard limits go past the EFX ranges (not for mix,
// diffusion, whose blend has no meaning past 0..100%, or HF gain, already floored at -60 dB).
static PARAMS: [ParamSpec; NPARAMS] = [
    ParamSpec::number("mix", "Wet/dry mix", "%", 0.0, 100.0, 30.0, 5.0, 0),
    ParamSpec::number("decay", "Decay time", "s", 0.1, 20.0, 1.49, 0.1, 2).limits(DECAY_MIN, DECAY_MAX),
    ParamSpec::number("hf_ratio", "High frequency decay ratio", "", 0.1, 2.0, 0.83, 0.05, 2)
        .limits(HF_RATIO_MIN, HF_RATIO_MAX),
    ParamSpec::number("density", "Density", "%", 0.0, 100.0, 100.0, 5.0, 2).limits(0.0, DENSITY_MAX * 100.0),
    ParamSpec::number("diffusion", "Diffusion", "%", 0.0, 100.0, 100.0, 5.0, 0),
    ParamSpec::number("reflections", "Reflections level", "dB", -60.0, 10.0, -26.0, 1.0, 1).limits(-120.0, 24.0),
    ParamSpec::number("late", "Tail level", "dB", -60.0, 20.0, 2.0, 1.0, 1).limits(-120.0, 30.0),
    ParamSpec::number("reflections_delay", "Reflections delay", "ms", 0.0, 300.0, 7.0, 5.0, 0)
        .limits(0.0, REFLECTIONS_DELAY_MAX * 1000.0),
    ParamSpec::number("late_delay", "Tail delay", "ms", 0.0, 100.0, 11.0, 5.0, 0).limits(0.0, LATE_DELAY_MAX * 1000.0),
    ParamSpec::number("hf_gain", "High frequency gain", "dB", -60.0, 0.0, -1.0, 0.5, 1),
    ParamSpec::number("echo_time", "Echo time", "ms", 75.0, 250.0, 250.0, 5.0, 0)
        .limits(ECHO_TIME_MIN * 1000.0, ECHO_TIME_MAX * 1000.0),
    ParamSpec::number("echo_depth", "Echo depth", "%", 0.0, 100.0, 0.0, 5.0, 0).limits(0.0, ECHO_DEPTH_MAX * 100.0),
    ParamSpec::number("mod_time", "Modulation time", "s", 0.04, 4.0, 0.25, 0.01, 2).limits(MOD_TIME_MIN, MOD_TIME_MAX),
    ParamSpec::number("mod_depth", "Modulation depth", "%", 0.0, 100.0, 0.0, 5.0, 1).limits(0.0, MOD_DEPTH_MAX * 100.0),
    ParamSpec::toggle("hf_limit", "Limit high frequency decay by air absorption", true),
];

macro_rules! env {
    ($name:literal, [$($v:expr),* $(,)?]) => {
        Preset { name: $name, values: &[$($v),*] }
    };
}

// The EFX default environments (OpenAL Soft's efx-presets.h) as FastPlay has them, in parameter order:
// mix (the default), decay, HF ratio, density, diffusion, reflections and tail level (rounded to whole dB
// as FastPlay's controls round them), reflections and tail delay, HF gain, echo time and depth, modulation
// time and depth, HF limit.
static PRESETS: [Preset; 26] = [
    env!("Generic", [30.0, 1.49, 0.83, 100.0, 100.0, -26.0, 2.0, 7.0, 11.0, -1.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Padded cell", [30.0, 0.17, 0.1, 17.15, 100.0, -12.0, 2.0, 1.0, 2.0, -60.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Room", [30.0, 0.4, 0.83, 42.87, 100.0, -16.0, 1.0, 2.0, 3.0, -4.5, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Bathroom", [30.0, 1.49, 0.54, 17.15, 100.0, -4.0, 10.0, 7.0, 11.0, -12.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Living room", [30.0, 0.5, 0.1, 97.66, 100.0, -14.0, -11.0, 3.0, 4.0, -60.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Stone room", [30.0, 2.31, 0.64, 100.0, 100.0, -7.0, 1.0, 12.0, 17.0, -3.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Auditorium", [30.0, 4.32, 0.59, 100.0, 100.0, -8.0, -3.0, 20.0, 30.0, -4.8, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Concert hall", [30.0, 3.92, 0.7, 100.0, 100.0, -12.0, 0.0, 20.0, 29.0, -5.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Cave", [30.0, 2.91, 1.3, 100.0, 100.0, -6.0, -3.0, 15.0, 22.0, 0.0, 250.0, 0.0, 0.25, 0.0, 0.0]),
    env!("Arena", [30.0, 7.24, 0.33, 100.0, 100.0, -12.0, 0.0, 20.0, 30.0, -7.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Hangar", [30.0, 10.05, 0.23, 100.0, 100.0, -6.0, 2.0, 20.0, 30.0, -10.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Carpeted hallway", [30.0, 0.3, 0.1, 42.87, 100.0, -18.0, -16.0, 2.0, 30.0, -40.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Hallway", [30.0, 1.49, 0.59, 36.45, 100.0, -12.0, 4.0, 7.0, 11.0, -3.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Stone corridor", [30.0, 2.7, 0.79, 100.0, 100.0, -12.0, 4.0, 13.0, 20.0, -2.4, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Alley", [30.0, 1.49, 0.86, 100.0, 30.0, -12.0, 0.0, 7.0, 11.0, -2.7, 125.0, 95.0, 0.25, 0.0, 1.0]),
    env!("Forest", [30.0, 1.49, 0.54, 100.0, 30.0, -26.0, -2.0, 162.0, 88.0, -33.0, 125.0, 100.0, 0.25, 0.0, 1.0]),
    env!("City", [30.0, 1.49, 0.67, 100.0, 50.0, -23.0, -17.0, 7.0, 11.0, -8.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Mountains", [30.0, 1.49, 0.21, 100.0, 27.0, -28.0, -14.0, 300.0, 100.0, -25.0, 250.0, 100.0, 0.25, 0.0, 0.0]),
    env!("Quarry", [30.0, 1.49, 0.83, 100.0, 100.0, -60.0, 5.0, 61.0, 25.0, -10.0, 125.0, 70.0, 0.25, 0.0, 1.0]),
    env!("Plain", [30.0, 1.49, 0.5, 100.0, 21.0, -25.0, -19.0, 179.0, 100.0, -20.0, 250.0, 100.0, 0.25, 0.0, 1.0]),
    env!("Parking lot", [30.0, 1.65, 1.5, 100.0, 100.0, -14.0, -12.0, 8.0, 12.0, 0.0, 250.0, 0.0, 0.25, 0.0, 0.0]),
    env!("Sewer pipe", [30.0, 2.81, 0.14, 30.71, 80.0, 4.0, 10.0, 14.0, 21.0, -10.0, 250.0, 0.0, 0.25, 0.0, 1.0]),
    env!("Underwater", [30.0, 1.49, 0.1, 36.45, 100.0, -4.0, 17.0, 7.0, 11.0, -40.0, 250.0, 0.0, 1.18, 34.8, 1.0]),
    env!("Drugged", [30.0, 8.39, 1.39, 42.87, 50.0, -1.0, 10.0, 2.0, 30.0, 0.0, 250.0, 0.0, 0.25, 100.0, 0.0]),
    env!("Dizzy", [30.0, 17.23, 0.56, 36.45, 60.0, -17.0, -6.0, 20.0, 30.0, -4.0, 250.0, 100.0, 0.81, 31.0, 0.0]),
    env!("Psychotic", [30.0, 7.56, 0.91, 6.25, 50.0, -6.0, 8.0, 20.0, 30.0, -1.5, 250.0, 0.0, 4.0, 100.0, 0.0]),
];

/// Frames per inner block: parameter glides step at this rate.
const CHUNK: usize = 64;
/// How long a parameter change takes to glide in.
const GLIDE_SECONDS: f32 = 0.05;

/// The engine settings and dry gain for a set of control values (FastPlay's UpdateReverb, starting from
/// the Generic environment for the settings that have no control).
fn engine_params(v: &[f32; NPARAMS]) -> (EfxReverbParams, f32) {
    let (dry, wet) = mix_gains(v[MIX]);
    let mut p = EfxReverbParams::generic();
    p.decay_time = v[DECAY];
    p.decay_hf_ratio = v[HF_RATIO];
    p.density = v[DENSITY] / 100.0;
    p.diffusion = v[DIFFUSION] / 100.0;
    p.reflections_gain = 10f32.powf(v[REFLECTIONS] / 20.0);
    p.late_reverb_gain = 10f32.powf(v[LATE] / 20.0);
    p.reflections_delay = v[REFL_DELAY] / 1000.0;
    p.late_reverb_delay = v[LATE_DELAY] / 1000.0;
    p.gain_hf = 10f32.powf(v[GAIN_HF] / 20.0);
    p.echo_time = v[ECHO_TIME] / 1000.0;
    p.echo_depth = v[ECHO_DEPTH] / 100.0;
    p.modulation_time = v[MOD_TIME];
    p.modulation_depth = v[MOD_DEPTH] / 100.0;
    p.decay_hf_limit = v[HF_LIMIT];
    p.gain *= wet;
    (p, dry)
}

struct RoomReverbProc {
    efx: EfxReverb,
    glide_samples: i32,
    target: [f32; NPARAMS],
    glide: [Smoother; NPARAMS],
    dry: Smoother,
}

impl RoomReverbProc {
    fn current(&self) -> [f32; NPARAMS] {
        std::array::from_fn(|i| self.glide[i].current())
    }
    /// Hand the gliding values to the engine; internal glides take `ramp` samples.
    fn apply(&mut self, ramp: i32) {
        let (p, dry) = engine_params(&self.current());
        self.efx.set_params(&p, ramp);
        self.dry.set_target(dry, ramp);
    }
    fn snap(&mut self) {
        for (g, &t) in self.glide.iter_mut().zip(self.target.iter()) {
            g.reset(t);
        }
        self.apply(0);
        self.efx.snap();
        self.dry.reset(self.dry.target());
    }
}

impl Processor for RoomReverbProc {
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
        self.efx.reset();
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
            self.efx.process(&il[..m], &ir[..m], &mut ol[..m], &mut or[..m]);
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

impl Effect for RoomReverb {
    fn id(&self) -> &'static str {
        "room_reverb"
    }
    fn name(&self) -> &'static str {
        "R&oom Reverb..."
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
        // The longest decay (the hard limit) is 30 s to -60 dB, after up to 3 s of delay; give a loud input
        // time to fall below the render's floor.
        Render::Tail(60.0)
    }
    fn create(&self, ctx: &Ctx, params: &[f32]) -> Box<dyn Processor> {
        let rate = ctx.rate.round().max(1.0) as i32;
        let defaults: [f32; NPARAMS] = std::array::from_fn(|i| PARAMS[i].default);
        let mut p = RoomReverbProc {
            efx: EfxReverb::new(rate),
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
        ts::silence_in_silence_out(&RoomReverb);
    }

    #[test]
    fn impulse_decays() {
        ts::impulse_decays(&RoomReverb, &RoomReverb.defaults());
        // The longest decay, treble decaying slowest, no air limit, full modulation and echo.
        ts::impulse_decays(
            &RoomReverb,
            &[100.0, 20.0, 2.0, 100.0, 100.0, 10.0, 20.0, 300.0, 100.0, 0.0, 250.0, 100.0, 4.0, 100.0, 0.0],
        );
        // Smallest room, no diffusion.
        ts::impulse_decays(
            &RoomReverb,
            &[50.0, 0.1, 0.1, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -6.0, 75.0, 50.0, 0.04, 100.0, 1.0],
        );
    }

    #[test]
    fn every_preset_decays() {
        for p in RoomReverb.presets() {
            ts::impulse_decays(&RoomReverb, p.values);
        }
    }

    #[test]
    fn live_parameter_changes_stay_finite() {
        ts::live_parameter_changes(&RoomReverb);
    }

    #[test]
    fn presets_fit_params() {
        ts::presets_fit_params(&RoomReverb);
    }

    #[test]
    fn generic_is_the_default() {
        assert_eq!(RoomReverb.presets()[0].values, &RoomReverb.defaults()[..]);
    }

    #[test]
    fn skew_matrix_rows_are_orthogonal() {
        let s = skew8();
        for i in 0..8 {
            for j in 0..8 {
                let dot: f32 = (0..8).map(|k| s[i][k] * s[j][k]).sum();
                assert_eq!(dot, if i == j { 7.0 } else { 0.0 });
                assert_eq!(s[i][j], -s[j][i]);
            }
        }
    }

    /// The level does not run away with the decay time: a long room's tail is not much louder than a
    /// short one's (EFX normalises the late level).
    #[test]
    fn late_level_is_normalised() {
        let rms = |decay: f32| {
            let mut v = RoomReverb.defaults();
            v[MIX] = 100.0;
            v[DECAY] = decay;
            let out = ts::run(&RoomReverb, 16000.0, 1, &v, 16000, |_, i| {
                let mut r = dsp::Xorshift32 { s: (i as u32).wrapping_mul(2_654_435_761) | 1 };
                r.next();
                r.next_unit() - 0.5
            });
            (out[0][8000..].iter().map(|&s| s as f64 * s as f64).sum::<f64>() / 8000.0).sqrt()
        };
        let (short, long) = (rms(1.0), rms(10.0));
        assert!(short > 1e-4 && long > 1e-4);
        assert!(long / short < 2.0 && short / long < 2.0, "short {short}, long {long}");
    }
}
