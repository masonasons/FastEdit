//! Time and Pitch (GoldWave's Effect > Time and Effect > Pitch), offline.
//!
//! Each has three modes:
//! - **Rate**: tape-style resampling (Kaiser-windowed sinc, anti-aliased when
//!   speeding up). Length and pitch change together.
//! - **Windowed**: Sonic's pitch-synchronous overlap-add (PICOLA), the time
//!   stretch under FastPlay's Speedy, ported from FastPlay's `deps/sonic`
//!   (Apache 2.0, Bill Cox) to `f32`. One pitch period is found on the mix of
//!   all channels, so every channel is spliced at the same points. Pitch
//!   shifting resamples and stretches back, like Sonic's own pitch setting.
//! - **Signalsmith Stretch**: FastPlay's copy of the library (MIT, header-only
//!   C++, `vendor/`, through `cpp/stretch_shim.cpp`), set up as FastPlay sets
//!   it up: `presetDefault` and no tonality limit by default, an `outputSeek` pre-roll so
//!   the output starts aligned with the input, 1024-frame input blocks with
//!   the fraction of an output frame carried between them, and a `flush` at
//!   the end for what the stretcher holds back.
//!
//! Output length is exactly the input length over the speed (rounded) for
//! Time, and the input length for Pitch (except Rate). It is capped so a
//! huge slow-down can't exhaust memory: the speed is raised until the result
//! fits in [`MAX_OUT_SAMPLES`].
//!
//! Engine settings (appended after the main params, the same indices in both
//! effects, each shown only for its engine): the resampler's quality (Fast /
//! Standard / Best kernels); Sonic's pitch range and its `quality` flag
//! (full-rate pitch search); Signalsmith's preset or custom block and
//! interval, and for Pitch its formant compensation, formant shift and
//! tonality limit. The defaults reproduce the engines as set up before.

use std::sync::OnceLock;

use crate::effects::NoOp;
use crate::{Cancelled, Category, Ctx, Effect, ParamSpec, Preset, Processor, Progress, Render};

const MODE_RATE: usize = 0;
const MODE_WINDOWED: usize = 1;
const MODE_SIGNALSMITH: usize = 2;

// Indices of the engine settings, the same in Time and Pitch.
const P_RATE_QUALITY: usize = 4;
const P_WIN_MIN_PITCH: usize = 5;
const P_WIN_MAX_PITCH: usize = 6;
const P_WIN_THOROUGH: usize = 7;
const P_SS_QUALITY: usize = 8;
const P_SS_BLOCK: usize = 9;
const P_SS_INTERVAL: usize = 10;
// Pitch only.
const P_SS_FORMANTS: usize = 11;
const P_SS_FORMANT_SHIFT: usize = 12;
const P_SS_TONALITY: usize = 13;

const SS_CUSTOM: usize = 2;

const RATE_QUALITIES: &[&str] = &["Fast", "Standard", "Best"];
const SS_QUALITIES: &[&str] = &["Default", "Cheaper", "Custom"];

fn mode_is_windowed(v: &[f32]) -> bool {
    choice(v, 0) == MODE_WINDOWED
}
fn mode_is_signalsmith(v: &[f32]) -> bool {
    choice(v, 0) == MODE_SIGNALSMITH
}
fn ss_custom_shown(v: &[f32]) -> bool {
    mode_is_signalsmith(v) && choice(v, P_SS_QUALITY) == SS_CUSTOM
}

// The engine settings shared by Time and Pitch (indices 5 to 10); the rate
// quality (index 4) differs in when it's shown.
const WIN_MIN_PITCH: ParamSpec =
    ParamSpec::number("win_min_pitch", "Lowest pitch to track", "Hz", 40.0, 200.0, 65.0, 5.0, 0)
        .limits(20.0, 400.0)
        .shown_when(mode_is_windowed);
const WIN_MAX_PITCH: ParamSpec =
    ParamSpec::number("win_max_pitch", "Highest pitch to track", "Hz", 200.0, 1000.0, 400.0, 10.0, 0)
        .limits(100.0, 2000.0)
        .shown_when(mode_is_windowed);
const WIN_THOROUGH: ParamSpec =
    ParamSpec::toggle("win_thorough", "Thorough pitch search (slower, fewer glitches)", false)
        .shown_when(mode_is_windowed);
const SS_QUALITY: ParamSpec = ParamSpec::choice("ss_quality", "Quality", SS_QUALITIES, 0).shown_when(mode_is_signalsmith);
// presetDefault: 120 ms blocks every 30 ms.
const SS_BLOCK: ParamSpec = ParamSpec::number("ss_block", "Block length", "ms", 20.0, 250.0, 120.0, 5.0, 0)
    .limits(10.0, 500.0)
    .shown_when(ss_custom_shown);
const SS_INTERVAL: ParamSpec = ParamSpec::number("ss_interval", "Interval", "ms", 5.0, 100.0, 30.0, 1.0, 0)
    .limits(2.0, 250.0)
    .shown_when(ss_custom_shown);

/// Sonic settings from clamped values.
#[derive(Clone, Copy)]
struct WinOptions {
    min_pitch: f32,
    max_pitch: f32,
    thorough: bool,
}

impl WinOptions {
    fn from(p: &[f32]) -> Self {
        Self { min_pitch: p[P_WIN_MIN_PITCH], max_pitch: p[P_WIN_MAX_PITCH], thorough: p[P_WIN_THOROUGH] >= 0.5 }
    }
}

/// Signalsmith settings from clamped values; the formant and tonality ones
/// stay neutral for Time.
#[derive(Clone, Copy)]
struct SsOptions {
    quality: usize,
    block_ms: f32,
    interval_ms: f32,
    preserve_formants: bool,
    formant_semitones: f32,
    tonality_hz: f32,
}

impl SsOptions {
    fn from(p: &[f32]) -> Self {
        let get = |i: usize| p.get(i).copied().unwrap_or(0.0);
        Self {
            quality: choice(p, P_SS_QUALITY).min(SS_CUSTOM),
            block_ms: p[P_SS_BLOCK],
            interval_ms: p[P_SS_INTERVAL],
            preserve_formants: get(P_SS_FORMANTS) >= 0.5,
            formant_semitones: get(P_SS_FORMANT_SHIFT),
            tonality_hz: get(P_SS_TONALITY),
        }
    }
}

/// Most samples (frames × channels) a result may have: 512 MB of `f32`,
/// about 25 minutes of 44.1 kHz stereo. Longer inputs may keep their length.
const MAX_OUT_SAMPLES: usize = 1 << 27;

/// Index of a choice parameter.
fn choice(v: &[f32], i: usize) -> usize {
    match v.get(i) {
        Some(x) if x.is_finite() && *x > 0.0 => x.round() as usize,
        _ => 0,
    }
}

fn semitones_to_factor(st: f32) -> f64 {
    2f64.powf(st as f64 / 12.0)
}

/// Values clamped to the hard limits, one per parameter.
fn clamped(specs: &[ParamSpec], params: &[f32]) -> Vec<f32> {
    specs.iter().enumerate().map(|(i, p)| p.clamp(params.get(i).copied().unwrap_or(p.default))).collect()
}

fn sane_rate(rate: f32) -> f32 {
    if rate.is_finite() { rate.clamp(1000.0, 768_000.0) } else { 44100.0 }
}

/// `speed`, raised if needed so `n` frames over it fit the output cap.
fn limit_speed(n: usize, channels: usize, speed: f64, max_samples: usize) -> f64 {
    let max_frames = (max_samples / channels.max(1)).max(n).max(1);
    if n as f64 / speed > max_frames as f64 { n as f64 / max_frames as f64 } else { speed }
}

fn stretched_len(n: usize, speed: f64) -> usize {
    ((n as f64 / speed).round() as usize).max(1)
}

fn replace(input: &mut [Vec<f32>], out: Vec<Vec<f32>>) {
    for (d, s) in input.iter_mut().zip(out) {
        *d = s;
    }
}

// ======================================================================= Time

pub struct Time;

const TIME_MODES: &[&str] = &["Rate (changes pitch too)", "Windowed (keeps pitch)", "Signalsmith Stretch (keeps pitch)"];

fn time_unit_shown(v: &[f32]) -> bool {
    choice(v, 0) == MODE_RATE
}
fn time_semitones_shown(v: &[f32]) -> bool {
    choice(v, 0) == MODE_RATE && choice(v, 1) == 1
}
fn time_speed_shown(v: &[f32]) -> bool {
    !time_semitones_shown(v)
}

static TIME_PARAMS: [ParamSpec; 11] = [
    ParamSpec::choice("mode", "Mode", TIME_MODES, 2),
    ParamSpec::choice("unit", "Unit", &["Percent", "Semitones"], 0).shown_when(time_unit_shown),
    ParamSpec::number("speed", "Speed (100 is unchanged, 200 twice as fast)", "%", 25.0, 400.0, 100.0, 5.0, 1)
        .limits(1.0, 2000.0)
        .shown_when(time_speed_shown),
    ParamSpec::number("semitones", "Semitones (12 is an octave up and twice as fast)", "", -24.0, 24.0, 0.0, 1.0, 2)
        .limits(-60.0, 60.0)
        .shown_when(time_semitones_shown),
    // Only Rate resamples in Time.
    ParamSpec::choice("rate_quality", "Resampling quality", RATE_QUALITIES, 1).shown_when(time_unit_shown),
    WIN_MIN_PITCH,
    WIN_MAX_PITCH,
    WIN_THOROUGH,
    SS_QUALITY,
    SS_BLOCK,
    SS_INTERVAL,
];

/// Speed factor (2 = twice as fast) from clamped Time values.
fn time_factor(p: &[f32]) -> f64 {
    if time_semitones_shown(p) { semitones_to_factor(p[3]) } else { p[2] as f64 / 100.0 }
}

impl Effect for Time {
    fn id(&self) -> &'static str {
        "time"
    }
    fn name(&self) -> &'static str {
        "&Time..."
    }
    fn category(&self) -> Category {
        Category::Special
    }
    fn params(&self) -> &'static [ParamSpec] {
        &TIME_PARAMS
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
    /// Progress counts output frames ("Resampling": per channel; "Stretching").
    /// `input` is untouched if cancelled.
    fn offline_progress(
        &self,
        input: &mut [Vec<f32>],
        params: &[f32],
        rate: f32,
        progress: &Progress,
    ) -> Result<(), Cancelled> {
        progress.check()?;
        let n = input.first().map_or(0, Vec::len);
        if n == 0 {
            return Ok(());
        }
        let p = clamped(&TIME_PARAMS, params);
        let speed = time_factor(&p);
        if speed == 1.0 {
            return Ok(());
        }
        let speed = limit_speed(n, input.len(), speed, MAX_OUT_SAMPLES);
        let rate = sane_rate(rate);
        let len = stretched_len(n, speed);
        let win = WinOptions::from(&p);
        progress.set_done(0);
        let out = match choice(&p, 0) {
            MODE_RATE => {
                progress.set_stage("Resampling");
                progress.set_total((len * input.len()) as u64);
                resample_all(input, speed, len, choice(&p, P_RATE_QUALITY), progress)?
            }
            MODE_WINDOWED => {
                progress.set_stage("Stretching");
                progress.set_total(len as u64);
                sonic::stretch(input, speed, rate, len, win, progress)?
            }
            _ => {
                progress.set_stage("Stretching");
                progress.set_total(len as u64);
                match signalsmith::stretch(input, speed, 1.0, rate, len, SsOptions::from(&p), progress) {
                    Ok(out) => out,
                    Err(signalsmith::Fail::Cancelled) => return Err(Cancelled),
                    // Only if the stretcher couldn't be allocated.
                    Err(signalsmith::Fail::Engine) => {
                        progress.set_done(0);
                        sonic::stretch(input, speed, rate, len, win, progress)?
                    }
                }
            }
        };
        replace(input, out);
        Ok(())
    }
}

// ====================================================================== Pitch

pub struct Pitch;

const PITCH_MODES: &[&str] = &["Rate (changes length too)", "Windowed", "Signalsmith Stretch"];

fn pitch_semitones_shown(v: &[f32]) -> bool {
    choice(v, 1) == 0
}
fn pitch_percent_shown(v: &[f32]) -> bool {
    choice(v, 1) == 1
}

/// Rate resamples, and so does Windowed (resample, then stretch back).
fn pitch_rate_quality_shown(v: &[f32]) -> bool {
    matches!(choice(v, 0), MODE_RATE | MODE_WINDOWED)
}

