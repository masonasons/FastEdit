//! Generators: processors that write a new signal instead of changing the
//! one passing through. They're [`Effect`]s with `is_generator() == true`, so
//! they reuse the effect dialog (presets, live F4 preview, parameter
//! smoothing). `pos` and `Ctx::range_len` give the position within, and the
//! length of, what's being generated, for sweeps and envelopes.

use std::f64::consts::TAU;

use fastedit_core::{Audio, AudioBuilder, Cancelled, Progress};

use crate::{Category, Ctx, Effect, ParamSpec, Preset, Processor, db_to_gain};

/// Every generator, in Tools menu order.
pub fn generators() -> &'static [&'static dyn Effect] {
    &[&Tone, &FmSynth]
}

/// Render `frames` of a generator at `rate` with `channels` channels.
pub fn generate(g: &dyn Effect, params: &[f32], rate: u32, channels: usize, frames: usize) -> Audio {
    match generate_with(g, params, rate, channels, frames, &Progress::none()) {
        Ok(a) => a,
        Err(Cancelled) => unreachable!("Progress::none never cancels"),
    }
}

/// [`generate`], reporting frames generated (stage "Generating", total
/// `frames`) and checking for pause and cancel every block.
pub fn generate_with(
    g: &dyn Effect,
    params: &[f32],
    rate: u32,
    channels: usize,
    frames: usize,
    progress: &Progress,
) -> Result<Audio, Cancelled> {
    progress.set_stage("Generating");
    progress.set_done(0);
    progress.set_total(frames as u64);
    let channels = channels.max(1);
    let ctx = Ctx { rate: rate as f32, channels, range_len: frames as u64, peak: vec![0.0; channels] };
    let mut proc = g.create(&ctx, params);
    proc.reset();
    const BLOCK: usize = 4096;
    let mut scratch = vec![vec![0.0f32; BLOCK]; channels];
    let mut out = AudioBuilder::new(rate, channels);
    let mut done = 0;
    while done < frames {
        progress.check()?;
        let n = BLOCK.min(frames - done);
        let mut bufs: Vec<&mut [f32]> = scratch.iter_mut().map(|v| {
            v[..n].fill(0.0);
            &mut v[..n]
        }).collect();
        proc.process(done as u64, &mut bufs);
        let refs: Vec<&[f32]> = bufs.iter().map(|b| &**b).collect();
        out.push(&refs);
        done += n;
        progress.set_done(done as u64);
    }
    let audio = out.finish();
    progress.finish();
    Ok(audio)
}

/// Linear ramp towards a target over ~20 ms so live preview changes don't
/// click. Snaps on reset.
#[derive(Clone, Copy)]
struct Glide {
    cur: f64,
    target: f64,
    k: f64,
}

impl Glide {
    fn new(v: f64, rate: f64) -> Self {
        Self { cur: v, target: v, k: 1.0 - (-1.0 / (0.02 * rate)).exp() }
    }
    fn set(&mut self, v: f64) {
        self.target = v;
    }
    fn snap(&mut self) {
        self.cur = self.target;
    }
    #[inline]
    fn next(&mut self) -> f64 {
        self.cur += (self.target - self.cur) * self.k;
        self.cur
    }
}

/// Fade in over `fade` frames at the start and out over `fade` at the end of
/// `len` (both clamped to half the length), as a gain 0..1.
#[inline]
fn edge_fade(pos: u64, len: u64, fade: f64) -> f64 {
    if fade <= 0.0 || len == 0 {
        return 1.0;
    }
    let fade = fade.min(len as f64 / 2.0).max(1.0);
    let p = pos as f64;
    let from_end = len.saturating_sub(pos) as f64;
    (p / fade).min(from_end / fade).min(1.0)
}

/// xorshift32: cheap deterministic noise.
#[derive(Clone, Copy)]
struct Noise(u32);
impl Noise {
    #[inline]
    fn next(&mut self) -> f64 {
        let mut s = self.0;
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        self.0 = s;
        (s as f64 / u32::MAX as f64) * 2.0 - 1.0
    }
}

/// PolyBLEP correction for a discontinuity at phase 0 (phase in 0..1, dt =
/// phase increment). Band-limits square and sawtooth waves.
#[inline]
fn poly_blep(t: f64, dt: f64) -> f64 {
    if dt <= 0.0 {
        0.0
    } else if t < dt {
        let x = t / dt;
        x + x - x * x - 1.0
    } else if t > 1.0 - dt {
        let x = (t - 1.0) / dt;
        x * x + x + x + 1.0
    } else {
        0.0
    }
}

// ======================================================================= Tone

/// Sound Forge "Simple Synthesis" style tone generator: a waveform or noise,
/// optionally sweeping from a start to an end frequency over the length.
pub struct Tone;

const WAVEFORMS: &[&str] =
    &["Sine", "Square", "Sawtooth", "Triangle", "White noise", "Pink noise", "Brown noise"];
const SWEEPS: &[&str] = &["Linear", "Logarithmic"];

/// Hard upper limit for frequencies: Nyquist at 192 kHz. The processors keep
/// below the actual Nyquist frequency themselves.
const FREQ_LIMIT: f32 = 96000.0;

static TONE_PARAMS: [ParamSpec; 6] = [
    ParamSpec::choice("waveform", "Waveform", WAVEFORMS, 0),
    ParamSpec::number("start_freq", "Start frequency", "Hz", 1.0, 20000.0, 440.0, 10.0, 1).limits(1.0, FREQ_LIMIT),
    ParamSpec::number("end_freq", "End frequency (same as start for a steady tone)", "Hz", 1.0, 20000.0, 440.0, 10.0, 1)
        .limits(1.0, FREQ_LIMIT),
    ParamSpec::choice("sweep", "Sweep", SWEEPS, 1),
    ParamSpec::number("volume", "Volume", "dB", -60.0, 0.0, -6.0, 1.0, 1).limits(-120.0, 0.0),
    ParamSpec::number("fade", "Fade in and out", "ms", 0.0, 1000.0, 5.0, 5.0, 0).limits(0.0, 60000.0),
];

static TONE_PRESETS: [Preset; 8] = [
    Preset { name: "A 440 Hz sine", values: &[0.0, 440.0, 440.0, 1.0, -6.0, 5.0] },
    Preset { name: "1 kHz test tone", values: &[0.0, 1000.0, 1000.0, 1.0, -12.0, 5.0] },
    Preset { name: "Low sweep, 20 Hz to 20 kHz", values: &[0.0, 20.0, 20000.0, 1.0, -12.0, 5.0] },
    Preset { name: "Square wave, 220 Hz", values: &[1.0, 220.0, 220.0, 1.0, -12.0, 5.0] },
    Preset { name: "Sawtooth, 110 Hz", values: &[2.0, 110.0, 110.0, 1.0, -12.0, 5.0] },
    Preset { name: "White noise", values: &[4.0, 440.0, 440.0, 1.0, -12.0, 5.0] },
    Preset { name: "Pink noise", values: &[5.0, 440.0, 440.0, 1.0, -12.0, 5.0] },
    Preset { name: "Brown noise", values: &[6.0, 440.0, 440.0, 1.0, -12.0, 5.0] },
];

