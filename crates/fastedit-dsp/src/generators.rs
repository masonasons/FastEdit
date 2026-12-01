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

/// Two-operator FM synthesis in the spirit of Sound Forge's FM Synthesis: a
/// sine modulator (with optional self-feedback) phase-modulates a sine
/// carrier. The modulation index moves from its start to its end value over
/// the length, which is what gives bells, pianos and brass their character.
pub struct FmSynth;

// Past 100% feedback the modulator turns to noise, as on a DX7.
static FM_PARAMS: [ParamSpec; 8] = [
    ParamSpec::number("carrier", "Carrier frequency", "Hz", 20.0, 8000.0, 220.0, 10.0, 1).limits(1.0, FREQ_LIMIT),
    ParamSpec::number("ratio", "Modulator to carrier ratio", "", 0.1, 16.0, 2.0, 0.05, 2).limits(0.001, 100.0),
    ParamSpec::number("index_start", "Modulation index at start", "", 0.0, 20.0, 5.0, 0.5, 2).limits(0.0, 200.0),
    ParamSpec::number("index_end", "Modulation index at end", "", 0.0, 20.0, 0.0, 0.5, 2).limits(0.0, 200.0),
    ParamSpec::number("feedback", "Modulator feedback", "%", 0.0, 100.0, 0.0, 5.0, 0).limits(0.0, 400.0),
    ParamSpec::number("attack", "Attack", "ms", 0.0, 5000.0, 5.0, 5.0, 0).limits(0.0, 60000.0),
    ParamSpec::number("release", "Release", "ms", 0.0, 10000.0, 500.0, 50.0, 0).limits(0.0, 60000.0),
    ParamSpec::number("volume", "Volume", "dB", -60.0, 0.0, -6.0, 1.0, 1).limits(-120.0, 0.0),
];

static FM_PRESETS: [Preset; 9] = [
    Preset { name: "Plain sine", values: &[440.0, 1.0, 0.0, 0.0, 0.0, 5.0, 50.0, -6.0] },
    Preset { name: "Bell", values: &[440.0, 3.5, 8.0, 0.0, 0.0, 1.0, 1500.0, -6.0] },
    Preset { name: "Electric piano", values: &[220.0, 1.0, 3.0, 0.5, 0.0, 2.0, 600.0, -6.0] },
    Preset { name: "Brass", values: &[220.0, 1.0, 2.0, 6.0, 10.0, 80.0, 150.0, -6.0] },
    Preset { name: "Clarinet", values: &[220.0, 2.0, 2.0, 2.0, 0.0, 40.0, 100.0, -6.0] },
    Preset { name: "Bass", values: &[55.0, 1.0, 6.0, 1.0, 20.0, 2.0, 200.0, -6.0] },
    Preset { name: "Gong", values: &[110.0, 1.41, 10.0, 0.0, 30.0, 1.0, 2500.0, -6.0] },
    Preset { name: "Wood block", values: &[600.0, 2.76, 6.0, 0.0, 0.0, 0.0, 120.0, -6.0] },
    Preset { name: "Laser zap", values: &[2000.0, 0.5, 15.0, 0.0, 0.0, 0.0, 50.0, -6.0] },
];

struct FmProc {
    rate: f64,
    len: u64,
    carrier: Glide,
    ratio: Glide,
    index0: Glide,
    index1: Glide,
    feedback: Glide,
    gain: Glide,
    attack: f64,
    release: f64,
    pc: f64,
    pm: f64,
    /// Last two modulator outputs (averaged for stable feedback, as the DX7 does).
    m1: f64,
    m2: f64,
}

impl Processor for FmProc {
    fn set_params(&mut self, p: &[f32]) {
        let lim = |i: usize| FM_PARAMS[i].clamp(p[i]);
        self.carrier.set(lim(0) as f64);
        self.ratio.set(lim(1) as f64);
        self.index0.set(lim(2) as f64);
        self.index1.set(lim(3) as f64);
        self.feedback.set((lim(4) / 100.0) as f64);
        self.attack = p[5].max(0.0) as f64 * 0.001 * self.rate;
        self.release = p[6].max(0.0) as f64 * 0.001 * self.rate;
        self.gain.set(db_to_gain(p[7]) as f64);
    }
    fn reset(&mut self) {
        for g in [&mut self.carrier, &mut self.ratio, &mut self.index0, &mut self.index1, &mut self.feedback, &mut self.gain] {
            g.snap();
        }
        self.pc = 0.0;
        self.pm = 0.0;
        self.m1 = 0.0;
        self.m2 = 0.0;
    }
    fn process(&mut self, pos: u64, bufs: &mut [&mut [f32]]) {
        let n = bufs.first().map_or(0, |b| b.len());
        let nyquist = self.rate * 0.499;
        for i in 0..n {
            let at = pos + i as u64;
            let fc = self.carrier.next().min(nyquist);
            let fm = (fc * self.ratio.next()).min(nyquist);
            let (i0, i1) = (self.index0.next(), self.index1.next());
            let fb = self.feedback.next();
            let g = self.gain.next();
            let t = if self.len > 1 { (at as f64 / (self.len - 1) as f64).min(1.0) } else { 0.0 };
            let index = i0 + (i1 - i0) * t;
            // Modulator with self-feedback (up to about 1.5 radians).
            let m = (self.pm * TAU + fb * 1.5 * (self.m1 + self.m2) * 0.5).sin();
            self.m2 = self.m1;
            self.m1 = m;
            let c = (self.pc * TAU + index * m).sin();
            self.pc = (self.pc + fc / self.rate).fract();
            self.pm = (self.pm + fm / self.rate).fract();
            // Attack from the start, release into the end.
            let p = at as f64;
            let left = self.len.saturating_sub(at) as f64;
            let env_a = if self.attack > 0.0 { (p / self.attack).min(1.0) } else { 1.0 };
            let env_r = if self.release > 0.0 { (left / self.release).min(1.0) } else { 1.0 };
            // A tiny fixed fade avoids a click even with zero attack/release.
            let v = (c * g * env_a * env_r * edge_fade(at, self.len, 0.002 * self.rate)) as f32;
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
        let mut f = FmProc {
            rate,
            len: ctx.range_len,
            carrier: Glide::new(220.0, rate),
            ratio: Glide::new(2.0, rate),
            index0: Glide::new(5.0, rate),
            index1: Glide::new(0.0, rate),
            feedback: Glide::new(0.0, rate),
            gain: Glide::new(0.5, rate),
            attack: 0.0,
            release: 0.0,
            pc: 0.0,
            pm: 0.0,
            m1: 0.0,
            m2: 0.0,
        };
        f.set_params(p);
        f.reset();
        Box::new(f)
    }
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

    #[test]
    fn fm_index_zero_is_a_plain_sine() {
        let a = generate(&FmSynth, &[500.0, 2.0, 0.0, 0.0, 0.0, 5.0, 5.0, -6.0], RATE, 1, RATE as usize);
        let c = crossings(&a, 0, a.len());
        assert!((499..=501).contains(&c), "{c}");
    }
}