static PITCH_PARAMS: [ParamSpec; 14] = [
    ParamSpec::choice("mode", "Mode", PITCH_MODES, 2),
    ParamSpec::choice("unit", "Unit", &["Semitones", "Percent"], 0),
    ParamSpec::number("semitones", "Semitones (12 is an octave up)", "", -24.0, 24.0, 0.0, 1.0, 2)
        .limits(-60.0, 60.0)
        .shown_when(pitch_semitones_shown),
    ParamSpec::number("percent", "Pitch (100 is unchanged, 200 an octave up)", "%", 25.0, 400.0, 100.0, 5.0, 1)
        .limits(1.0, 2000.0)
        .shown_when(pitch_percent_shown),
    ParamSpec::choice("rate_quality", "Resampling quality", RATE_QUALITIES, 1).shown_when(pitch_rate_quality_shown),
    WIN_MIN_PITCH,
    WIN_MAX_PITCH,
    WIN_THOROUGH,
    SS_QUALITY,
    SS_BLOCK,
    SS_INTERVAL,
    ParamSpec::toggle("ss_formants", "Preserve formants (keeps voices natural)", false).shown_when(mode_is_signalsmith),
    ParamSpec::number("ss_formant_shift", "Formant shift", "semitones", -12.0, 12.0, 0.0, 1.0, 1)
        .limits(-24.0, 24.0)
        .shown_when(mode_is_signalsmith),
    ParamSpec::number("ss_tonality", "Tonality limit (0 is off)", "Hz", 0.0, 20000.0, 0.0, 500.0, 0)
        .shown_when(mode_is_signalsmith),
];

/// Frequency factor (2 = an octave up) from clamped Pitch values.
fn pitch_factor(p: &[f32]) -> f64 {
    if pitch_percent_shown(p) { p[3] as f64 / 100.0 } else { semitones_to_factor(p[2]) }
}

impl Effect for Pitch {
    fn id(&self) -> &'static str {
        "pitch"
    }
    fn name(&self) -> &'static str {
        "&Pitch..."
    }
    fn category(&self) -> Category {
        Category::Special
    }
    fn params(&self) -> &'static [ParamSpec] {
        &PITCH_PARAMS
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
    /// Progress counts output frames of each phase ("Resampling": per
    /// channel; "Stretching"); Windowed has both phases in one total.
    /// `input` is untouched if cancelled.
    fn offline_progress(
        &self,
        input: &mut [Vec<f32>],
        params: &[f32],
        rate: f32,
        progress: &Progress,
    ) -> Result<(), Cancelled> {
        progress.check()?;
        let n = input.first().map_or(0, Vec::len);
        if n == 0 {
            return Ok(());
        }
        let p = clamped(&PITCH_PARAMS, params);
        let factor = pitch_factor(&p);
        // Signalsmith can move the formants without transposing.
        let formants_only = choice(&p, 0) == MODE_SIGNALSMITH && p[P_SS_FORMANT_SHIFT] != 0.0;
        if factor == 1.0 && !formants_only {
            return Ok(());
        }
        let rate = sane_rate(rate);
        let quality = choice(&p, P_RATE_QUALITY);
        let win = WinOptions::from(&p);
        progress.set_done(0);
        let out = match choice(&p, 0) {
            MODE_RATE => {
                let speed = limit_speed(n, input.len(), factor, MAX_OUT_SAMPLES);
                let len = stretched_len(n, speed);
                progress.set_stage("Resampling");
                progress.set_total((len * input.len()) as u64);
                resample_all(input, speed, len, quality, progress)?
            }
            MODE_WINDOWED => windowed_pitch(input, factor, rate, quality, win, progress)?,
            _ => {
                progress.set_stage("Stretching");
                progress.set_total(n as u64);
                match signalsmith::stretch(input, 1.0, factor, rate, n, SsOptions::from(&p), progress) {
                    Ok(out) => out,
                    Err(signalsmith::Fail::Cancelled) => return Err(Cancelled),
                    // Only if the stretcher couldn't be allocated.
                    Err(signalsmith::Fail::Engine) => windowed_pitch(input, factor, rate, quality, win, progress)?,
                }
            }
        };
        replace(input, out);
        Ok(())
    }
}

/// Pitch by `factor` keeping the length: resample and Sonic-stretch back,
/// in whichever order keeps the intermediate no longer than the input.
/// Sets the progress total to both phases' output frames (the resampler's
/// per channel) and the stage to each phase in turn.
fn windowed_pitch(
    input: &mut [Vec<f32>],
    factor: f64,
    rate: f32,
    quality: usize,
    win: WinOptions,
    progress: &Progress,
) -> Result<Vec<Vec<f32>>, Cancelled> {
    let n = input[0].len();
    let channels = input.len();
    progress.set_done(0);
    if factor > 1.0 {
        // Up: resample (shorter, higher), then stretch back to n frames.
        let m = stretched_len(n, factor);
        progress.set_total((m * channels + n) as u64);
        progress.set_stage("Resampling");
        let mut tmp = resample_all(input, factor, m, quality, progress)?;
        progress.set_stage("Stretching");
        sonic::stretch(&mut tmp, m as f64 / n as f64, rate, n, win, progress)
    } else {
        // Down: stretch shorter keeping pitch, then resample out to n frames.
        let m = ((n as f64 * factor).round() as usize).max(1);
        progress.set_total((m + n * channels) as u64);
        progress.set_stage("Stretching");
        let tmp = sonic::stretch(input, n as f64 / m as f64, rate, m, win, progress)?;
        progress.set_stage("Resampling");
        resample_all(&tmp, m as f64 / n as f64, n, quality, progress)
    }
}

// ================================================================ Resampling

/// Kaiser-windowed sinc, tabulated over its zero crossings.
struct Kernel {
    table: Vec<f32>,
    zero_crossings: usize,
    cutoff: f64,
}

/// One kernel design (the Resampling quality choice).
struct Design {
    /// Zero crossings each side of the centre.
    zero_crossings: usize,
    /// Kaiser beta (stopband attenuation ≈ beta / 0.1102 + 8.7 dB).
    beta: f64,
    /// Cutoff as a fraction of the lower Nyquist frequency. The transition
    /// band (its full width about (A − 8) · cutoff / (4.57 · zero crossings
    /// · π) of Nyquist, A the attenuation in dB) is centred on it and must
    /// end below 1, so nothing folds back; the longer the kernel, the
    /// narrower the band and the higher the cutoff can go.
    cutoff: f64,
}

const DESIGNS: [Design; 3] = [
    // Fast: about 60 dB, transition ±0.1, so 0.85 (stopband from 0.95).
    Design { zero_crossings: 16, beta: 5.65, cutoff: 0.85 },
    // Standard (as before): about 80 dB, transition ±0.05.
    Design { zero_crossings: 48, beta: 8.0, cutoff: 0.92 },
    // Best: about 100 dB (the table's linear interpolation is good to about
    // that), transition ±0.025, so 0.95 (stopband from 0.975).
    Design { zero_crossings: 128, beta: 10.0, cutoff: 0.95 },
];

/// Table points per zero crossing (linearly interpolated between).
const TABLE_RES: usize = 512;

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
    loop {
        term *= (x / (2.0 * k)) * (x / (2.0 * k));
        sum += term;
        if term < sum * 1e-12 {
            return sum;
        }
        k += 1.0;
    }
}

/// The kernel for a Resampling quality (0 Fast, 1 Standard, 2 Best).
fn kernel(quality: usize) -> &'static Kernel {
    static K: [OnceLock<Kernel>; 3] = [const { OnceLock::new() }; 3];
    let q = quality.min(DESIGNS.len() - 1);
    K[q].get_or_init(|| {
        let Design { zero_crossings, beta, cutoff } = DESIGNS[q];
        let len = zero_crossings * TABLE_RES;
        let norm = bessel_i0(beta);
        let mut table: Vec<f32> = (0..=len)
            .map(|i| {
                let u = i as f64 / TABLE_RES as f64;
                let sinc = if i == 0 { 1.0 } else { (std::f64::consts::PI * u).sin() / (std::f64::consts::PI * u) };
                let r = u / zero_crossings as f64;
                let w = bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / norm;
                (sinc * w) as f32
            })
            .collect();
        // Padding so interpolation at the last point reads a zero.
        table.push(0.0);
        table.push(0.0);
        Kernel { table, zero_crossings, cutoff }
    })
}

/// `out_len` frames of `x` read every `step` input frames (2 = twice as
/// fast, an octave up), band-limited to the lower of the two Nyquists.
/// Adds the frames made to `progress`, checking it every
/// [`RESAMPLE_BLOCK`] frames.
fn resample(x: &[f32], step: f64, out_len: usize, quality: usize, progress: &Progress) -> Result<Vec<f32>, Cancelled> {
    let k = kernel(quality);
    let table = &k.table;
    let fc = k.cutoff / step.max(1.0);
    let half = k.zero_crossings as f64 / fc;
    let last = x.len() as isize - 1;
    let gain = fc as f32;
    let res = TABLE_RES as f32;
    let end = (k.zero_crossings * TABLE_RES) as f32;
    let fcf = fc as f32;
    let frame = |i: usize| -> f32 {
        let t = i as f64 * step;
        let j0 = ((t - half).ceil() as isize).max(0);
        let j1 = ((t + half).floor() as isize).min(last);
        if j0 > j1 {
            return 0.0;
        }
        // Distance from the centre in zero crossings, rising by fc per tap.
        let mut u = ((j0 as f64 - t) * fc) as f32;
        let mut acc = 0.0f32;
        for &s in &x[j0 as usize..=j1 as usize] {
            let a = (u.abs() * res).min(end);
            let k = a as usize;
            let f = a - k as f32;
            let h = table[k] + (table[k + 1] - table[k]) * f;
            acc += s * h;
            u += fcf;
        }
        acc * gain
    };
    let mut out = Vec::with_capacity(out_len);
    let mut at = 0;
    while at < out_len {
        progress.check()?;
        let to = (at + RESAMPLE_BLOCK).min(out_len);
        out.extend((at..to).map(&frame));
        progress.add_done((to - at) as u64);
        at = to;
    }
    Ok(out)
}

/// Output frames the resampler makes between progress checks.
const RESAMPLE_BLOCK: usize = 1024;

/// Effect > Resample: `audio` converted to `rate` with the Best-quality
/// Kaiser-windowed sinc (pitch and duration unchanged). Progress counts
/// output frames per channel ("Resampling").
pub fn resample_to(audio: &fastedit_core::Audio, rate: u32, progress: &Progress) -> Result<fastedit_core::Audio, Cancelled> {
    if rate == audio.rate() || audio.is_empty() || rate == 0 {
        let mut a = audio.clone();
        a.set_rate_raw(rate.max(1));
        return Ok(a);
    }
    let mut input: Vec<Vec<f32>> = (0..audio.channels()).map(|_| Vec::with_capacity(audio.len())).collect();
    audio.for_each_chunk(0..audio.len(), |_, c| {
        for (d, s) in input.iter_mut().zip(c) {
            d.extend_from_slice(s);
        }
    });
    let step = audio.rate() as f64 / rate as f64;
    let out_len = ((audio.len() as f64 / step).round() as usize).max(1);
    progress.set_stage("Resampling");
    progress.set_done(0);
    progress.set_total((out_len * input.len()) as u64);
    let out = resample_all(&input, step, out_len, 2, progress)?;
    Ok(fastedit_core::Audio::from_planar(rate, out))
}

/// [`resample`] every channel, in parallel.
fn resample_all(
    input: &[Vec<f32>],
    step: f64,
    out_len: usize,
    quality: usize,
    progress: &Progress,
) -> Result<Vec<Vec<f32>>, Cancelled> {
    if input.len() == 1 {
        return Ok(vec![resample(&input[0], step, out_len, quality, progress)?]);
    }
    std::thread::scope(|s| {
        let jobs: Vec<_> =
            input.iter().map(|c| s.spawn(move || resample(c, step, out_len, quality, progress))).collect();
        jobs.into_iter().map(|j| j.join().unwrap_or_else(|_| Ok(vec![0.0; out_len]))).collect()
    })
}

// ===================================================================== Sonic

/// Sonic's speed change (sonic.c `changeSpeed` and its helpers), offline and
/// in `f32`. Differences from the C: no 16-bit conversion; the whole input is
/// available, so it's walked once; and the time error is tracked in frames
/// for every speed (Sonic only does that between 0.5 and 2), so the length
/// comes out exact.
mod sonic {
    use super::{Cancelled, Progress, WinOptions};

    /// Sonic's SONIC_AMDF_FREQ. Its SONIC_MIN_PITCH / SONIC_MAX_PITCH (65
    /// and 400 Hz) are the defaults of the pitch range settings.
    const AMDF_FREQ: f32 = 4000.0;
    /// Least ratio kept between the highest and lowest pitch tracked.
    const MIN_RANGE: f32 = 1.2;

    /// Pitch period finder: AMDF on a down-sampled mix, refined at full rate
    /// (sonic.c `findPitchPeriod`); with `thorough` (Sonic's `quality`
    /// flag), searched at full rate from the start (`computeSkip` gives 1).
    struct Detector {
        channels: usize,
        min_period: usize,
        max_period: usize,
        max_required: usize,
        skip: usize,
        prev_period: usize,
        prev_min_diff: f64,
        down: Vec<f32>,
    }