struct ToneProc {
    rate: f64,
    len: u64,
    wave: usize,
    f0: Glide,
    f1: Glide,
    log: bool,
    gain: Glide,
    fade: f64,
    phase: f64,
    noise: Noise,
    /// Paul Kellet pink-noise filter state.
    pink: [f64; 7],
    brown: f64,
}

impl Processor for ToneProc {
    fn set_params(&mut self, p: &[f32]) {
        self.wave = (p[0].round().max(0.0) as usize).min(WAVEFORMS.len() - 1);
        self.f0.set(TONE_PARAMS[1].clamp(p[1]) as f64);
        self.f1.set(TONE_PARAMS[2].clamp(p[2]) as f64);
        self.log = p[3] >= 0.5;
        self.gain.set(db_to_gain(p[4]) as f64);
        self.fade = (p[5].max(0.0) as f64) * 0.001 * self.rate;
    }
    fn reset(&mut self) {
        self.f0.snap();
        self.f1.snap();
        self.gain.snap();
        self.phase = 0.0;
        self.noise = Noise(0x9E37_79B9);
        self.pink = [0.0; 7];
        self.brown = 0.0;
    }
    fn process(&mut self, pos: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs.first().map_or(0, |b| b.len());
        let nyquist = self.rate * 0.499;
        for i in 0..n {
            let at = pos + i as u64;
            let (f0, f1, g) = (self.f0.next(), self.f1.next(), self.gain.next());
            let t = if self.len > 1 { (at as f64 / (self.len - 1) as f64).min(1.0) } else { 0.0 };
            let f = if self.log { f0 * (f1 / f0).powf(t) } else { f0 + (f1 - f0) * t }.min(nyquist);
            let dt = f / self.rate;
            let ph = self.phase;
            let s = match self.wave {
                0 => (ph * TAU).sin(),
                1 => {
                    let mut v = if ph < 0.5 { 1.0 } else { -1.0 };
                    v += poly_blep(ph, dt);
                    v -= poly_blep((ph + 0.5).fract(), dt);
                    v
                }
                2 => 2.0 * ph - 1.0 - poly_blep(ph, dt),
                3 => 1.0 - 4.0 * (ph - 0.5).abs(),
                4 => self.noise.next(),
                5 => {
                    // Paul Kellet's refined pink filter, scaled to about ±1.
                    let w = self.noise.next();
                    let b = &mut self.pink;
                    b[0] = 0.99886 * b[0] + w * 0.0555179;
                    b[1] = 0.99332 * b[1] + w * 0.0750759;
                    b[2] = 0.96900 * b[2] + w * 0.1538520;
                    b[3] = 0.86650 * b[3] + w * 0.3104856;
                    b[4] = 0.55000 * b[4] + w * 0.5329522;
                    b[5] = -0.7616 * b[5] - w * 0.0168980;
                    let v = b[0] + b[1] + b[2] + b[3] + b[4] + b[5] + b[6] + w * 0.5362;
                    b[6] = w * 0.115926;
                    v * 0.11
                }
                _ => {
                    // Leaky integrator of white noise.
                    self.brown = (self.brown * 0.998 + self.noise.next() * 0.04).clamp(-1.0, 1.0);
                    self.brown * 3.0
                }
            };
            self.phase = (ph + dt).fract();
            let v = (s * g * edge_fade(at, self.len, self.fade)) as f32;
            for b in bufs.iter_mut() {
                b[i] = v;
            }
        }
    }
}

impl Effect for Tone {
    fn id(&self) -> &'static str {
        "tone"
    }
    fn name(&self) -> &'static str {
        "&Tone Generator..."
    }
    fn category(&self) -> Category {
        Category::Generate
    }
    fn is_generator(&self) -> bool {
        true
    }
    fn params(&self) -> &'static [ParamSpec] {
        &TONE_PARAMS
    }
    fn presets(&self) -> &'static [Preset] {
        &TONE_PRESETS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let rate = ctx.rate as f64;
        let mut t = ToneProc {
            rate,
            len: ctx.range_len,
            wave: 0,
            f0: Glide::new(440.0, rate),
            f1: Glide::new(440.0, rate),
            log: true,
            gain: Glide::new(0.5, rate),
            fade: 0.0,
            phase: 0.0,
            noise: Noise(0x9E37_79B9),
            pink: [0.0; 7],
            brown: 0.0,
        };
        t.set_params(p);
        t.reset();
        Box::new(t)
    }
}

// ================================================================= FM synth

/// Four-operator FM synthesis in the style of Yamaha's 4-op synths (DX21,
/// DX27, TX81Z and the OPN chips): four sine operators, each with its own
/// frequency (a ratio of the base frequency, or fixed in hertz), level and
/// envelope, connected by one of the eight classic algorithms. Carriers are
/// heard (mixed equally); a modulator phase-modulates the operators it
/// feeds, its level setting the modulation index (100% is an index of 10).
/// Operator 4, the top of every algorithm, can modulate itself (feedback;
/// past 100% it turns to noise, as on a DX7). Envelopes: linear attack,
/// exponential decay to the sustain level, held, then an exponential release
/// that ends at the end of the length (taking at most half of it).
///
/// Every algorithm uses all four operators, so all their settings stay
/// shown; only the frequency field follows each operator's frequency mode.
pub struct FmSynth;

/// The eight 4-op algorithms (TX81Z order), named for speech.
const FM_ALGORITHMS: &[&str] = &[
    "Stack: 4 into 3 into 2 into 1",
    "3 and 4 into 2, 2 into 1",
    "3 into 2, then 2 and 4 into 1",
    "4 into 3, then 2 and 3 into 1",
    "Two pairs: 2 into 1, 4 into 3",
    "4 into each of 1, 2 and 3",
    "4 into 3, with 1 and 2 alone",
    "All four alone (additive)",
];

/// Per algorithm: for each operator (1..4), a bit mask of the operators
/// modulating it (bit j = operator j + 1). A modulator always has a higher
/// number than what it feeds, so operators run 4, 3, 2, 1.
const FM_MODS: [[u8; 4]; 8] = [
    [0b0010, 0b0100, 0b1000, 0],
    [0b0010, 0b1100, 0, 0],
    [0b1010, 0b0100, 0, 0],
    [0b0110, 0, 0b1000, 0],
    [0b0010, 0, 0b1000, 0],
    [0b1000, 0b1000, 0b1000, 0],
    [0, 0, 0b1000, 0],
    [0, 0, 0, 0],
];

/// Per algorithm: bit mask of the carriers (the operators heard).
const FM_CARRIERS: [u8; 8] = [0b0001, 0b0001, 0b0001, 0b0001, 0b0101, 0b0111, 0b0111, 0b1111];

const FM_FREQ_MODES: &[&str] = &["Ratio of the base frequency", "Fixed in hertz"];

/// Modulation index of a modulator at 100% level.
const FM_INDEX: f64 = 10.0;