    impl Detector {
        fn new(rate: f32, channels: usize, opts: WinOptions) -> Self {
            // The range in either order, and never too narrow to search.
            let (lo, hi) = if opts.min_pitch <= opts.max_pitch {
                (opts.min_pitch, opts.max_pitch)
            } else {
                (opts.max_pitch, opts.min_pitch)
            };
            let lo = if lo.is_finite() && lo >= 1.0 { lo } else { 65.0 };
            let hi = if hi.is_finite() { hi.max(lo * MIN_RANGE) } else { lo * MIN_RANGE };
            let min_period = ((rate / hi) as usize).max(2);
            let max_period = ((rate / lo) as usize).max(min_period + 1);
            let max_required = 2 * max_period;
            let skip = if rate > AMDF_FREQ && !opts.thorough { ((rate / AMDF_FREQ) as usize).max(1) } else { 1 };
            Self {
                channels,
                min_period,
                max_period,
                max_required,
                skip,
                prev_period: 0,
                prev_min_diff: 0.0,
                down: vec![0.0; max_required],
            }
        }

        /// Average `skip` frames of every channel per value (`downSampleInput`).
        fn down_sample(&mut self, chans: &[Vec<f32>], pos: usize, skip: usize) -> usize {
            let count = self.max_required / skip;
            let k = 1.0 / (self.channels * skip) as f32;
            for (i, d) in self.down[..count].iter_mut().enumerate() {
                let at = pos + i * skip;
                let sum: f32 = chans.iter().map(|c| c[at..at + skip].iter().sum::<f32>()).sum();
                *d = sum * k;
            }
            count
        }

        /// `findPitchPeriodInRange`: the period with the least average
        /// magnitude difference, and the least and greatest differences (on
        /// Sonic's 16-bit scale, so its thresholds keep their meaning).
        fn amdf(s: &[f32], min_period: usize, max_period: usize) -> (usize, f64, f64) {
            let (mut best, mut worst) = (0usize, 255usize);
            let (mut min_diff, mut max_diff) = (1.0f64, 0.0f64);
            for period in min_period.max(1)..=max_period {
                let d: f32 = s[..period].iter().zip(&s[period..2 * period]).map(|(a, b)| (a - b).abs()).sum();
                let d = d as f64 * 32767.0;
                if best == 0 || d * (best as f64) < min_diff * period as f64 {
                    min_diff = d;
                    best = period;
                }
                if d * (worst as f64) > max_diff * period as f64 {
                    max_diff = d;
                    worst = period;
                }
            }
            if best == 0 {
                return (min_period.max(1), 0.0, 0.0);
            }
            (best, (min_diff / best as f64).floor(), (max_diff / worst as f64).floor())
        }

        /// `prevPeriodBetter` (with preferNewPeriod, as changeSpeed asks).
        fn prev_period_better(&self, min_diff: f64, max_diff: f64) -> bool {
            if min_diff == 0.0 || self.prev_period == 0 {
                return false;
            }
            if max_diff > min_diff * 3.0 {
                return false;
            }
            if min_diff * 2.0 <= self.prev_min_diff * 3.0 {
                return false;
            }
            true
        }

        fn period(&mut self, chans: &[Vec<f32>], pos: usize) -> usize {
            let (min_p, max_p, skip) = (self.min_period, self.max_period, self.skip);
            let full = pos..pos + self.max_required;
            let (mut period, mut min_diff, mut max_diff);
            if self.channels == 1 && skip == 1 {
                (period, min_diff, max_diff) = Self::amdf(&chans[0][full], min_p, max_p);
            } else {
                let count = self.down_sample(chans, pos, skip);
                (period, min_diff, max_diff) = Self::amdf(&self.down[..count], (min_p / skip).max(1), max_p / skip);
                if skip != 1 {
                    period *= skip;
                    let lo = period.saturating_sub(4 * skip).max(min_p);
                    let hi = (period + 4 * skip).min(max_p);
                    if self.channels == 1 {
                        (period, min_diff, max_diff) = Self::amdf(&chans[0][full], lo, hi);
                    } else {
                        let count = self.down_sample(chans, pos, 1);
                        (period, min_diff, max_diff) = Self::amdf(&self.down[..count], lo, hi);
                    }
                }
            }
            let ret = if self.prev_period_better(min_diff, max_diff) { self.prev_period } else { period };
            self.prev_min_diff = min_diff;
            self.prev_period = period;
            ret
        }
    }

    fn copy(chans: &[Vec<f32>], pos: usize, n: usize, out: &mut [Vec<f32>]) {
        for (o, c) in out.iter_mut().zip(chans) {
            o.extend_from_slice(&c[pos..pos + n]);
        }
    }

    /// Linear cross-fade from `down` to `up` (sonic.c `overlapAdd`).
    fn overlap_add(chans: &[Vec<f32>], n: usize, down: usize, up: usize, out: &mut [Vec<f32>]) {
        let k = 1.0 / n as f32;
        for (o, c) in out.iter_mut().zip(chans) {
            let (d, u) = (&c[down..down + n], &c[up..up + n]);
            o.extend(d.iter().zip(u).enumerate().map(|(t, (d, u))| {
                let r = t as f32 * k;
                d * (1.0 - r) + u * r
            }));
        }
    }

    /// Play `chans` at `speed` (2 = twice as fast) keeping the pitch;
    /// exactly `out_len` frames. Pads `chans` with silence while working
    /// (as sonicFlushStream does, to push the end through) and trims it
    /// back, cancelled or not. Adds the output frames made (up to `out_len`)
    /// to `progress`, checking it every pitch period.
    pub fn stretch(
        chans: &mut [Vec<f32>],
        speed: f64,
        rate: f32,
        out_len: usize,
        opts: WinOptions,
        progress: &Progress,
    ) -> Result<Vec<Vec<f32>>, Cancelled> {
        let n = chans[0].len();
        let det = Detector::new(rate, chans.len(), opts);
        let max_required = det.max_required;
        let mut out: Vec<Vec<f32>> = chans.iter().map(|_| Vec::with_capacity(out_len + 2 * max_required)).collect();
        if !(speed.is_finite() && speed > 0.0) || (speed - 1.0).abs() < 1e-9 {
            for (o, c) in out.iter_mut().zip(chans.iter()) {
                o.extend_from_slice(&c[..n.min(out_len)]);
                o.resize(out_len, 0.0);
            }
            progress.add_done(out_len as u64);
            return Ok(out);
        }
        for c in chans.iter_mut() {
            c.resize(n + 2 * max_required, 0.0);
        }
        let result = splice(chans, det, speed, out_len, &mut out, progress);
        for c in chans.iter_mut() {
            c.truncate(n);
        }
        result?;
        for o in out.iter_mut() {
            o.resize(out_len, 0.0);
        }
        Ok(out)
    }

    /// The main loop of [`stretch`], over `chans` already padded.
    fn splice(
        chans: &[Vec<f32>],
        mut det: Detector,
        speed: f64,
        out_len: usize,
        out: &mut [Vec<f32>],
        progress: &Progress,
    ) -> Result<(), Cancelled> {
        let max_required = det.max_required;
        let total = chans[0].len();
        let (mut pos, mut produced) = (0usize, 0usize);
        let mut reported = 0usize;
        // Output frames made minus the frames the input so far should make:
        // Sonic's timeError, in frames.
        let mut err = 0.0f64;
        let keep = 1.0 - 1.0 / speed; // err change per frame copied unmodified
        while pos + max_required <= total && produced < out_len {
            let now = produced.min(out_len);
            progress.advance((now - reported) as u64)?;
            reported = now;
            if (speed > 1.0 && speed < 2.0 && err < 0.0) || (speed < 1.0 && speed > 0.5 && err > 0.0) {
                // PICOLA: play input unmodified until back on time.
                let k = ((-err / keep).ceil() as usize).clamp(1, total - pos);
                copy(chans, pos, k, out);
                pos += k;
                produced += k;
                err += k as f64 * keep;
                continue;
            }
            let period = det.period(chans, pos);
            let p = period as f64;
            if speed > 1.0 {
                // Drop a pitch period (or, at 2× and over, part of one).
                let new = if speed >= 2.0 { ((p - err * speed) / (speed - 1.0)).round().clamp(1.0, p) as usize } else { period };
                overlap_add(chans, new, pos, pos + period, out);
                pos += period + new;
                produced += new;
                err += new as f64 - (period + new) as f64 / speed;
            } else {
                // Repeat a pitch period (or, at half speed and under, part).
                let new = if speed <= 0.5 { ((p + err) * speed / (1.0 - speed)).round().clamp(1.0, p) as usize } else { period };
                copy(chans, pos, period, out);
                overlap_add(chans, new, pos + period, pos, out);
                pos += new;
                produced += period + new;
                err += (period + new) as f64 - new as f64 / speed;
            }
        }
        // The rest (if the input ran out first) is padded with silence.
        progress.add_done((out_len - reported) as u64);
        Ok(())
    }
}

// ======================================================== Signalsmith Stretch

mod signalsmith {
    use std::ffi::{c_int, c_void};

    // cpp/stretch_shim.cpp
    unsafe extern "C" {
        fn fe_ss_create(
            channels: c_int,
            sample_rate: f32,
            quality: c_int,
            block_samples: c_int,
            interval_samples: c_int,
        ) -> *mut c_void;
        fn fe_ss_destroy(s: *mut c_void);
        fn fe_ss_set_transpose(s: *mut c_void, factor: f32, tonality_limit: f32) -> c_int;
        fn fe_ss_set_formants(s: *mut c_void, semitones: f32, compensate: c_int) -> c_int;
        fn fe_ss_output_seek_length(s: *mut c_void, playback_rate: f32) -> c_int;
        fn fe_ss_output_seek(s: *mut c_void, inputs: *const *const f32, length: c_int) -> c_int;
        fn fe_ss_process(
            s: *mut c_void,
            inputs: *const *const f32,
            in_frames: c_int,
            outputs: *const *mut f32,
            out_frames: c_int,
        ) -> c_int;
        fn fe_ss_flush(s: *mut c_void, outputs: *const *mut f32, out_frames: c_int, playback_rate: f32) -> c_int;
    }

    struct Stretcher(*mut c_void);
    impl Drop for Stretcher {
        fn drop(&mut self) {
            // SAFETY: made by fe_ss_create, destroyed once.
            unsafe { fe_ss_destroy(self.0) }
        }
    }

    /// FastPlay's kBlockFrames: input handed over at a time.
    const BLOCK: usize = 1024;

    /// Why [`stretch`] gave up.
    pub enum Fail {
        /// The stretcher couldn't be made or set up (the caller falls back).
        Engine,
        Cancelled,
    }

    impl From<super::Cancelled> for Fail {
        fn from(_: super::Cancelled) -> Self {
            Fail::Cancelled
        }
    }

    fn ok(r: c_int) -> Result<(), Fail> {
        if r != 0 { Ok(()) } else { Err(Fail::Engine) }
    }

    /// Smallest block, and smallest interval, in frames for Custom (only
    /// reached at very low sample rates).
    const MIN_BLOCK: usize = 64;
    const MIN_INTERVAL: usize = 4;

    /// Custom block and interval in frames: the interval at most half the
    /// block, so blocks always overlap (the window's perfect-reconstruction
    /// normalisation needs that).
    pub(super) fn custom_frames(block_ms: f32, interval_ms: f32, rate: f32) -> (usize, usize) {
        let frames = |ms: f32| if ms.is_finite() { (rate as f64 * ms.max(0.0) as f64 / 1000.0).round() as usize } else { 0 };
        let block = frames(block_ms).max(MIN_BLOCK);
        let interval = frames(interval_ms).clamp(MIN_INTERVAL, block / 2);
        (block, interval)
    }