// Parameter layout: algorithm, base frequency, volume, then 8 per operator,
// then operator 4's feedback.
const FM_ALG: usize = 0;
const FM_BASE: usize = 1;
const FM_VOL: usize = 2;
const FM_OP0: usize = 3;
const FM_OP_LEN: usize = 8;
const FM_FB: usize = FM_OP0 + 4 * FM_OP_LEN;
const FM_LEN: usize = FM_FB + 1;
// Offsets within an operator's settings.
const OP_MODE: usize = 0;
const OP_RATIO: usize = 1;
const OP_FIXED: usize = 2;
const OP_LEVEL: usize = 3;
const OP_ATTACK: usize = 4;
const OP_DECAY: usize = 5;
const OP_SUSTAIN: usize = 6;
const OP_RELEASE: usize = 7;

fn fm_ratio_shown<const K: usize>(v: &[f32]) -> bool {
    v.get(FM_OP0 + K * FM_OP_LEN + OP_MODE).is_none_or(|m| *m < 0.5)
}

fn fm_fixed_shown<const K: usize>(v: &[f32]) -> bool {
    !fm_ratio_shown::<K>(v)
}

/// One operator's eight settings: number, index (0-based), and defaults for
/// ratio, level, attack, decay, sustain and release.
macro_rules! fm_op {
    ($n:literal, $k:literal, $ratio:expr, $level:expr, $a:expr, $d:expr, $s:expr, $r:expr) => {
        [
            ParamSpec::choice(concat!("op", $n, "_freq_mode"), concat!("Operator ", $n, " frequency"), FM_FREQ_MODES, 0),
            ParamSpec::number(concat!("op", $n, "_ratio"), concat!("Operator ", $n, " ratio to the base frequency"), "", 0.1, 32.0, $ratio, 0.5, 2)
                .limits(0.001, 100.0)
                .shown_when(fm_ratio_shown::<$k>),
            ParamSpec::number(concat!("op", $n, "_fixed"), concat!("Operator ", $n, " fixed frequency"), "Hz", 1.0, 20000.0, 440.0, 10.0, 1)
                .limits(1.0, FREQ_LIMIT)
                .shown_when(fm_fixed_shown::<$k>),
            ParamSpec::number(concat!("op", $n, "_level"), concat!("Operator ", $n, " level"), "%", 0.0, 100.0, $level, 1.0, 0)
                .limits(0.0, 400.0),
            ParamSpec::number(concat!("op", $n, "_attack"), concat!("Operator ", $n, " attack"), "ms", 0.0, 5000.0, $a, 5.0, 0)
                .limits(0.0, 60000.0),
            ParamSpec::number(concat!("op", $n, "_decay"), concat!("Operator ", $n, " decay"), "ms", 0.0, 10000.0, $d, 50.0, 0)
                .limits(0.0, 60000.0),
            ParamSpec::number(concat!("op", $n, "_sustain"), concat!("Operator ", $n, " sustain level"), "%", 0.0, 100.0, $s, 5.0, 0),
            ParamSpec::number(concat!("op", $n, "_release"), concat!("Operator ", $n, " release"), "ms", 0.0, 10000.0, $r, 50.0, 0)
                .limits(0.0, 60000.0),
        ]
    };
}

const FM_OPS: [[ParamSpec; FM_OP_LEN]; 4] = [
    fm_op!(1, 0, 1.0, 100.0, 5.0, 1000.0, 70.0, 300.0),
    fm_op!(2, 1, 2.0, 30.0, 0.0, 1500.0, 20.0, 300.0),
    fm_op!(3, 2, 1.0, 0.0, 0.0, 1000.0, 100.0, 300.0),
    fm_op!(4, 3, 1.0, 0.0, 0.0, 1000.0, 100.0, 300.0),
];

const fn fm_params() -> [ParamSpec; FM_LEN] {
    // Ids kept from the two-operator version where they mean the same:
    // "carrier" (the base frequency; a carrier at ratio 1 sounds there),
    // "feedback" (on the top modulator) and "volume".
    let mut out = [ParamSpec::choice("algorithm", "Algorithm", FM_ALGORITHMS, 0); FM_LEN];
    out[FM_BASE] = ParamSpec::number("carrier", "Base frequency", "Hz", 20.0, 8000.0, 220.0, 10.0, 1).limits(1.0, FREQ_LIMIT);
    out[FM_VOL] = ParamSpec::number("volume", "Volume", "dB", -60.0, 0.0, -6.0, 1.0, 1).limits(-120.0, 0.0);
    let mut k = 0;
    while k < 4 {
        let mut j = 0;
        while j < FM_OP_LEN {
            out[FM_OP0 + k * FM_OP_LEN + j] = FM_OPS[k][j];
            j += 1;
        }
        k += 1;
    }
    out[FM_FB] = ParamSpec::number("feedback", "Operator 4 feedback", "%", 0.0, 100.0, 0.0, 5.0, 0).limits(0.0, 400.0);
    out
}

static FM_PARAMS: [ParamSpec; FM_LEN] = fm_params();

/// Preset helpers: an operator at a ratio of the base frequency, or fixed in
/// hertz (level %, attack ms, decay ms, sustain %, release ms).
const fn ratio(r: f32, level: f32, a: f32, d: f32, s: f32, rel: f32) -> [f32; FM_OP_LEN] {
    [0.0, r, 440.0, level, a, d, s, rel]
}
const fn fixed(hz: f32, level: f32, a: f32, d: f32, s: f32, rel: f32) -> [f32; FM_OP_LEN] {
    [1.0, 1.0, hz, level, a, d, s, rel]
}
/// An operator left silent.
const OFF: [f32; FM_OP_LEN] = ratio(1.0, 0.0, 0.0, 1000.0, 100.0, 300.0);

/// All the FM values in `params()` order.
const fn fm(alg: f32, base: f32, volume: f32, ops: [[f32; FM_OP_LEN]; 4], feedback: f32) -> [f32; FM_LEN] {
    let mut out = [0.0; FM_LEN];
    out[FM_ALG] = alg;
    out[FM_BASE] = base;
    out[FM_VOL] = volume;
    let mut k = 0;
    while k < 4 {
        let mut j = 0;
        while j < FM_OP_LEN {
            out[FM_OP0 + k * FM_OP_LEN + j] = ops[k][j];
            j += 1;
        }
        k += 1;
    }
    out[FM_FB] = feedback;
    out
}

static FM_PLAIN: [f32; FM_LEN] = fm(0.0, 440.0, -6.0, [ratio(1.0, 100.0, 5.0, 0.0, 100.0, 50.0), OFF, OFF, OFF], 0.0);
static FM_EPIANO: [f32; FM_LEN] = fm(
    4.0,
    220.0,
    -6.0,
    [
        ratio(1.0, 100.0, 2.0, 2500.0, 0.0, 400.0),
        ratio(14.0, 8.0, 0.0, 300.0, 0.0, 200.0),
        ratio(1.0, 80.0, 2.0, 3000.0, 10.0, 400.0),
        ratio(1.0, 25.0, 0.0, 1500.0, 5.0, 300.0),
    ],
    0.0,
);
static FM_BELL: [f32; FM_LEN] = fm(
    4.0,
    440.0,
    -6.0,
    [
        ratio(1.0, 100.0, 1.0, 4000.0, 0.0, 1000.0),
        ratio(3.5, 60.0, 0.0, 3000.0, 0.0, 1000.0),
        ratio(2.0, 60.0, 1.0, 2500.0, 0.0, 1000.0),
        ratio(2.76, 50.0, 0.0, 2000.0, 0.0, 1000.0),
    ],
    0.0,
);
static FM_BASS: [f32; FM_LEN] = fm(
    0.0,
    82.4,
    -6.0,
    [
        ratio(1.0, 100.0, 1.0, 800.0, 60.0, 150.0),
        ratio(1.0, 40.0, 0.0, 300.0, 15.0, 150.0),
        ratio(3.0, 15.0, 0.0, 150.0, 0.0, 100.0),
        ratio(1.0, 10.0, 0.0, 200.0, 0.0, 100.0),
    ],
    30.0,
);
static FM_BRASS: [f32; FM_LEN] = fm(
    1.0,
    220.0,
    -6.0,
    [
        ratio(1.0, 100.0, 60.0, 300.0, 85.0, 150.0),
        ratio(1.0, 35.0, 90.0, 400.0, 25.0, 150.0),
        ratio(1.0, 10.0, 120.0, 500.0, 50.0, 150.0),
        ratio(2.0, 8.0, 100.0, 500.0, 50.0, 150.0),
    ],
    20.0,
);
static FM_ORGAN: [f32; FM_LEN] = fm(
    7.0,
    220.0,
    -6.0,
    [
        ratio(0.5, 100.0, 5.0, 0.0, 100.0, 60.0),
        ratio(1.0, 90.0, 5.0, 0.0, 100.0, 60.0),
        ratio(2.0, 70.0, 5.0, 0.0, 100.0, 60.0),
        ratio(4.0, 50.0, 5.0, 0.0, 100.0, 60.0),
    ],
    10.0,
);
static FM_CLARINET: [f32; FM_LEN] = fm(
    0.0,
    220.0,
    -6.0,
    [ratio(1.0, 100.0, 40.0, 0.0, 100.0, 100.0), ratio(2.0, 20.0, 60.0, 0.0, 100.0, 100.0), OFF, OFF],
    0.0,
);
static FM_GONG: [f32; FM_LEN] = fm(
    2.0,
    110.0,
    -6.0,
    [
        ratio(1.0, 100.0, 1.0, 6000.0, 0.0, 2000.0),
        ratio(1.41, 70.0, 1.0, 5000.0, 0.0, 2000.0),
        ratio(2.83, 40.0, 0.0, 4000.0, 0.0, 2000.0),
        ratio(0.53, 30.0, 0.0, 3000.0, 0.0, 2000.0),
    ],
    30.0,
);
static FM_WOOD: [f32; FM_LEN] = fm(
    0.0,
    600.0,
    -6.0,
    [ratio(1.0, 100.0, 0.0, 150.0, 0.0, 50.0), ratio(2.76, 50.0, 0.0, 60.0, 0.0, 50.0), OFF, OFF],
    0.0,
);
static FM_METAL: [f32; FM_LEN] = fm(
    5.0,
    440.0,
    -6.0,
    [
        fixed(1200.0, 100.0, 0.0, 400.0, 0.0, 100.0),
        fixed(1800.0, 100.0, 0.0, 300.0, 0.0, 100.0),
        fixed(2700.0, 100.0, 0.0, 250.0, 0.0, 100.0),
        fixed(3150.0, 60.0, 0.0, 300.0, 0.0, 100.0),
    ],
    60.0,
);
static FM_ZAP: [f32; FM_LEN] = fm(
    0.0,
    2000.0,
    -6.0,
    [ratio(1.0, 100.0, 0.0, 0.0, 100.0, 50.0), ratio(0.5, 100.0, 0.0, 300.0, 0.0, 50.0), OFF, OFF],
    0.0,
);

static FM_PRESETS: [Preset; 11] = [
    Preset { name: "Plain sine", values: &FM_PLAIN },
    Preset { name: "Electric piano", values: &FM_EPIANO },
    Preset { name: "Bell", values: &FM_BELL },
    Preset { name: "Bass", values: &FM_BASS },
    Preset { name: "Brass", values: &FM_BRASS },
    Preset { name: "Organ", values: &FM_ORGAN },
    Preset { name: "Clarinet", values: &FM_CLARINET },
    Preset { name: "Gong", values: &FM_GONG },
    Preset { name: "Wood block", values: &FM_WOOD },
    Preset { name: "Metallic hit (fixed frequencies)", values: &FM_METAL },
    Preset { name: "Laser zap", values: &FM_ZAP },
];

/// e^-5: where the exponential decay and release curves would be at their
/// end; subtracted so they end exactly at zero.
const FALL_END: f64 = 0.006_737_946_999_085_467;

/// Exponential fall from 1 at `x` = 0 to exactly 0 at `x` = 1.
#[inline]
fn fall(x: f64) -> f64 {
    ((-5.0 * x.clamp(0.0, 1.0)).exp() - FALL_END) / (1.0 - FALL_END)
}

/// An operator's envelope, times in frames, sustain 0..1.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FmEnv {
    attack: f64,
    decay: f64,
    sustain: f64,
    release: f64,
}

impl FmEnv {
    /// Attack, decay and sustain, `t` frames from the start.
    #[inline]
    fn ads(&self, t: f64) -> f64 {
        if t < self.attack {
            return t / self.attack;
        }
        let x = t - self.attack;
        if x >= self.decay { self.sustain } else { self.sustain + (1.0 - self.sustain) * fall(x / self.decay) }
    }
    /// The level `t` frames into `len`: the release ends at the end and
    /// takes at most half the length.
    #[inline]
    fn at(&self, t: f64, len: f64) -> f64 {
        let rel = self.release.min(len * 0.5);
        let off = len - rel;
        if rel <= 0.0 || t < off { self.ads(t) } else { self.ads(off) * fall((t - off) / rel) }
    }
}

struct FmOp {
    fixed: bool,
    ratio: Glide,
    hz: Glide,
    level: Glide,
    env: FmEnv,
    phase: f64,
    /// Envelope times level, smoothed over about a millisecond so envelope
    /// corners and live changes don't click.
    amp: f64,
}

struct FmProc {
    rate: f64,
    len: u64,
    alg: usize,
    base: Glide,
    gain: Glide,
    feedback: Glide,
    ops: [FmOp; 4],
    /// Operator 4's last two outputs (averaged for stable feedback, as the
    /// DX7 does).
    fb1: f64,
    fb2: f64,
    /// One-pole coefficient for `FmOp::amp`.
    smooth: f64,
}