    /// `input` played at `speed` (2 = twice as fast) and transposed by
    /// `transpose` (2 = an octave up): exactly `out_len` frames, the first
    /// lined up with the first input frame. One stretcher for all channels,
    /// so stereo stays coherent. Adds the output frames made to `progress`
    /// and checks it every block. [`Fail::Engine`] if the stretcher
    /// couldn't be made.
    pub fn stretch(
        input: &[Vec<f32>],
        speed: f64,
        transpose: f64,
        rate: f32,
        out_len: usize,
        opts: super::SsOptions,
        progress: &super::Progress,
    ) -> Result<Vec<Vec<f32>>, Fail> {
        let channels = input.len();
        let n = input[0].len();
        let (block, interval) = custom_frames(opts.block_ms, opts.interval_ms, rate);
        // SAFETY: plain values in; null on failure.
        let raw = unsafe {
            fe_ss_create(channels as c_int, rate, opts.quality as c_int, block as c_int, interval as c_int)
        };
        if raw.is_null() {
            return Err(Fail::Engine);
        }
        let s = Stretcher(raw);
        // Tonality limit in Hz (0, FastPlay's default, is none), as the
        // library takes it: a fraction of the sample rate. No higher than
        // Nyquist.
        let tonality = if opts.tonality_hz.is_finite() && opts.tonality_hz > 0.0 {
            (opts.tonality_hz / rate).min(0.5)
        } else {
            0.0
        };
        // SAFETY: valid stretcher.
        ok(unsafe { fe_ss_set_transpose(s.0, transpose as f32, tonality) })?;
        // Formants: shifted by the semitones, and with compensation, kept
        // where they were despite the transposition. Both off is the
        // library's default (no formant processing).
        let shift = if opts.formant_semitones.is_finite() { opts.formant_semitones.clamp(-48.0, 48.0) } else { 0.0 };
        if shift != 0.0 || opts.preserve_formants {
            // SAFETY: valid stretcher.
            ok(unsafe { fe_ss_set_formants(s.0, shift, opts.preserve_formants as c_int) })?;
        }

        // Pre-roll (FastPlay's EngineStart): outputSeekLength frames from the
        // start, padded with silence if the input is shorter, so the next
        // output is aligned with frame 0 instead of the stretcher's latency.
        let speed_f = speed as f32;
        // SAFETY: valid stretcher.
        let seek = unsafe { fe_ss_output_seek_length(s.0, speed_f) }.max(1) as usize;
        let got = seek.min(n);
        let pre: Vec<Vec<f32>> = input
            .iter()
            .map(|c| {
                let mut v = Vec::with_capacity(seek);
                v.extend_from_slice(&c[..got]);
                v.resize(seek, 0.0);
                v
            })
            .collect();
        let pre_ptrs: Vec<*const f32> = pre.iter().map(|v| v.as_ptr()).collect();
        // SAFETY: one pointer per channel, each to `seek` frames.
        ok(unsafe { fe_ss_output_seek(s.0, pre_ptrs.as_ptr(), seek as c_int) })?;
        drop(pre_ptrs);
        drop(pre);

        // The rest in blocks (FastPlay's EngineFeed), carrying the fraction
        // of an output frame from block to block.
        let mut out: Vec<Vec<f32>> = vec![vec![0.0; out_len]; channels];
        let (mut pos, mut produced, mut fraction) = (got, 0usize, 0.0f64);
        while pos < n {
            progress.check()?;
            let k = BLOCK.min(n - pos);
            fraction += k as f64 / speed;
            let whole = fraction.floor();
            fraction -= whole;
            let o = (whole as usize).min(out_len - produced);
            let in_ptrs: Vec<*const f32> = input.iter().map(|c| c[pos..].as_ptr()).collect();
            let out_ptrs: Vec<*mut f32> = out.iter_mut().map(|c| c[produced..].as_mut_ptr()).collect();
            // SAFETY: `k` frames readable from each input pointer and `o`
            // writable at each output pointer.
            ok(unsafe { fe_ss_process(s.0, in_ptrs.as_ptr(), k as c_int, out_ptrs.as_ptr(), o as c_int) })?;
            pos += k;
            produced += o;
            progress.add_done(o as u64);
        }
        progress.check()?;

        // What it still holds (its latency, FastPlay's EngineDrain).
        let rest = out_len - produced;
        if rest > 0 {
            let out_ptrs: Vec<*mut f32> = out.iter_mut().map(|c| c[produced..].as_mut_ptr()).collect();
            // SAFETY: `rest` frames writable at each output pointer.
            ok(unsafe { fe_ss_flush(s.0, out_ptrs.as_ptr(), rest as c_int, speed_f) })?;
            progress.add_done(rest as u64);
        }
        // The library is finite for finite input; make sure.
        for c in out.iter_mut() {
            for x in c.iter_mut() {
                if !x.is_finite() {
                    *x = 0.0;
                }
            }
        }
        Ok(out)
    }

    /// Output frames each input block makes when `speed_at(f)` (f = how far
    /// through the input, 0 to 1) sets the speed block by block. The same
    /// sums [`stretch_sliding`] uses, so lengths agree exactly.
    pub fn sliding_plan(n: usize, start: usize, speed_at: &dyn Fn(f64) -> f64) -> Vec<(usize, usize, f64)> {
        let mut plan = Vec::new();
        let (mut pos, mut fraction) = (start, 0.0f64);
        while pos < n {
            let k = BLOCK.min(n - pos);
            let f = (pos as f64 + k as f64 / 2.0) / n as f64;
            let speed = speed_at(f);
            fraction += k as f64 / speed;
            let whole = fraction.floor();
            fraction -= whole;
            plan.push((k, whole as usize, speed));
            pos += k;
        }
        plan
    }

    /// Like [`stretch`], but speed and transposition glide: `speed_at(f)`
    /// and `transpose_at(f)` give them `f` of the way through the input,
    /// set afresh every block (about 23 ms at 44.1 kHz). Returns the output
    /// (its length follows from the speeds) and checks `progress`.
    pub fn stretch_sliding(
        input: &[Vec<f32>],
        speed_at: &dyn Fn(f64) -> f64,
        transpose_at: &dyn Fn(f64) -> f64,
        rate: f32,
        preserve_formants: bool,
        progress: &super::Progress,
    ) -> Result<Vec<Vec<f32>>, Fail> {
        let channels = input.len();
        let n = input[0].len();
        // SAFETY: plain values in; null on failure.
        let raw = unsafe { fe_ss_create(channels as c_int, rate, 0, 0, 0) };
        if raw.is_null() {
            return Err(Fail::Engine);
        }
        let s = Stretcher(raw);
        if preserve_formants {
            // SAFETY: valid stretcher.
            ok(unsafe { fe_ss_set_formants(s.0, 0.0, 1) })?;
        }
        // SAFETY: valid stretcher.
        ok(unsafe { fe_ss_set_transpose(s.0, transpose_at(0.0) as f32, 0.0) })?;
        let first = speed_at(0.0) as f32;
        // SAFETY: valid stretcher.
        let seek = unsafe { fe_ss_output_seek_length(s.0, first) }.max(1) as usize;
        let got = seek.min(n);
        let pre: Vec<Vec<f32>> = input
            .iter()
            .map(|c| {
                let mut v = Vec::with_capacity(seek);
                v.extend_from_slice(&c[..got]);
                v.resize(seek, 0.0);
                v
            })
            .collect();
        let pre_ptrs: Vec<*const f32> = pre.iter().map(|v| v.as_ptr()).collect();
        // SAFETY: one pointer per channel, each to `seek` frames.
        ok(unsafe { fe_ss_output_seek(s.0, pre_ptrs.as_ptr(), seek as c_int) })?;
        drop(pre_ptrs);
        drop(pre);

        // The pre-roll's input counts as played at the first speed.
        let lead = (got as f64 / speed_at(0.0)).round() as usize;
        let plan = sliding_plan(n, got, speed_at);
        let out_len = (lead + plan.iter().map(|p| p.1).sum::<usize>()).max(1);
        progress.set_total(out_len as u64);
        let mut out: Vec<Vec<f32>> = vec![vec![0.0; out_len]; channels];
        let (mut pos, mut produced) = (got, 0usize);
        for (k, o, _) in plan {
            progress.check()?;
            let f = (pos as f64 + k as f64 / 2.0) / n as f64;
            // SAFETY: valid stretcher.
            ok(unsafe { fe_ss_set_transpose(s.0, transpose_at(f) as f32, 0.0) })?;
            let o = o.min(out_len - produced);
            let in_ptrs: Vec<*const f32> = input.iter().map(|c| c[pos..].as_ptr()).collect();
            let out_ptrs: Vec<*mut f32> = out.iter_mut().map(|c| c[produced..].as_mut_ptr()).collect();
            // SAFETY: `k` frames readable from each input pointer and `o`
            // writable at each output pointer.
            ok(unsafe { fe_ss_process(s.0, in_ptrs.as_ptr(), k as c_int, out_ptrs.as_ptr(), o as c_int) })?;
            pos += k;
            produced += o;
            progress.add_done(o as u64);
        }
        progress.check()?;
        let rest = out_len - produced;
        if rest > 0 {
            let out_ptrs: Vec<*mut f32> = out.iter_mut().map(|c| c[produced..].as_mut_ptr()).collect();
            // SAFETY: `rest` frames writable at each output pointer.
            ok(unsafe { fe_ss_flush(s.0, out_ptrs.as_ptr(), rest as c_int, speed_at(1.0) as f32) })?;
            progress.add_done(rest as u64);
        }
        for c in out.iter_mut() {
            for x in c.iter_mut() {
                if !x.is_finite() {
                    *x = 0.0;
                }
            }
        }
        Ok(out)
    }
}

// ============================================================ Sliding Stretch

/// Audacity's Sliding Stretch: tempo and pitch each glide from an initial
/// to a final change across the selection, independently (Signalsmith
/// Stretch, its speed and transposition set block by block).
pub struct SlidingStretch;

static SLIDE_PARAMS: [ParamSpec; 5] = [
    ParamSpec::number("start_tempo", "Initial tempo change", "%", -50.0, 100.0, 0.0, 5.0, 1).limits(-90.0, 400.0),
    ParamSpec::number("end_tempo", "Final tempo change", "%", -50.0, 100.0, 0.0, 5.0, 1).limits(-90.0, 400.0),
    ParamSpec::number("start_pitch", "Initial pitch shift", "semitones", -12.0, 12.0, 0.0, 1.0, 2).limits(-48.0, 48.0),
    ParamSpec::number("end_pitch", "Final pitch shift", "semitones", -12.0, 12.0, 0.0, 1.0, 2).limits(-48.0, 48.0),
    ParamSpec::toggle("formants", "Preserve formants (voices keep their character)", false),
];

//                 start tempo, end tempo, start pitch, end pitch, formants
static SLIDE_PRESETS: [Preset; 6] = [
    Preset { name: "Slow down, same pitch", values: &[0.0, -50.0, 0.0, 0.0, 0.0] },
    Preset { name: "Speed up, same pitch", values: &[0.0, 100.0, 0.0, 0.0, 0.0] },
    Preset { name: "Pitch rises an octave, same tempo", values: &[0.0, 0.0, 0.0, 12.0, 0.0] },
    Preset { name: "Pitch falls an octave, same tempo", values: &[0.0, 0.0, 0.0, -12.0, 0.0] },
    Preset { name: "Winding down", values: &[0.0, -60.0, 0.0, -12.0, 0.0] },
    Preset { name: "Winding up", values: &[-60.0, 0.0, -12.0, 0.0, 0.0] },
];

impl Effect for SlidingStretch {
    fn id(&self) -> &'static str {
        "sliding_stretch"
    }
    fn name(&self) -> &'static str {
        "&Sliding Stretch..."
    }
    fn category(&self) -> Category {
        Category::Special
    }
    fn params(&self) -> &'static [ParamSpec] {
        &SLIDE_PARAMS
    }
    fn presets(&self) -> &'static [Preset] {
        &SLIDE_PRESETS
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
    /// Progress counts output frames ("Stretching"). `input` is untouched if
    /// cancelled or if the stretcher can't be made.
    fn offline_progress(
        &self,
        input: &mut [Vec<f32>],
        params: &[f32],
        rate: f32,
        progress: &Progress,
    ) -> Result<(), Cancelled> {
        progress.check()?;
        let n = input.first().map_or(0, Vec::len);
        let p = clamped(&SLIDE_PARAMS, params);
        if n == 0 || p[..4].iter().all(|v| *v == 0.0) {
            return Ok(());
        }
        let (t0, t1) = (1.0 + p[0] as f64 / 100.0, 1.0 + p[1] as f64 / 100.0);
        let (s0, s1) = (p[2] as f64, p[3] as f64);
        // Keep the result under the output cap: speed everything up a
        // little if the slowest settings would run past it.
        let mean_slowness = (1.0 / t0 + 1.0 / t1) / 2.0;
        let max_frames = (MAX_OUT_SAMPLES / input.len().max(1)).max(n) as f64;
        let boost = (n as f64 * mean_slowness * 1.05 / max_frames).max(1.0);
        let speed_at = move |f: f64| (t0 + (t1 - t0) * f.clamp(0.0, 1.0)) * boost;
        let transpose_at = move |f: f64| semitones_to_factor((s0 + (s1 - s0) * f.clamp(0.0, 1.0)) as f32);
        progress.set_stage("Stretching");
        progress.set_done(0);
        let rate = sane_rate(rate);
        match signalsmith::stretch_sliding(input, &speed_at, &transpose_at, rate, p[4] >= 0.5, progress) {
            Ok(out) => replace(input, out),
            Err(signalsmith::Fail::Cancelled) => return Err(Cancelled),
            Err(signalsmith::Fail::Engine) => {}
        }
        Ok(())
    }
}