impl Processor for FmProc {
    fn set_params(&mut self, p: &[f32]) {
        let v = |i: usize| FM_PARAMS[i].clamp(p.get(i).copied().unwrap_or(FM_PARAMS[i].default)) as f64;
        self.alg = (v(FM_ALG) as usize).min(FM_ALGORITHMS.len() - 1);
        self.base.set(v(FM_BASE));
        self.gain.set(db_to_gain(v(FM_VOL) as f32) as f64);
        self.feedback.set(v(FM_FB) / 100.0);
        let frames = 0.001 * self.rate;
        for (k, op) in self.ops.iter_mut().enumerate() {
            let at = |j: usize| v(FM_OP0 + k * FM_OP_LEN + j);
            op.fixed = at(OP_MODE) >= 0.5;
            op.ratio.set(at(OP_RATIO));
            op.hz.set(at(OP_FIXED));
            op.level.set(at(OP_LEVEL) / 100.0);
            op.env = FmEnv {
                attack: at(OP_ATTACK) * frames,
                decay: at(OP_DECAY) * frames,
                sustain: at(OP_SUSTAIN) / 100.0,
                release: at(OP_RELEASE) * frames,
            };
        }
    }
    fn reset(&mut self) {
        self.base.snap();
        self.gain.snap();
        self.feedback.snap();
        for op in self.ops.iter_mut() {
            op.ratio.snap();
            op.hz.snap();
            op.level.snap();
            op.phase = 0.0;
            op.amp = 0.0;
        }
        self.fb1 = 0.0;
        self.fb2 = 0.0;
    }
    fn process(&mut self, pos: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs.first().map_or(0, |b| b.len());
        let nyquist = self.rate * 0.499;
        let mods = FM_MODS[self.alg];
        let carriers = FM_CARRIERS[self.alg];
        let heard = carriers.count_ones() as f64;
        let len = self.len as f64;
        for i in 0..n {
            let at = pos + i as u64;
            let t = at as f64;
            let base = self.base.next();
            let g = self.gain.next();
            let fb = self.feedback.next();
            // Each operator's output (sine times envelope and level).
            let mut out = [0.0f64; 4];
            for k in (0..4).rev() {
                let op = &mut self.ops[k];
                let f = if op.fixed { op.hz.next() } else { base * op.ratio.next() }.min(nyquist);
                let target = op.env.at(t, len) * op.level.next();
                op.amp += (target - op.amp) * self.smooth;
                let mut pm = 0.0;
                for (j, o) in out.iter().enumerate().skip(k + 1) {
                    if mods[k] & (1 << j) != 0 {
                        pm += o * FM_INDEX;
                    }
                }
                let s = if k == 3 {
                    // Self-feedback, up to about 1.5 radians at 100%.
                    let s = (op.phase * TAU + pm + fb * 1.5 * (self.fb1 + self.fb2) * 0.5).sin();
                    self.fb2 = self.fb1;
                    self.fb1 = s;
                    s
                } else {
                    (op.phase * TAU + pm).sin()
                };
                op.phase = (op.phase + f / self.rate).fract();
                out[k] = s * op.amp;
            }
            let mut sum = 0.0;
            for (k, o) in out.iter().enumerate() {
                if carriers & (1 << k) != 0 {
                    sum += o;
                }
            }
            // A tiny fixed fade avoids a click even with zero attack/release.
            let v = (sum / heard * g * edge_fade(at, self.len, 0.002 * self.rate)) as f32;
            for b in bufs.iter_mut() {
                b[i] = v;
            }
        }
    }
}

impl Effect for FmSynth {
    fn id(&self) -> &'static str {
        "fm_synth"
    }
    fn name(&self) -> &'static str {
        "&FM Synthesis..."
    }
    fn category(&self) -> Category {
        Category::Generate
    }
    fn is_generator(&self) -> bool {
        true
    }
    fn params(&self) -> &'static [ParamSpec] {
        &FM_PARAMS
    }
    fn presets(&self) -> &'static [Preset] {
        &FM_PRESETS
    }
    fn create(&self, ctx: &Ctx, p: &[f32]) -> Box<dyn Processor> {
        let rate = ctx.rate as f64;
        let op = || FmOp {
            fixed: false,
            ratio: Glide::new(1.0, rate),
            hz: Glide::new(440.0, rate),
            level: Glide::new(0.0, rate),
            env: FmEnv { attack: 0.0, decay: 0.0, sustain: 1.0, release: 0.0 },
            phase: 0.0,
            amp: 0.0,
        };
        let mut f = FmProc {
            rate,
            len: ctx.range_len,
            alg: 0,
            base: Glide::new(220.0, rate),
            gain: Glide::new(0.5, rate),
            feedback: Glide::new(0.0, rate),
            ops: [op(), op(), op(), op()],
            fb1: 0.0,
            fb2: 0.0,
            smooth: 1.0 - (-1.0 / (0.001 * rate)).exp(),
        };
        f.set_params(p);
        f.reset();
        Box::new(f)
    }
}

// ======================================================================= DTMF

/// Telephone keypad (DTMF) tones: the row (low) frequencies...
pub const DTMF_LOW: [f64; 4] = [697.0, 770.0, 852.0, 941.0];
/// ...and the column (high) frequencies.
pub const DTMF_HIGH: [f64; 4] = [1209.0, 1336.0, 1477.0, 1633.0];
/// The keypad, by row and column.
const DTMF_KEYS: [[char; 4]; 4] = [['1', '2', '3', 'A'], ['4', '5', '6', 'B'], ['7', '8', '9', 'C'], ['*', '0', '#', 'D']];
/// Silence a comma adds, in seconds.
pub const DTMF_PAUSE_SECS: f64 = 1.0;
/// Raised-cosine ramp at each end of a tone, in seconds (at most half the tone).
const DTMF_RAMP_SECS: f64 = 0.005;

/// The (low, high) frequency pair for a keypad key: `0`-`9`, `*`, `#`, `A`-`D`
/// (either case).
pub fn dtmf_pair(key: char) -> Option<(f64, f64)> {
    let key = key.to_ascii_uppercase();
    DTMF_KEYS.iter().enumerate().find_map(|(r, row)| row.iter().position(|&c| c == key).map(|c| (DTMF_LOW[r], DTMF_HIGH[c])))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DtmfError {
    /// No keypad keys in the text.
    Empty,
    /// A character that's neither a key, a comma nor ignored formatting.
    Invalid(char),
}

impl std::fmt::Display for DtmfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DtmfError::Empty => write!(f, "Type some keypad digits"),
            DtmfError::Invalid(c) => write!(f, "{c} is not a keypad key"),
        }
    }
}

#[derive(Clone, Copy)]
enum DtmfStep {
    Tone(f64, f64),
    Pause,
}

/// Read keypad text: `0`-`9`, `*`, `#`, `A`-`D` (either case) are tones;
/// a comma is a pause; spaces, dashes, dots, brackets and `+` are ignored
/// (phone-number formatting); anything else is an error.
fn dtmf_steps(digits: &str) -> Result<Vec<DtmfStep>, DtmfError> {
    let mut steps = Vec::new();
    for c in digits.chars() {
        if let Some((lo, hi)) = dtmf_pair(c) {
            steps.push(DtmfStep::Tone(lo, hi));
        } else if c == ',' {
            steps.push(DtmfStep::Pause);
        } else if !(c.is_whitespace() || matches!(c, '-' | '.' | '(' | ')' | '+')) {
            return Err(DtmfError::Invalid(c));
        }
    }
    if !steps.iter().any(|s| matches!(s, DtmfStep::Tone(..))) {
        return Err(DtmfError::Empty);
    }
    Ok(steps)
}

fn ms_frames(ms: f64, rate: u32) -> usize {
    (ms.max(0.0) * 0.001 * rate as f64).round() as usize
}

/// Length in frames of [`dtmf`]'s result, without making it.
pub fn dtmf_frames(digits: &str, rate: u32, tone_ms: f64, gap_ms: f64) -> Result<usize, DtmfError> {
    let steps = dtmf_steps(digits)?;
    let (tone, gap) = (ms_frames(tone_ms, rate), ms_frames(gap_ms, rate));
    let pause = (DTMF_PAUSE_SECS * rate as f64).round() as usize;
    let tones = steps.iter().filter(|s| matches!(s, DtmfStep::Tone(..))).count();
    let pauses = steps.len() - tones;
    Ok(tones * tone + (tones - 1) * gap + pauses * pause)
}

/// Telephone keypad tones for `digits` (see [`dtmf_steps`] for what's read):
/// each key's two frequencies at half of `gain` each, so the pair can't go
/// past `gain`, `tone_ms` long with 5 ms raised-cosine ramps at both ends;
/// `gap_ms` of silence between tones; a comma adds [`DTMF_PAUSE_SECS`] of
/// silence where it is. The same signal in every channel.
pub fn dtmf(digits: &str, rate: u32, channels: usize, tone_ms: f64, gap_ms: f64, gain: f32) -> Result<Audio, DtmfError> {
    let steps = dtmf_steps(digits)?;
    let total = dtmf_frames(digits, rate, tone_ms, gap_ms)?;
    let (tone, gap) = (ms_frames(tone_ms, rate), ms_frames(gap_ms, rate));
    let pause = (DTMF_PAUSE_SECS * rate as f64).round() as usize;
    let ramp = (DTMF_RAMP_SECS * rate as f64).min(tone as f64 / 2.0);
    let gain = gain as f64 * 0.5;
    let mut out = Vec::with_capacity(total);
    let mut toned = false;
    for step in steps {
        match step {
            DtmfStep::Pause => out.resize(out.len() + pause, 0.0),
            DtmfStep::Tone(lo, hi) => {
                if toned {
                    out.resize(out.len() + gap, 0.0);
                }
                toned = true;
                let (wl, wh) = (TAU * lo / rate as f64, TAU * hi / rate as f64);
                out.extend((0..tone).map(|i| {
                    let edge = i.min(tone - 1 - i) as f64;
                    let w = if edge < ramp { 0.5 - 0.5 * (std::f64::consts::PI * edge / ramp).cos() } else { 1.0 };
                    let x = i as f64;
                    (((wl * x).sin() + (wh * x).sin()) * gain * w) as f32
                }));
            }
        }
    }
    debug_assert_eq!(out.len(), total);
    let channels = channels.max(1);
    Ok(Audio::from_planar(rate, vec![out; channels]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44100;

    fn peak(a: &Audio, ch: usize) -> f32 {
        (0..a.len()).map(|i| a.sample(ch, i).abs()).fold(0.0, f32::max)
    }

    /// Count upward zero crossings in a range, to measure frequency.
    fn crossings(a: &Audio, from: usize, to: usize) -> usize {
        (from + 1..to).filter(|&i| a.sample(0, i - 1) < 0.0 && a.sample(0, i) >= 0.0).count()
    }

    /// Amplitude of the `freq` component in channel 0 over `range`
    /// (Goertzel). Exact for a whole number of cycles in the range.
    fn level_at(a: &Audio, range: std::ops::Range<usize>, freq: f64) -> f64 {
        let n = range.len() as f64;
        let w = TAU * freq / a.rate() as f64;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for i in range {
            let s = a.sample(0, i) as f64 + coeff * s1 - s2;
            s2 = s1;
            s1 = s;
        }
        let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
        2.0 * power.max(0.0).sqrt() / n
    }

    #[test]
    fn every_generator_is_finite_at_defaults_and_presets_fit() {
        for g in generators() {
            assert!(g.is_generator());
            for p in g.presets() {
                assert_eq!(p.values.len(), g.params().len(), "{} preset {}", g.id(), p.name);
                for (v, s) in p.values.iter().zip(g.params()) {
                    assert_eq!(s.clamp(*v), *v, "{} preset {} value {v} out of range for {}", g.id(), p.name, s.id);
                }
            }
            for (ch, params) in [(1, g.defaults()), (2, g.defaults())] {
                let a = generate(*g, &params, RATE, ch, RATE as usize);
                assert_eq!(a.len(), RATE as usize);
                assert_eq!(a.channels(), ch);
                for c in 0..ch {
                    assert!((0..a.len()).all(|i| a.sample(c, i).is_finite()));
                    assert!(peak(&a, c) > 0.05, "{} is silent", g.id());
                    assert!(peak(&a, c) <= 1.0, "{} clips", g.id());
                }
            }
            for p in g.presets() {
                let a = generate(*g, p.values, RATE, 2, RATE as usize / 2);
                assert!((0..a.len()).all(|i| a.sample(0, i).is_finite() && a.sample(0, i).abs() <= 1.5));
            }
        }
    }

    #[test]
    fn tone_is_at_the_requested_frequency_and_level() {
        // 1 kHz sine at -6 dB for one second.
        let a = generate(&Tone, &[0.0, 1000.0, 1000.0, 1.0, -6.0, 5.0], RATE, 2, RATE as usize);
        let c = crossings(&a, 0, a.len());
        assert!((999..=1001).contains(&c), "{c} cycles");
        assert!((peak(&a, 0) - 0.501).abs() < 0.01, "{}", peak(&a, 0));
        // Both channels identical; starts and ends silent (fade).
        assert_eq!(a.sample(0, 1000), a.sample(1, 1000));
        assert_eq!(a.sample(0, 0), 0.0);
        assert!(a.sample(0, a.len() - 1).abs() < 0.01);
    }

    #[test]
    fn sweep_rises_in_frequency() {
        let a = generate(&Tone, &[0.0, 100.0, 2000.0, 0.0, -6.0, 5.0], RATE, 1, RATE as usize);
        let tenth = a.len() / 10;
        let early = crossings(&a, 0, tenth);
        let late = crossings(&a, a.len() - tenth, a.len());
        assert!(late > early * 5, "early {early}, late {late}");
    }

    // ------------------------------------------------------------------ FM

    /// A steady operator (no decay, full sustain, short release).
    const fn steady(r: f32, level: f32) -> [f32; FM_OP_LEN] {
        ratio(r, level, 0.0, 0.0, 100.0, 5.0)
    }

    #[test]
    fn fm_params_are_laid_out_as_the_constants_say() {
        let p = FmSynth.params();
        assert_eq!(p.len(), FM_LEN);
        assert_eq!(p[FM_ALG].id, "algorithm");
        assert_eq!(p[FM_BASE].id, "carrier");
        assert_eq!(p[FM_VOL].id, "volume");
        assert_eq!(p[FM_FB].id, "feedback");
        for k in 0..4 {
            let at = |j: usize| p[FM_OP0 + k * FM_OP_LEN + j].id;
            let n = k + 1;
            assert_eq!(at(OP_MODE), format!("op{n}_freq_mode"));
            assert_eq!(at(OP_RATIO), format!("op{n}_ratio"));
            assert_eq!(at(OP_FIXED), format!("op{n}_fixed"));
            assert_eq!(at(OP_LEVEL), format!("op{n}_level"));
            assert_eq!(at(OP_ATTACK), format!("op{n}_attack"));
            assert_eq!(at(OP_DECAY), format!("op{n}_decay"));
            assert_eq!(at(OP_SUSTAIN), format!("op{n}_sustain"));
            assert_eq!(at(OP_RELEASE), format!("op{n}_release"));
        }
        let mut ids: Vec<&str> = p.iter().map(|s| s.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), FM_LEN, "duplicate param ids");
        assert_eq!(FM_ALGORITHMS.len(), FM_MODS.len());
        assert_eq!(FM_ALGORITHMS.len(), FM_CARRIERS.len());
    }

    /// Every algorithm uses every operator, and modulators only feed
    /// lower-numbered operators (so running 4, 3, 2, 1 is right).
    #[test]
    fn fm_algorithms_are_well_formed() {
        for (a, (mods, carriers)) in FM_MODS.iter().zip(FM_CARRIERS).enumerate() {
            assert!(carriers != 0, "algorithm {a} has no carrier");
            for k in 0..4 {
                assert_eq!(mods[k] & ((1u8 << (k + 1)) - 1), 0, "algorithm {a}: operator {} fed by a lower one", k + 1);
                let feeds = mods.iter().any(|m| m & (1 << k) != 0);
                let heard = carriers & (1 << k) != 0;
                assert!(feeds || heard, "algorithm {a}: operator {} unused", k + 1);
                assert!(!(feeds && heard), "algorithm {a}: operator {} both carrier and modulator", k + 1);
            }
        }
    }

    #[test]
    fn fm_carrier_alone_is_a_sine_at_the_base_frequency() {
        let p = fm(0.0, 500.0, -6.0, [steady(1.0, 100.0), steady(2.0, 0.0), OFF, OFF], 0.0);
        let a = generate(&FmSynth, &p, RATE, 1, RATE as usize);
        let c = crossings(&a, 0, a.len());
        assert!((499..=501).contains(&c), "{c}");
        assert!((peak(&a, 0) - 0.501).abs() < 0.01, "{}", peak(&a, 0));
        // Pure: the whole level is at 500 Hz.
        let mid = RATE as usize / 4..RATE as usize * 3 / 4;
        assert!((level_at(&a, mid.clone(), 500.0) - 0.501).abs() < 0.01);
        assert!(level_at(&a, mid, 1000.0) < 0.001);
    }

    #[test]
    fn fm_fixed_frequency_ignores_the_base() {
        let mut op1 = steady(1.0, 100.0);
        op1[OP_MODE] = 1.0;
        op1[OP_FIXED] = 1000.0;
        let p = fm(0.0, 220.0, -6.0, [op1, OFF, OFF, OFF], 0.0);
        let a = generate(&FmSynth, &p, RATE, 1, RATE as usize);
        let c = crossings(&a, 0, a.len());
        assert!((999..=1001).contains(&c), "{c}");
        // And the field shown follows the mode.
        assert!(!fm_ratio_shown::<0>(&p) && fm_fixed_shown::<0>(&p));
        assert!(fm_ratio_shown::<1>(&p) && !fm_fixed_shown::<1>(&p));
    }

    /// A modulator at 10% (index 1) on a carrier: the carrier keeps J0(1) of
    /// its level and the first sidebands get J1(1), as FM theory says.
    #[test]
    fn fm_modulator_level_is_the_modulation_index() {
        let p = fm(0.0, 300.0, 0.0, [steady(1.0, 100.0), steady(3.0, 10.0), OFF, OFF], 0.0);
        let a = generate(&FmSynth, &p, RATE, 1, RATE as usize);
        // Half a second in the middle: whole cycles of every component.
        let mid = RATE as usize / 4..RATE as usize * 3 / 4;
        let (j0, j1, j2) = (0.765_198, 0.440_051, 0.114_903);
        let at = |f| level_at(&a, mid.clone(), f);
        assert!((at(300.0) - j0).abs() < 0.01, "carrier {}", at(300.0));
        assert!((at(1200.0) - j1).abs() < 0.01, "upper sideband {}", at(1200.0));
        assert!((at(600.0) - j1).abs() < 0.01, "lower sideband (folded) {}", at(600.0));
        assert!((at(2100.0) - j2).abs() < 0.01, "second sideband {}", at(2100.0));
    }

    /// Additive: each operator is heard at its own frequency, at its share.
    #[test]
    fn fm_additive_algorithm_mixes_the_four_operators() {
        let p = fm(7.0, 200.0, 0.0, [steady(1.0, 100.0), steady(2.0, 100.0), steady(3.0, 100.0), steady(4.0, 100.0)], 0.0);
        let a = generate(&FmSynth, &p, RATE, 1, RATE as usize);
        let mid = RATE as usize / 4..RATE as usize * 3 / 4;
        for f in [200.0, 400.0, 600.0, 800.0] {
            let l = level_at(&a, mid.clone(), f);
            assert!((l - 0.25).abs() < 0.01, "{f} Hz: {l}");
        }
        assert!(peak(&a, 0) <= 1.0);
    }

    #[test]
    fn fm_algorithms_sound_different() {
        let ops = [steady(1.0, 100.0), steady(2.0, 30.0), steady(3.0, 30.0), steady(1.5, 30.0)];
        let renders: Vec<Audio> =
            (0..FM_ALGORITHMS.len()).map(|alg| generate(&FmSynth, &fm(alg as f32, 220.0, -6.0, ops, 20.0), RATE, 1, 8820)).collect();
        for i in 0..renders.len() {
            for j in i + 1..renders.len() {
                let diff: f32 = (0..8820).map(|n| (renders[i].sample(0, n) - renders[j].sample(0, n)).abs()).sum();
                assert!(diff / 8820.0 > 0.01, "algorithms {i} and {j} sound the same ({})", diff / 8820.0);
            }
        }
    }

    #[test]
    fn fm_envelope_decays_to_sustain_then_releases_at_the_end() {
        // Attack 0, decay 100 ms to 50%, release 200 ms, at 0 dB.
        let p = fm(0.0, 1000.0, 0.0, [ratio(1.0, 100.0, 0.0, 100.0, 50.0, 200.0), OFF, OFF, OFF], 0.0);
        let a = generate(&FmSynth, &p, RATE, 1, RATE as usize);
        let window = |from_ms: usize| {
            let from = from_ms * RATE as usize / 1000;
            (from..from + 441).map(|i| a.sample(0, i).abs()).fold(0.0, f32::max)
        };
        assert!(window(5) > 0.85, "start {}", window(5));
        assert!((window(300) - 0.5).abs() < 0.01, "sustain {}", window(300));
        assert!((window(790) - 0.5).abs() < 0.01, "before release {}", window(790));
        assert!(window(900) < 0.2, "releasing {}", window(900));
        assert!(window(989) < 0.01, "end {}", window(989));
        // Envelope maths: exact ends, and the release starts from the level.
        let e = FmEnv { attack: 100.0, decay: 100.0, sustain: 0.25, release: 50.0 };
        assert_eq!(e.at(0.0, 1000.0), 0.0);
        assert_eq!(e.at(100.0, 1000.0), 1.0);
        assert_eq!(e.at(200.0, 1000.0), 0.25);
        assert_eq!(e.at(950.0, 1000.0), 0.25);
        assert!(e.at(1000.0, 1000.0).abs() < 1e-12);
        // A release longer than the sound takes half of it.
        let e = FmEnv { attack: 0.0, decay: 0.0, sustain: 1.0, release: 1e9 };
        assert_eq!(e.at(499.0, 1000.0), 1.0);
        assert!(e.at(750.0, 1000.0) < 1.0 && e.at(750.0, 1000.0) > 0.0);
    }

    #[test]
    fn fm_feedback_adds_harmonics() {
        let plain = fm(7.0, 200.0, 0.0, [OFF, OFF, OFF, steady(1.0, 100.0)], 0.0);
        let fed = fm(7.0, 200.0, 0.0, [OFF, OFF, OFF, steady(1.0, 100.0)], 100.0);
        let mid = RATE as usize / 4..RATE as usize * 3 / 4;
        let a = generate(&FmSynth, &plain, RATE, 1, RATE as usize);
        let b = generate(&FmSynth, &fed, RATE, 1, RATE as usize);
        // Additive with one operator heard: a quarter level.
        assert!((level_at(&a, mid.clone(), 200.0) - 0.25).abs() < 0.01);
        assert!(level_at(&a, mid.clone(), 400.0) < 0.001);
        assert!(level_at(&b, mid, 400.0) > 0.02);
    }

    // ---------------------------------------------------------------- DTMF

    #[test]
    fn dtmf_keys_map_to_the_standard_pairs() {
        assert_eq!(dtmf_pair('1'), Some((697.0, 1209.0)));
        assert_eq!(dtmf_pair('5'), Some((770.0, 1336.0)));
        assert_eq!(dtmf_pair('9'), Some((852.0, 1477.0)));
        assert_eq!(dtmf_pair('0'), Some((941.0, 1336.0)));
        assert_eq!(dtmf_pair('*'), Some((941.0, 1209.0)));
        assert_eq!(dtmf_pair('#'), Some((941.0, 1477.0)));
        assert_eq!(dtmf_pair('A'), Some((697.0, 1633.0)));
        assert_eq!(dtmf_pair('d'), Some((941.0, 1633.0)));
        assert_eq!(dtmf_pair('E'), None);
        assert_eq!(dtmf_pair(','), None);
    }

    #[test]
    fn dtmf_reads_formatting_pauses_and_rejects_the_rest() {
        assert_eq!(dtmf("", RATE, 1, 100.0, 100.0, 0.5).unwrap_err(), DtmfError::Empty);
        assert_eq!(dtmf(" - , ", RATE, 1, 100.0, 100.0, 0.5).unwrap_err(), DtmfError::Empty);
        assert_eq!(dtmf("555 x123", RATE, 1, 100.0, 100.0, 0.5).unwrap_err(), DtmfError::Invalid('x'));
        assert_eq!(dtmf_frames("12E", RATE, 100.0, 100.0), Err(DtmfError::Invalid('E')));
        // Formatting is ignored: the same as the bare digits.
        let a = dtmf("+1 (555) 012-3.4", RATE, 1, 50.0, 30.0, 0.5).unwrap();
        let b = dtmf("155501234", RATE, 1, 50.0, 30.0, 0.5).unwrap();
        assert_eq!(crate::test_util::samples(&a), crate::test_util::samples(&b));
    }

    #[test]
    fn dtmf_lengths_are_tones_gaps_and_pauses() {
        // 3 tones of 100 ms, 2 gaps of 50 ms; a comma adds a second.
        let n = |s: &str| dtmf_frames(s, RATE, 100.0, 50.0).unwrap();
        assert_eq!(n("123"), 3 * 4410 + 2 * 2205);
        assert_eq!(n("1,23"), 3 * 4410 + 2 * 2205 + 44100);
        assert_eq!(n(",1"), 4410 + 44100);
        assert_eq!(n("7"), 4410);
        let a = dtmf("1,23", RATE, 2, 100.0, 50.0, 0.5).unwrap();
        assert_eq!(a.len(), n("1,23"));
        assert_eq!(a.channels(), 2);
        assert_eq!(a.rate(), RATE);
        // Silence where the gaps and pause are; channels identical.
        assert!((4410..4410 + 44100 + 2205).all(|i| a.sample(0, i) == 0.0));
        assert!((0..a.len()).all(|i| a.sample(0, i) == a.sample(1, i)));
    }

    #[test]
    fn dtmf_tones_have_their_two_frequencies_and_nothing_else() {
        // 1.2 s per key: Goertzel over one second in the steady middle of
        // each tone (a whole number of cycles of every DTMF frequency).
        let keys = "123A456B789C*0#D";
        let (tone, gap) = (52920, 4410);
        let a = dtmf(keys, RATE, 1, 1200.0, 100.0, db_to_gain(-6.0)).unwrap();
        for (n, key) in keys.chars().enumerate() {
            let (lo, hi) = dtmf_pair(key).unwrap();
            let start = n * (tone + gap);
            let mid = start + 4410..start + 4410 + RATE as usize;
            for f in DTMF_LOW.iter().chain(&DTMF_HIGH) {
                let l = level_at(&a, mid.clone(), *f);
                if *f == lo || *f == hi {
                    assert!((l - 0.2506).abs() < 0.002, "{key}: {f} Hz at {l}");
                } else {
                    assert!(l < 0.001, "{key}: stray {f} Hz at {l}");
                }
            }
        }
        // The pair never goes past the volume.
        assert!(peak(&a, 0) <= db_to_gain(-6.0) + 1e-6);
    }

    #[test]
    fn dtmf_tones_ramp_in_and_out() {
        let a = dtmf("5", RATE, 1, 100.0, 0.0, 1.0).unwrap();
        assert_eq!(a.sample(0, 0), 0.0);
        assert_eq!(a.sample(0, a.len() - 1), 0.0);
        // Within the first 5 ms the level stays below the raised cosine.
        let ramp = 220;
        for i in 0..ramp {
            let w = 0.5 - 0.5 * (std::f64::consts::PI * i as f64 / ramp as f64).cos();
            assert!(a.sample(0, i).abs() as f64 <= w + 1e-6, "{i}");
        }
        // Very short tones still start and end at zero.
        let b = dtmf("5", RATE, 1, 2.0, 0.0, 1.0).unwrap();
        assert_eq!(b.len(), 88);
        assert_eq!(b.sample(0, 0), 0.0);
        assert_eq!(b.sample(0, 87), 0.0);
        assert!((0..b.len()).all(|i| b.sample(0, i).is_finite() && b.sample(0, i).abs() <= 1.0));
    }
}