// ===================================================================== Tests

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::ParamKind;
    use crate::test_util::{assert_complete, cancel_when, wait_for, watched};

    const RATE: f32 = 44100.0;
    const N: usize = 88200;
    /// −6 dB.
    const AMP: f32 = 0.501;

    fn sine(freq: f32, n: usize) -> Vec<f32> {
        (0..n).map(|i| (std::f32::consts::TAU * freq * i as f32 / RATE).sin() * AMP).collect()
    }

    /// 2 s of 440 Hz left, 660 Hz right.
    fn stereo() -> Vec<Vec<f32>> {
        vec![sine(440.0, N), sine(660.0, N)]
    }

    #[test]
    fn resample_keeps_pitch_and_duration() {
        let a = fastedit_core::Audio::from_planar(44100, stereo());
        let b = resample_to(&a, 48000, &Progress::none()).unwrap();
        assert_eq!(b.rate(), 48000);
        assert_eq!(b.len(), (N as f64 * 48000.0 / 44100.0).round() as usize);
        let left: Vec<f32> = (0..b.len()).map(|i| b.sample(0, i)).collect();
        // freq() assumes 44.1 kHz: scale for 48 kHz.
        let f = freq(&left, 0.2, 0.8) * 48000.0 / RATE;
        assert!((f - 440.0).abs() < 1.0, "{f}");
        // Down to 8 kHz: the 660 Hz right channel survives, nothing aliases.
        let c = resample_to(&a, 8000, &Progress::none()).unwrap();
        assert!((0..c.len()).all(|i| c.sample(1, i).is_finite() && c.sample(1, i).abs() < 1.0));
    }

    #[test]
    fn sliding_pitch_glides_and_keeps_the_length() {
        // 0 → +12 semitones, tempo unchanged: same length, 440 Hz rising
        // towards 880 Hz.
        let out = run(&SlidingStretch, &[0.0, 0.0, 0.0, 12.0, 0.0], &stereo());
        let len = out[0].len() as f32;
        assert!((len / N as f32 - 1.0).abs() < 0.01, "{len}");
        let start = freq(&out[0], 0.05, 0.15);
        let end = freq(&out[0], 0.88, 0.97);
        assert!((start - 440.0 * 2f32.powf(0.1 / 12.0 * 12.0)).abs() < 25.0, "start {start}");
        assert!(end > 800.0 && end < 890.0, "end {end}");
        // Stereo stays itself: the right channel is a fifth above.
        let r = freq(&out[1], 0.88, 0.97);
        assert!((r / end - 1.5).abs() < 0.03, "{r} / {end}");
    }

    #[test]
    fn sliding_tempo_changes_the_length_but_not_the_pitch() {
        // 0% → −50% (full speed slowing to half): length n · 2 ln 2 ≈ 1.39 n.
        let out = run(&SlidingStretch, &[0.0, -50.0, 0.0, 0.0, 0.0], &stereo());
        let ratio = out[0].len() as f64 / N as f64;
        assert!((ratio - 2.0 * 2f64.ln()).abs() < 0.03, "{ratio}");
        for (from, to) in [(0.05, 0.15), (0.85, 0.95)] {
            let f = freq(&out[0], from, to);
            assert!((f - 440.0).abs() < 8.0, "{f} at {from}");
        }
        assert!(out.iter().flatten().all(|x| x.is_finite()));
    }

    #[test]
    fn sliding_stretch_leaves_unchanged_settings_alone_and_mono_works() {
        let input = stereo();
        assert_eq!(run(&SlidingStretch, &[0.0; 5], &input), input);
        let mono = vec![sine(300.0, N)];
        let out = run(&SlidingStretch, &[50.0, 50.0, -5.0, 5.0, 1.0], &mono);
        assert!(out[0].len() < N && out[0].iter().all(|x| x.is_finite()));
    }

    fn run(e: &dyn Effect, params: &[f32], input: &[Vec<f32>]) -> Vec<Vec<f32>> {
        let mut v = input.to_vec();
        e.offline(&mut v, params, RATE);
        assert!(v.iter().all(|c| c.len() == v[0].len()), "{}: channels differ in length", e.id());
        v
    }

    /// Frequency from upward zero crossings between fractions of the length.
    fn freq(x: &[f32], from: f32, to: f32) -> f32 {
        let (a, b) = ((x.len() as f32 * from) as usize, (x.len() as f32 * to) as usize);
        let (mut first, mut last, mut count) = (None, 0.0f64, 0usize);
        for i in a.max(1)..b {
            if x[i - 1] < 0.0 && x[i] >= 0.0 {
                let t = (i - 1) as f64 + (-x[i - 1] / (x[i] - x[i - 1])) as f64;
                first.get_or_insert(t);
                last = t;
                count += 1;
            }
        }
        let first = first.expect("no zero crossings");
        ((count - 1) as f64 / (last - first) * RATE as f64) as f32
    }

    fn rms(x: &[f32]) -> f32 {
        let (a, b) = (x.len() / 5, x.len() * 4 / 5);
        (x[a..b].iter().map(|s| s * s).sum::<f32>() / (b - a) as f32).sqrt()
    }

    fn near(got: f32, want: f32, tol: f32, what: &str) {
        assert!((got / want - 1.0).abs() <= tol, "{what}: got {got}, want {want}");
    }

    /// Lengths, pitches, level and channel order of a stereo result.
    fn check(out: &[Vec<f32>], len: usize, pitch: f32, tol: f32, what: &str) {
        assert_eq!(out.len(), 2, "{what}");
        assert!(out[0].len().abs_diff(len) <= 1, "{what}: length {} want {len}", out[0].len());
        assert!(out.iter().flatten().all(|s| s.is_finite()), "{what}: not finite");
        near(freq(&out[0], 0.25, 0.75), 440.0 * pitch, tol, &format!("{what} left"));
        near(freq(&out[1], 0.25, 0.75), 660.0 * pitch, tol, &format!("{what} right"));
        let want = AMP / 2f32.sqrt();
        for (ch, c) in out.iter().enumerate() {
            let r = rms(c);
            assert!(r > want * 0.7 && r < want * 1.3, "{what}: channel {ch} level {r}, want about {want}");
        }
    }

    fn time(mode: f32, unit: f32, speed: f32, semis: f32) -> Vec<f32> {
        vec![mode, unit, speed, semis]
    }
    fn pitch(mode: f32, unit: f32, semis: f32, percent: f32) -> Vec<f32> {
        vec![mode, unit, semis, percent]
    }

    #[test]
    fn time_rate_200_halves_length_and_doubles_pitch() {
        let out = run(&Time, &time(0.0, 0.0, 200.0, 0.0), &stereo());
        check(&out, N / 2, 2.0, 0.005, "time rate 200%");
    }

    #[test]
    fn time_rate_semitones_12_equals_200_percent() {
        let a = run(&Time, &time(0.0, 1.0, 200.0, 12.0), &stereo());
        let b = run(&Time, &time(0.0, 0.0, 200.0, 0.0), &stereo());
        assert_eq!(a[0].len(), b[0].len());
        let diff = a.iter().flatten().zip(b.iter().flatten()).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max);
        assert!(diff < 1e-5, "differs by {diff}");
        // And semitones are ignored outside Rate mode / Percent.
        let c = run(&Time, &time(0.0, 0.0, 200.0, -24.0), &stereo());
        assert_eq!(c[0].len(), b[0].len());
    }

    #[test]
    fn time_stretch_keeps_pitch() {
        for mode in [1.0, 2.0] {
            for speed in [200.0, 50.0] {
                let out = run(&Time, &time(mode, 0.0, speed, 0.0), &stereo());
                let len = (N as f32 * 100.0 / speed).round() as usize;
                check(&out, len, 1.0, 0.02, &format!("time mode {mode} at {speed}%"));
            }
        }
    }

    #[test]
    fn pitch_octaves_keep_length() {
        for mode in [1.0, 2.0] {
            for (semis, k) in [(12.0, 2.0), (-12.0, 0.5)] {
                let out = run(&Pitch, &pitch(mode, 0.0, semis, 100.0), &stereo());
                check(&out, N, k, 0.02, &format!("pitch mode {mode} {semis} semitones"));
            }
        }
    }

    #[test]
    fn pitch_rate_octave_up_halves_length() {
        let out = run(&Pitch, &pitch(0.0, 0.0, 12.0, 100.0), &stereo());
        check(&out, N / 2, 2.0, 0.005, "pitch rate +12");
    }

    #[test]
    fn pitch_percent_150_matches_7_02_semitones() {
        let f = pitch_factor(&pitch(2.0, 1.0, 0.0, 150.0));
        assert!((f - 1.5).abs() < 1e-9);
        assert!((semitones_to_factor(7.02) / f - 1.0).abs() < 0.001);
        for mode in [0.0, 1.0, 2.0] {
            let a = run(&Pitch, &pitch(mode, 1.0, 0.0, 150.0), &stereo());
            let b = run(&Pitch, &pitch(mode, 0.0, 7.02, 100.0), &stereo());
            // 7.02 semitones is a factor of 1.50052: in Rate mode, 21 frames shorter.
            assert!(a[0].len().abs_diff(b[0].len()) <= N / 1000, "{} vs {}", a[0].len(), b[0].len());
            let len = if mode == 0.0 { (N as f32 / 1.5).round() as usize } else { N };
            check(&a, len, 1.5, 0.02, &format!("pitch mode {mode} 150%"));
            for ch in 0..2 {
                near(freq(&a[ch], 0.25, 0.75), freq(&b[ch], 0.25, 0.75), 0.005, "150% vs 7.02 semitones");
            }
        }
    }

    #[test]
    fn mono_works_in_every_mode() {
        let input = vec![sine(440.0, N)];
        for mode in [0.0, 1.0, 2.0] {
            let t = run(&Time, &time(mode, 0.0, 150.0, 0.0), &input);
            assert_eq!(t.len(), 1);
            assert!(t[0].len().abs_diff(N * 2 / 3) <= 1, "time mode {mode}: {}", t[0].len());
            let k = if mode == 0.0 { 1.5 } else { 1.0 };
            near(freq(&t[0], 0.25, 0.75), 440.0 * k, 0.02, &format!("mono time mode {mode}"));

            let p = run(&Pitch, &pitch(mode, 0.0, 7.0, 100.0), &input);
            let len = if mode == 0.0 { (N as f64 / semitones_to_factor(7.0)).round() as usize } else { N };
            assert!(p[0].len().abs_diff(len) <= 1, "pitch mode {mode}: {}", p[0].len());
            near(freq(&p[0], 0.25, 0.75), 440.0 * semitones_to_factor(7.0) as f32, 0.02, &format!("mono pitch mode {mode}"));
            assert!(p[0].iter().all(|s| s.is_finite()));
        }
    }

    /// Centred stereo stays centred: every channel is spliced (Windowed) or
    /// stretched (Signalsmith) the same way, so nothing phases.
    #[test]
    fn centred_stereo_stays_centred() {
        // A chord with some noise, the same in both channels.
        let mut s = 0x9E37_79B9u32;
        let x: Vec<f32> = (0..N)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                let t = i as f32 / RATE;
                ((std::f32::consts::TAU * 220.0 * t).sin() + (std::f32::consts::TAU * 277.0 * t).sin()) * 0.3
                    + ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.1
            })
            .collect();
        let input = vec![x.clone(), x];
        for mode in [0.0, 1.0, 2.0] {
            for (e, params) in
                [(&Time as &dyn Effect, time(mode, 0.0, 150.0, 0.0)), (&Pitch, pitch(mode, 0.0, -5.0, 100.0))]
            {
                let out = run(e, &params, &input);
                let diff = out[0].iter().zip(&out[1]).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
                assert!(diff < 1e-4, "{} mode {mode}: channels differ by {diff}", e.id());
                assert!(rms(&out[0]) > 0.1, "{} mode {mode}: level {}", e.id(), rms(&out[0]));
            }
        }
    }

    /// Defaults (and any factor of exactly 1) leave the audio untouched.
    #[test]
    fn unity_is_untouched() {
        let input = stereo();
        for e in [&Time as &dyn Effect, &Pitch] {
            assert_eq!(run(e, &e.defaults(), &input), input, "{}", e.id());
        }
    }

    /// A tone starting after 1 s of silence starts where it should: no
    /// leading delay from the stretcher, nothing lost from the start.
    #[test]
    fn output_is_aligned() {
        let mut x = vec![0.0f32; N / 2];
        x.extend(sine(440.0, N / 2));
        let input = vec![x.clone(), x];
        let onset = |c: &[f32]| c.iter().position(|s| s.abs() > AMP * 0.5).unwrap();
        let tol = (RATE * 0.015) as usize;
        for mode in [0.0, 1.0, 2.0] {
            for (speed, at) in [(200.0, N / 4), (50.0, N)] {
                let out = run(&Time, &time(mode, 0.0, speed, 0.0), &input);
                for c in &out {
                    let o = onset(c);
                    assert!(o.abs_diff(at) <= tol, "time mode {mode} {speed}%: onset {o}, want {at}");
                }
            }
            if mode != 0.0 {
                for semis in [12.0, -12.0] {
                    let out = run(&Pitch, &pitch(mode, 0.0, semis, 100.0), &input);
                    for c in &out {
                        let o = onset(c);
                        assert!(o.abs_diff(N / 2) <= tol, "pitch mode {mode} {semis}: onset {o}, want {}", N / 2);
                    }
                }
            }
        }
    }

    /// Every mode and unit, each number at both hard limits, stereo and mono,
    /// on a short input: finite, sane, the right length.
    #[test]
    fn hard_limits_stay_finite() {
        let n = 4410;
        let noise = |seed: u32| {
            let mut s = seed;
            (0..n)
                .map(move |i| {
                    s ^= s << 13;
                    s ^= s >> 17;
                    s ^= s << 5;
                    (i as f32 * 0.0627).sin() * 0.5 + ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.2
                })
                .collect::<Vec<f32>>()
        };
        for channels in [2usize, 1] {
            let input: Vec<Vec<f32>> = (0..channels).map(|c| noise(0x2545_F491 + c as u32)).collect();
            for e in [&Time as &dyn Effect, &Pitch] {
                for mode in 0..3 {
                    for unit in 0..2 {
                        for (i, p) in e.params().iter().enumerate() {
                            if !matches!(p.kind, ParamKind::Number { .. }) {
                                continue;
                            }
                            for v in [p.limit_min, p.limit_max] {
                                let mut params = e.defaults();
                                params[0] = mode as f32;
                                params[1] = unit as f32;
                                params[i] = v;
                                let what = format!("{} mode {mode} unit {unit} {} = {v}, {channels} ch", e.id(), p.id);
                                let out = run(e, &params, &input);
                                assert_eq!(out.len(), channels, "{what}");
                                let len = if e.id() == "time" {
                                    stretched_len(n, time_factor(&params))
                                } else if mode == 0 {
                                    stretched_len(n, pitch_factor(&params))
                                } else {
                                    n
                                };
                                assert!(out[0].len().abs_diff(len) <= 1, "{what}: length {} want {len}", out[0].len());
                                if let Some(s) = out.iter().flatten().find(|s| !(s.is_finite() && s.abs() < 100.0)) {
                                    panic!("{what}: sample {s}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn output_length_is_capped() {
        // 1000 frames at 1% would be 100 000; a cap of 20 000 samples in
        // stereo allows 10 000 frames.
        let s = limit_speed(1000, 2, 0.01, 20_000);
        assert_eq!(stretched_len(1000, s), 10_000);
        // Speeding up, or inputs already past the cap, are left alone.
        assert_eq!(limit_speed(1000, 2, 4.0, 20_000), 4.0);
        assert_eq!(limit_speed(50_000, 2, 1.0, 20_000), 1.0);
        let s = limit_speed(50_000, 2, 0.5, 20_000);
        assert_eq!(stretched_len(50_000, s), 50_000);
    }

    #[test]
    fn controls_shown_only_where_they_apply() {
        let shown = |e: &dyn Effect, v: &[f32]| -> Vec<&str> {
            e.params().iter().filter(|p| p.visible.is_none_or(|f| f(v))).map(|p| p.id).collect()
        };
        // Full value lists: the defaults with these changes.
        let tv = |changes: &[(usize, f32)]| {
            let mut v = Time.defaults();
            for &(i, x) in changes {
                v[i] = x;
            }
            v
        };
        let pv = |changes: &[(usize, f32)]| {
            let mut v = Pitch.defaults();
            for &(i, x) in changes {
                v[i] = x;
            }
            v
        };
        const WIN: [&str; 3] = ["win_min_pitch", "win_max_pitch", "win_thorough"];
        let cat = |a: &[&'static str], b: &[&'static str]| -> Vec<&'static str> { a.iter().chain(b).copied().collect() };

        // Time.
        assert_eq!(shown(&Time, &tv(&[(0, 0.0), (1, 0.0)])), ["mode", "unit", "speed", "rate_quality"]);
        assert_eq!(shown(&Time, &tv(&[(0, 0.0), (1, 1.0)])), ["mode", "unit", "semitones", "rate_quality"]);
        for unit in [0.0, 1.0] {
            assert_eq!(shown(&Time, &tv(&[(0, 1.0), (1, unit)])), cat(&["mode", "speed"], &WIN));
            for (q, extra) in [(0.0, &[][..]), (1.0, &[][..]), (2.0, &["ss_block", "ss_interval"][..])] {
                assert_eq!(
                    shown(&Time, &tv(&[(0, 2.0), (1, unit), (P_SS_QUALITY, q)])),
                    cat(&["mode", "speed", "ss_quality"], extra)
                );
            }
        }
        // The custom block and interval need both Signalsmith and Custom.
        for mode in [0.0, 1.0] {
            let v = tv(&[(0, mode), (P_SS_QUALITY, 2.0)]);
            assert!(!shown(&Time, &v).contains(&"ss_block"));
            assert!(!shown(&Time, &v).contains(&"ss_quality"));
        }

        // Pitch.
        const SS_PITCH: [&str; 3] = ["ss_formants", "ss_formant_shift", "ss_tonality"];
        for (unit, amount) in [(0.0, "semitones"), (1.0, "percent")] {
            assert_eq!(shown(&Pitch, &pv(&[(0, 0.0), (1, unit)])), ["mode", "unit", amount, "rate_quality"]);
            assert_eq!(shown(&Pitch, &pv(&[(0, 1.0), (1, unit)])), cat(&["mode", "unit", amount, "rate_quality"], &WIN));
            for (q, extra) in [(0.0, &[][..]), (1.0, &[][..]), (2.0, &["ss_block", "ss_interval"][..])] {
                let want = cat(&cat(&["mode", "unit", amount, "ss_quality"], extra), &SS_PITCH);
                assert_eq!(shown(&Pitch, &pv(&[(0, 2.0), (1, unit), (P_SS_QUALITY, q)])), want);
            }
        }

        // Defaults: Signalsmith Stretch, speed in percent / pitch in
        // semitones, and every engine setting as the engines were set up
        // before they had settings.
        assert_eq!(Time.defaults(), [2.0, 0.0, 100.0, 0.0, 1.0, 65.0, 400.0, 0.0, 0.0, 120.0, 30.0]);
        assert_eq!(
            Pitch.defaults(),
            [2.0, 0.0, 0.0, 100.0, 1.0, 65.0, 400.0, 0.0, 0.0, 120.0, 30.0, 0.0, 0.0, 0.0]
        );
        // Ids and their order (they key remembered values).
        let ids = |e: &dyn Effect| e.params().iter().map(|p| p.id).collect::<Vec<_>>();
        let engine = [
            "rate_quality",
            "win_min_pitch",
            "win_max_pitch",
            "win_thorough",
            "ss_quality",
            "ss_block",
            "ss_interval",
        ];
        assert_eq!(ids(&Time), cat(&["mode", "unit", "speed", "semitones"], &engine));
        assert_eq!(ids(&Pitch), cat(&cat(&["mode", "unit", "semitones", "percent"], &engine), &SS_PITCH));
        // The rate quality's Standard is the old kernel.
        assert_eq!((DESIGNS[1].zero_crossings, DESIGNS[1].beta, DESIGNS[1].cutoff), (48, 8.0, 0.92));
    }

    /// Input made without libm, so it's the same on every platform: two
    /// rotating oscillators plus xorshift noise, 0.5 s of stereo.
    fn ref_input() -> Vec<Vec<f32>> {
        let n = 22050;
        let mut s = 0x2545_F491u32;
        let mut out = vec![Vec::with_capacity(n), Vec::with_capacity(n)];
        let (cw0, cw1) = (0.998f32, 0.9955f32);
        let (sw0, sw1) = ((1.0 - cw0 * cw0).sqrt(), (1.0 - cw1 * cw1).sqrt());
        let (mut c0, mut s0, mut c1, mut s1) = (1.0f32, 0.0f32, 1.0f32, 0.0f32);
        for _ in 0..n {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            let noise = ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.1;
            out[0].push(s0 * 0.4 + noise);
            out[1].push(s1 * 0.4 - noise);
            (c0, s0) = (c0 * cw0 - s0 * sw0, c0 * sw0 + s0 * cw0);
            (c1, s1) = (c1 * cw1 - s1 * sw1, c1 * sw1 + s1 * cw1);
        }
        out
    }

    /// The reference cases: (effect, mode, value), percent units only (no
    /// libm `powf`).
    fn ref_cases() -> Vec<(&'static str, usize, f32)> {
        vec![
            ("time", 0, 150.0),
            ("time", 0, 70.0),
            ("time", 1, 150.0),
            ("time", 1, 70.0),
            ("time", 1, 300.0),
            ("time", 1, 40.0),
            ("time", 2, 150.0),
            ("time", 2, 70.0),
            ("pitch", 0, 130.0),
            ("pitch", 1, 130.0),
            ("pitch", 1, 80.0),
            ("pitch", 2, 130.0),
            ("pitch", 2, 80.0),
        ]
    }

    fn ref_run(id: &str, mode: usize, v: f32, extra: &[(usize, f32)]) -> Vec<Vec<f32>> {
        let (e, mut params): (&dyn Effect, Vec<f32>) =
            if id == "time" { (&Time, Time.defaults()) } else { (&Pitch, Pitch.defaults()) };
        params[0] = mode as f32;
        if id == "time" {
            params[1] = 0.0;
            params[2] = v;
        } else {
            params[1] = 1.0;
            params[3] = v;
        }
        for &(i, x) in extra {
            params[i] = x;
        }
        run(e, &params, &ref_input())
    }

    fn bits_hash(out: &[Vec<f32>]) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for x in out.iter().flatten() {
            h ^= x.to_bits() as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        h
    }

    /// Output of [`ref_cases`] before the engine settings existed (captured
    /// with the old code): length, sum of |x| over both channels, and six
    /// samples from each channel at sevenths of the length.
    type Ref = (&'static str, usize, f32, usize, f64, [f32; 12]);
    #[rustfmt::skip]
    const REFERENCE: [Ref; 13] = [
        ("time", 0, 150.0, 14700, 7.5007427760214305e3, [-4.0729156e-1, 1.9848818e-1, 3.4398967e-1, -2.9296765e-1, -1.6731717e-1, 3.9187905e-1, -1.7163938e-1, 3.1741807e-1, -4.382569e-1, 3.3640504e-1, -2.3331559e-1, 7.168884e-2]),
        ("time", 0, 70.0, 31500, 1.6085448244337855e4, [-4.2290723e-1, 2.0261459e-1, 3.4742147e-1, -3.0370182e-1, -1.7703524e-1, 3.57048e-1, -1.560304e-1, 3.132937e-1, -4.4168556e-1, 3.4713694e-1, -2.2359893e-1, 1.06520884e-1]),
        ("time", 1, 150.0, 14700, 7.497278376233677e3, [3.3957446e-1, 3.5679415e-1, 1.755904e-2, -3.038941e-1, -3.5477102e-1, -1.2186654e-1, -4.0084186e-1, -5.477844e-4, 4.3298036e-1, -5.532495e-3, -4.2552286e-1, 2.2277152e-2]),
        ("time", 1, 70.0, 31500, 1.605768002170627e4, [3.6183318e-1, -1.3794634e-1, -3.8263592e-1, 2.746474e-1, 2.5084987e-1, -3.724527e-1, -1.4067568e-1, -3.1781417e-1, -3.3850312e-1, -3.9159393e-1, -3.4547257e-1, -1.8650702e-1]),
        ("time", 1, 300.0, 7350, 3.7460953117996105e3, [-2.2323158e-1, 4.110408e-1, -3.5810387e-1, 1.6680282e-1, 7.89953e-2, -3.1106368e-1, -2.174695e-1, -3.5770032e-1, -4.0168458e-1, -3.556565e-1, -2.3180725e-1, -5.733052e-2]),
        ("time", 1, 40.0, 55125, 2.8021093421862082e4, [3.6520115e-1, 2.5552803e-1, -2.8630298e-1, -4.1291234e-1, -2.3378236e-2, 4.285779e-1, -3.536682e-1, -3.02243e-1, 2.1767549e-1, 4.3155324e-1, 1.5485187e-1, -3.5174876e-1]),
        ("time", 2, 150.0, 14700, 7.448032475008934e3, [3.8480607e-1, 2.3617323e-1, -3.138983e-2, -3.321177e-1, -3.5145333e-1, -1.068995e-1, 8.066086e-2, -3.4811413e-1, 8.710379e-2, 3.6429605e-1, -2.6122823e-1, -3.126138e-1]),
        ("time", 2, 70.0, 31500, 1.5949228774393465e4, [4.2402613e-1, -1.7255978e-1, -2.8201085e-1, 3.830046e-1, 3.720239e-3, -3.920667e-1, -3.5825443e-1, -2.9344898e-1, -2.2017765e-1, -1.7658275e-1, -5.4073524e-2, -6.3036494e-3]),
        ("pitch", 0, 130.0, 16962, 8.656789095429434e3, [-4.1529298e-1, 2.094543e-1, 3.5988656e-1, -3.0838358e-1, -1.2442301e-1, 4.040965e-1, -1.5969408e-1, 3.0671766e-1, -4.5799118e-1, 3.5173997e-1, -2.7907375e-1, 8.3881155e-2]),
        ("pitch", 1, 130.0, 22050, 1.123296671611486e4, [3.816497e-1, 1.7196356e-1, -2.8398845e-1, -2.697135e-1, 2.0277119e-1, 3.8832355e-1, -3.4090546e-1, -3.3853453e-1, -2.4534572e-2, 3.121525e-1, 3.1233197e-1, -2.2252662e-2]),
        ("pitch", 1, 80.0, 22050, 1.1234080086085414e4, [2.9768753e-1, -4.0140876e-1, 3.0466747e-1, -9.588933e-2, -2.646655e-1, 4.072128e-1, 1.7314465e-1, 3.4902284e-1, 4.1017622e-1, 3.883788e-1, 2.5931764e-1, 1.3951473e-2]),
        ("pitch", 2, 130.0, 22050, 1.103335521786385e4, [3.8754866e-1, -1.7960735e-1, -3.198325e-1, 3.7731954e-1, 8.6579975e-3, -3.2679543e-1, -3.488785e-1, -3.8682964e-1, -2.2935188e-1, -9.403792e-2, 1.4040443e-1, 3.0212995e-1]),
        ("pitch", 2, 80.0, 22050, 1.1062477202547248e4, [2.025466e-1, -3.1720945e-1, 4.043308e-1, -3.6302054e-1, 3.144054e-1, -1.9176811e-1, 3.4343266e-1, 3.849807e-1, 2.624723e-1, 3.481787e-2, -2.1387383e-1, -3.4765708e-1]),
    ];

    /// The defaults reproduce the output from before the engine settings.
    /// Rate and Windowed are plain Rust on libm-free input, so they match
    /// on every platform (to rounding in the kernel table's `sin`).
    /// Signalsmith's phase randomisation uses `std::default_random_engine`,
    /// which differs between C++ libraries, so it's checked against the
    /// MSVC capture only.
    #[test]
    fn defaults_reproduce_the_old_output() {
        assert_eq!(REFERENCE.len(), ref_cases().len());
        for &(id, mode, v, len, sum, picks) in &REFERENCE {
            if mode == MODE_SIGNALSMITH && !cfg!(target_env = "msvc") {
                continue;
            }
            let what = format!("{id} mode {mode} at {v}%");
            let out = ref_run(id, mode, v, &[]);
            assert_eq!(out[0].len(), len, "{what}: length");
            let got: f64 = out.iter().flatten().map(|x| x.abs() as f64).sum();
            assert!((got / sum - 1.0).abs() < 1e-6, "{what}: sum {got} want {sum}");
            for (j, &want) in picks.iter().enumerate() {
                let (c, k) = (j / 6, j % 6 + 1);
                let x = out[c][len * k / 7];
                assert!((x - want).abs() <= 1e-6, "{what}: channel {c} sample {} is {x}, want {want}", len * k / 7);
            }
        }
    }

    /// Prints [`REFERENCE`] (and a hash of every bit) for the current code.
    #[test]
    #[ignore]
    fn print_reference() {
        for (id, mode, v) in ref_cases() {
            let out = ref_run(id, mode, v, &[]);
            let sum: f64 = out.iter().flatten().map(|x| x.abs() as f64).sum();
            let n = out[0].len();
            let picks: Vec<String> =
                (0..2).flat_map(|c| (1..=6).map(move |k| (c, k))).map(|(c, k)| format!("{:e}", out[c][n * k / 7])).collect();
            println!("REF ({id:?}, {mode}, {v:?}, {n}, {sum:e}, [{}]), hash {:016x}", picks.join(", "), bits_hash(&out));
        }
    }

    /// Full value lists: an effect's defaults with these changes.
    fn with(e: &dyn Effect, changes: &[(usize, f32)]) -> Vec<f32> {
        let mut v = e.defaults();
        for &(i, x) in changes {
            v[i] = x;
        }
        v
    }

    fn max_diff(a: &[Vec<f32>], b: &[Vec<f32>]) -> f32 {
        assert_eq!(a[0].len(), b[0].len());
        a.iter().flatten().zip(b.iter().flatten()).map(|(x, y)| (x - y).abs()).fold(0.0, f32::max)
    }

    /// A chord with some noise, different in each channel.
    fn chord() -> Vec<Vec<f32>> {
        let mut s = 0x9E37_79B9u32;
        (0..2)
            .map(|c| {
                (0..N)
                    .map(|i| {
                        s ^= s << 13;
                        s ^= s >> 17;
                        s ^= s << 5;
                        let t = i as f32 / RATE;
                        let f = 180.0 + 40.0 * c as f32;
                        ((std::f32::consts::TAU * f * t).sin() + (std::f32::consts::TAU * f * 1.26 * t).sin()) * 0.3
                            + ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.1
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn rate_quality_changes_the_kernel_not_the_pitch() {
        let input = stereo();
        // Time, Rate mode.
        let outs: Vec<_> =
            (0..3).map(|q| run(&Time, &with(&Time, &[(0, 0.0), (2, 150.0), (P_RATE_QUALITY, q as f32)]), &input)).collect();
        for (q, out) in outs.iter().enumerate() {
            check(out, stretched_len(N, 1.5), 1.5, 0.005, &format!("time rate quality {q}"));
        }
        assert!(max_diff(&outs[0], &outs[2]) > 1e-4, "Fast and Best are the same");
        assert!(max_diff(&outs[0], &outs[1]) > 1e-5 && max_diff(&outs[1], &outs[2]) > 1e-5);
        // Pitch, Rate and Windowed (which resamples too).
        for mode in [0.0, 1.0] {
            let outs: Vec<_> = [0.0, 2.0]
                .iter()
                .map(|&q| run(&Pitch, &with(&Pitch, &[(0, mode), (2, -5.0), (P_RATE_QUALITY, q)]), &input))
                .collect();
            let k = semitones_to_factor(-5.0) as f32;
            let len = if mode == 0.0 { stretched_len(N, k as f64) } else { N };
            for (out, q) in outs.iter().zip(["Fast", "Best"]) {
                check(out, len, k, 0.005, &format!("pitch mode {mode} rate quality {q}"));
            }
            assert!(max_diff(&outs[0], &outs[1]) > 1e-5, "pitch mode {mode}: Fast and Best are the same");
        }
        // Time's Windowed and Signalsmith modes don't resample: no effect.
        for mode in [1.0, 2.0] {
            let a = run(&Time, &with(&Time, &[(0, mode), (2, 150.0), (P_RATE_QUALITY, 0.0)]), &input);
            let b = run(&Time, &with(&Time, &[(0, mode), (2, 150.0)]), &input);
            assert_eq!(a, b, "time mode {mode}");
        }
    }

    /// Every quality keeps aliasing down: a 15 kHz tone sped up 2× folds
    /// to 14.1 kHz if not filtered. Measured (deep in the stopband): Fast
    /// −88 dB, Standard −109, Best −131.
    #[test]
    fn rate_quality_filters_aliasing() {
        // In f64: `sine`'s f32 phase is too coarse at 15 kHz for this.
        let input =
            vec![(0..N).map(|i| ((std::f64::consts::TAU * 15000.0 * i as f64 / RATE as f64).sin() * AMP as f64) as f32).collect()];
        for (q, db) in [(0.0, 80.0), (1.0, 100.0), (2.0, 120.0)] {
            let out = run(&Time, &with(&Time, &[(0, 0.0), (2, 200.0), (P_RATE_QUALITY, q)]), &input);
            let r = rms(&out[0]);
            let limit = AMP * 10f32.powf(-db / 20.0);
            println!("rate quality {q}: alias at {:.1} dB", 20.0 * (r / AMP).log10());
            assert!(r < limit, "quality {q}: {} dB", 20.0 * (r / AMP).log10());
        }
    }

    #[test]
    fn windowed_settings_keep_the_pitch() {
        let input = stereo();
        let settings: [&[(usize, f32)]; 5] = [
            &[(P_WIN_THOROUGH, 1.0)],
            &[(P_WIN_MIN_PITCH, 40.0), (P_WIN_MAX_PITCH, 1000.0)],
            &[(P_WIN_MIN_PITCH, 100.0), (P_WIN_MAX_PITCH, 300.0), (P_WIN_THOROUGH, 1.0)],
            // Backwards: swapped.
            &[(P_WIN_MIN_PITCH, 300.0), (P_WIN_MAX_PITCH, 100.0)],
            // The same: widened.
            &[(P_WIN_MIN_PITCH, 200.0), (P_WIN_MAX_PITCH, 200.0)],
        ];
        for s in settings {
            for speed in [150.0, 50.0] {
                let mut c = vec![(0, 1.0), (2, speed)];
                c.extend_from_slice(s);
                let out = run(&Time, &with(&Time, &c), &input);
                check(&out, stretched_len(N, speed as f64 / 100.0), 1.0, 0.02, &format!("time windowed {s:?} {speed}%"));
            }
            for semis in [7.0, -7.0] {
                let mut c = vec![(0, 1.0), (2, semis)];
                c.extend_from_slice(s);
                let out = run(&Pitch, &with(&Pitch, &c), &input);
                check(&out, N, semitones_to_factor(semis) as f32, 0.02, &format!("pitch windowed {s:?} {semis}"));
            }
        }
        // The settings change where it splices.
        let input = chord();
        let base = run(&Time, &with(&Time, &[(0, 1.0), (2, 130.0)]), &input);
        for s in &settings[..3] {
            let mut c = vec![(0, 1.0), (2, 130.0)];
            c.extend_from_slice(s);
            let out = run(&Time, &with(&Time, &c), &input);
            assert!(max_diff(&base, &out) > 1e-3, "{s:?} made no difference");
        }
        // Thorough is Sonic's full-rate search: at 4 kHz and under, Sonic
        // never down-samples, so it changes nothing there.
        let low = |thorough: f32| {
            let mut v = vec![sine(300.0, 8000)];
            Time.offline(&mut v, &with(&Time, &[(0, 1.0), (2, 130.0), (P_WIN_THOROUGH, thorough)]), 4000.0);
            v
        };
        assert_eq!(low(0.0), low(1.0));
    }

    /// Cheaper and Custom keep pitch, length and alignment.
    #[test]
    fn signalsmith_quality_keeps_pitch_length_and_alignment() {
        let input = stereo();
        let mut silent = vec![0.0f32; N / 2];
        silent.extend(sine(440.0, N / 2));
        let late = vec![silent.clone(), silent];
        let onset = |c: &[f32]| c.iter().position(|s| s.abs() > AMP * 0.5).unwrap();
        let tol = (RATE * 0.01) as usize;
        let qualities: [&[(usize, f32)]; 3] = [
            &[(P_SS_QUALITY, 1.0)],
            &[(P_SS_QUALITY, 2.0), (P_SS_BLOCK, 60.0), (P_SS_INTERVAL, 15.0)],
            &[(P_SS_QUALITY, 2.0), (P_SS_BLOCK, 250.0), (P_SS_INTERVAL, 100.0)],
        ];
        let default_time = run(&Time, &with(&Time, &[(2, 150.0)]), &input);
        for q in qualities {
            for speed in [150.0, 50.0] {
                let mut c = vec![(2, speed)];
                c.extend_from_slice(q);
                let params = with(&Time, &c);
                let len = stretched_len(N, speed as f64 / 100.0);
                let out = run(&Time, &params, &input);
                assert_eq!(out[0].len(), len, "time {q:?} {speed}%");
                check(&out, len, 1.0, 0.02, &format!("time signalsmith {q:?} {speed}%"));
                if speed == 150.0 {
                    assert!(max_diff(&out, &default_time) > 1e-3, "{q:?} same as Default");
                }
                let at = (N as f64 / 2.0 * 100.0 / speed as f64) as usize;
                for ch in run(&Time, &params, &late) {
                    let o = onset(&ch);
                    assert!(o.abs_diff(at) <= tol, "time {q:?} {speed}%: onset {o}, want {at}");
                }
            }
            for semis in [12.0, -12.0] {
                let mut c = vec![(2, semis)];
                c.extend_from_slice(q);
                let params = with(&Pitch, &c);
                let out = run(&Pitch, &params, &input);
                assert_eq!(out[0].len(), N);
                check(&out, N, semitones_to_factor(semis) as f32, 0.02, &format!("pitch signalsmith {q:?} {semis}"));
                for ch in run(&Pitch, &params, &late) {
                    let o = onset(&ch);
                    assert!(o.abs_diff(N / 2) <= tol, "pitch {q:?} {semis}: onset {o}, want {}", N / 2);
                }
            }
        }
        // Custom at presetDefault's own sizes is presetDefault.
        let custom = run(&Time, &with(&Time, &[(2, 150.0), (P_SS_QUALITY, 2.0)]), &input);
        assert_eq!(custom, default_time);
    }

    #[test]
    fn custom_block_and_interval_frames() {
        use signalsmith::custom_frames;
        assert_eq!(custom_frames(120.0, 30.0, 44100.0), (5292, 1323));
        // The interval stays at most half the block.
        assert_eq!(custom_frames(20.0, 100.0, 44100.0), (882, 441));
        // Tiny sizes at a tiny rate are raised to something workable.
        assert_eq!(custom_frames(10.0, 2.0, 1000.0), (64, 4));
        assert_eq!(custom_frames(f32::NAN, f32::INFINITY, 44100.0), (64, 4));
    }

    /// Harmonics of 150 Hz up to 6 kHz shaped by a resonance at 800 Hz,
    /// 2 s of centred stereo.
    fn vowel() -> Vec<Vec<f32>> {
        let x: Vec<f32> = (0..N)
            .map(|i| {
                let t = i as f32 / RATE;
                (1..=40)
                    .map(|k| {
                        let f = 150.0 * k as f32;
                        let a = 1.0 / (1.0 + ((f - 800.0) / 250.0).powi(2));
                        (std::f32::consts::TAU * f * t + k as f32).sin() * a
                    })
                    .sum::<f32>()
                    * 0.2
            })
            .collect();
        vec![x.clone(), x]
    }

    /// The spectrum's centre (RMS frequency, Hz) over the middle of `x`,
    /// from the energy of its slope.
    fn centroid(x: &[f32]) -> f32 {
        let (a, b) = (x.len() / 5, x.len() * 4 / 5);
        let e: f64 = x[a..b].iter().map(|s| (*s as f64).powi(2)).sum();
        let d: f64 = x[a..b].windows(2).map(|w| ((w[1] - w[0]) as f64).powi(2)).sum();
        ((d / e).sqrt() * RATE as f64 / std::f64::consts::TAU) as f32
    }

    #[test]
    fn formants_and_tonality() {
        let input = chord();
        let semis = 7.0;
        let base = run(&Pitch, &with(&Pitch, &[(2, semis)]), &input);
        let settings: [&[(usize, f32)]; 5] = [
            &[(P_SS_FORMANTS, 1.0)],
            &[(P_SS_FORMANT_SHIFT, 5.0)],
            &[(P_SS_FORMANT_SHIFT, -12.0), (P_SS_FORMANTS, 1.0)],
            &[(P_SS_TONALITY, 4000.0)],
            &[(P_SS_TONALITY, 20000.0), (P_SS_FORMANTS, 1.0)],
        ];
        for s in settings {
            let mut c = vec![(2, semis)];
            c.extend_from_slice(s);
            let out = run(&Pitch, &with(&Pitch, &c), &input);
            assert_eq!(out[0].len(), N, "{s:?}");
            assert!(out.iter().flatten().all(|x| x.is_finite() && x.abs() < 10.0), "{s:?}: not finite");
            assert!(max_diff(&out, &base) > 1e-3, "{s:?} made no difference");
            assert!(rms(&out[0]) > 0.05, "{s:?}: level {}", rms(&out[0]));
        }
        // On a voice-like tone (harmonics of 150 Hz under a resonance at
        // 800 Hz), an octave up moves the spectrum's centre up an octave;
        // preserving formants keeps it near where it was, and a formant
        // shift alone moves it without transposing.
        let voice = vowel();
        let centre_in = centroid(&voice[0]);
        let up = |c: &[(usize, f32)]| centroid(&run(&Pitch, &with(&Pitch, c), &voice)[0]);
        let plain = up(&[(2, 12.0)]);
        let kept = up(&[(2, 12.0), (P_SS_FORMANTS, 1.0)]);
        let shifted = up(&[(P_SS_FORMANT_SHIFT, 12.0)]);
        println!("centre: input {centre_in}, octave up {plain}, preserved {kept}, formants +12 {shifted}");
        assert!(plain > centre_in * 1.6, "octave up: {plain} from {centre_in}");
        assert!(kept < plain * 0.8 && (kept / centre_in - 1.0).abs() < 0.35, "preserved: {kept} from {centre_in}");
        assert!(shifted > centre_in * 1.3, "formants +12: {shifted} from {centre_in}");
        // A formant shift alone (no transposition) still does something,
        // but only in Signalsmith mode.
        let shift = with(&Pitch, &[(P_SS_FORMANT_SHIFT, 5.0)]);
        assert_eq!(pitch_factor(&shift), 1.0);
        let out = run(&Pitch, &shift, &input);
        assert_eq!(out[0].len(), N);
        assert!(max_diff(&out, &input) > 1e-3, "formant shift alone did nothing");
        for mode in [0.0, 1.0] {
            let mut p = shift.clone();
            p[0] = mode;
            assert_eq!(run(&Pitch, &p, &input), input, "mode {mode}");
        }
    }

    /// The engine settings at their hard limits (and every choice), with
    /// each engine's other options switched on, in stereo and mono: finite
    /// and the right length.
    #[test]
    fn engine_settings_at_hard_limits_stay_finite() {
        let n = 4410;
        let mut s = 0x2545_F491u32;
        let mut noise = || -> Vec<f32> {
            (0..n)
                .map(|i| {
                    s ^= s << 13;
                    s ^= s >> 17;
                    s ^= s << 5;
                    (i as f32 * 0.0627).sin() * 0.5 + ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.2
                })
                .collect()
        };
        let stereo_in = vec![noise(), noise()];
        let mono_in = vec![stereo_in[0].clone()];
        for input in [&stereo_in, &mono_in] {
            let channels = input.len();
            for e in [&Time as &dyn Effect, &Pitch] {
                // Time's speed (%) and Pitch's semitones are both index 2.
                let amounts = if e.id() == "time" { [37.0, 410.0] } else { [-19.0, 23.0] };
                for mode in 0..3 {
                    // Each engine setting at each end / option, the rest of
                    // that engine's settings on.
                    let mut cases: Vec<Vec<(usize, f32)>> = Vec::new();
                    for (i, p) in e.params().iter().enumerate().skip(P_RATE_QUALITY) {
                        let values: Vec<f32> = match p.kind {
                            ParamKind::Number { .. } => vec![p.limit_min, p.limit_max],
                            ParamKind::Choice(o) => (0..o.len()).map(|k| k as f32).collect(),
                            ParamKind::Toggle => vec![0.0, 1.0],
                        };
                        for v in values {
                            cases.push(vec![(i, v)]);
                        }
                    }
                    for case in cases {
                        for speed in amounts {
                            let mut c = vec![(0, mode as f32), (2, speed), (P_WIN_THOROUGH, 1.0), (P_SS_QUALITY, 2.0)];
                            if e.id() == "pitch" {
                                c.extend([(P_SS_FORMANTS, 1.0), (P_SS_FORMANT_SHIFT, 3.0), (P_SS_TONALITY, 6000.0)]);
                            }
                            c.extend(case.iter().copied());
                            let params = with(e, &c);
                            let what = format!("{} mode {mode} {case:?} at {speed}, {channels} ch", e.id());
                            let out = run(e, &params, input);
                            assert_eq!(out.len(), channels, "{what}");
                            let len = if e.id() == "time" {
                                stretched_len(n, time_factor(&params))
                            } else if mode == 0 {
                                stretched_len(n, pitch_factor(&params))
                            } else {
                                n
                            };
                            assert!(out[0].len().abs_diff(len) <= 1, "{what}: length {} want {len}", out[0].len());
                            if let Some(s) = out.iter().flatten().find(|s| !(s.is_finite() && s.abs() < 100.0)) {
                                panic!("{what}: sample {s}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// Every engine in both effects (Windowed Pitch both ways, as its two
    /// phases come in either order), with settings that change something.
    fn mode_cases() -> Vec<(&'static dyn Effect, Vec<f32>, &'static str)> {
        vec![
            (&Time, time(0.0, 0.0, 150.0, 0.0), "time rate"),
            (&Time, time(1.0, 0.0, 150.0, 0.0), "time windowed faster"),
            (&Time, time(1.0, 0.0, 60.0, 0.0), "time windowed slower"),
            (&Time, time(2.0, 0.0, 150.0, 0.0), "time signalsmith"),
            (&Pitch, pitch(0.0, 0.0, 7.0, 100.0), "pitch rate"),
            (&Pitch, pitch(1.0, 0.0, 7.0, 100.0), "pitch windowed up"),
            (&Pitch, pitch(1.0, 0.0, -7.0, 100.0), "pitch windowed down"),
            (&Pitch, pitch(2.0, 0.0, 7.0, 100.0), "pitch signalsmith"),
        ]
    }

    /// The engines count their output frames exactly (no rounding up at the
    /// end), never past the total, and give the same result as `offline`.
    #[test]
    fn progress_counts_every_output_frame() {
        for input in [stereo(), vec![sine(440.0, N)]] {
            for (e, params, what) in mode_cases() {
                let mut v = input.clone();
                let p = Progress::new();
                let (r, _) = watched(&p, || e.offline_progress(&mut v, &params, RATE, &p));
                r.unwrap();
                let what = format!("{what}, {} ch", input.len());
                assert_complete(&p, &what);
                assert!(matches!(p.stage().as_str(), "Resampling" | "Stretching"), "{what}: {}", p.stage());
                assert!(v == run(e, &params, &input), "{what}: differs from offline()");
            }
        }
    }

    /// 30 s of stereo, cancelled from another thread early on and past half
    /// way: every engine stops within a fraction of a second and leaves the
    /// input as it was.
    #[test]
    fn cancel_is_prompt_in_every_mode() {
        if crate::test_util::on_ci() {
            return;
        }
        let n = RATE as usize * 30;
        let long = std::sync::Arc::new(vec![sine(440.0, n), sine(660.0, n)]);
        for (e, params, what) in mode_cases() {
            for at in [0.1, 0.6] {
                let (src, params) = (long.clone(), params.clone());
                let (r, took) = cancel_when(
                    move |p| p.fraction().is_some_and(|f| f > at),
                    move |p| {
                        let mut v = (*src).clone();
                        let r = e.offline_progress(&mut v, &params, RATE, p);
                        (r, v)
                    },
                );
                let (r, v) = r;
                assert_eq!(r, Err(Cancelled), "{what} at {at}");
                // Generous for slow shared CI machines; locally it's tens of ms.
                assert!(took < Duration::from_millis(1000), "{what} at {at}: took {took:?} to stop");
                assert!(v == *long, "{what} at {at}: input changed");
            }
        }
    }

    #[test]
    fn cancelled_before_starting_does_nothing() {
        for (e, params, what) in mode_cases() {
            let mut v = stereo();
            let p = Progress::new();
            p.cancel();
            assert_eq!(e.offline_progress(&mut v, &params, RATE, &p), Err(Cancelled), "{what}");
            assert_eq!(v, stereo(), "{what}");
        }
    }

    /// Paused part way (both resampler threads, Sonic's loop, the stretcher's
    /// blocks), nothing advances; resumed, the result is as if never paused.
    #[test]
    fn pause_holds_and_resume_finishes() {
        for (e, params, what) in mode_cases() {
            // A fast mode can finish in the moment before the pause lands;
            // then try again with a longer input.
            let mut secs = 10;
            let (p, worker, input) = loop {
                let n = RATE as usize * secs;
                let input = vec![sine(440.0, n), sine(660.0, n)];
                let p = Progress::new();
                let (q, mut v, params2) = (p.clone(), input.clone(), params.clone());
                let worker = std::thread::spawn(move || e.offline_progress(&mut v, &params2, RATE, &q).map(|()| v));
                wait_for("some progress", || p.fraction().is_some_and(|f| f > 0.2) || worker.is_finished());
                p.set_paused(true);
                if !worker.is_finished() {
                    break (p, worker, input);
                }
                let _ = worker.join();
                assert!(secs < 160, "{what}: always finished before the pause");
                secs *= 2;
            };
            std::thread::sleep(Duration::from_millis(100));
            let held = p.done();
            std::thread::sleep(Duration::from_millis(150));
            assert_eq!(p.done(), held, "{what}: advanced while paused");
            assert!(!worker.is_finished(), "{what}: finished while paused");
            p.set_paused(false);
            let out = worker.join().unwrap().unwrap();
            assert_complete(&p, what);
            assert!(out == run(e, &params, &input), "{what}: pausing changed the result");
        }
    }

    /// `build.cmd test --release -p fastedit-dsp -- --ignored --nocapture timing`
    #[test]
    #[ignore]
    fn timing_60s_stereo_at_150() {
        let n = RATE as usize * 60;
        let mut s = 0x1234_5678u32;
        let mut make = |f: f32| -> Vec<f32> {
            (0..n)
                .map(|i| {
                    s ^= s << 13;
                    s ^= s >> 17;
                    s ^= s << 5;
                    let t = i as f32 / RATE;
                    ((std::f32::consts::TAU * f * t).sin() + (std::f32::consts::TAU * f * 1.5 * t).sin()) * 0.3
                        + ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.1
                })
                .collect()
        };
        let input = vec![make(220.0), make(330.0)];
        for (e, params) in [
            (&Time as &dyn Effect, time(0.0, 0.0, 150.0, 0.0)),
            (&Time, time(1.0, 0.0, 150.0, 0.0)),
            (&Time, time(2.0, 0.0, 150.0, 0.0)),
            (&Pitch, pitch(0.0, 1.0, 0.0, 150.0)),
            (&Pitch, pitch(1.0, 1.0, 0.0, 150.0)),
            (&Pitch, pitch(2.0, 1.0, 0.0, 150.0)),
        ] {
            let mut v = input.clone();
            let t = std::time::Instant::now();
            e.offline(&mut v, &params, RATE);
            println!("{} mode {}: {:.3} s ({} frames out)", e.id(), params[0], t.elapsed().as_secs_f64(), v[0].len());
        }
    }
}
