//! Doppler: an accessible take on GoldWave's effect, which bends pitch and
//! speed along a curve you draw. Here the motion is described in words and
//! numbers instead:
//!
//! - **Passing by** models a sound source moving in a straight line past the
//!   listener (speed, closest distance, when it's closest, which way it
//!   goes). Pitch follows the real Doppler shift from the geometry and the
//!   speed of sound; loudness and stereo position can follow the distance
//!   and direction too. The selection keeps its length.
//! - **Speed change** is GoldWave's version: the playback speed (pitch and
//!   tempo together) glides from a starting to an ending speed, evenly,
//!   smoothly or exponentially. The selection gets longer or shorter.
//!
//! Both read the input at a moving fractional position through a
//! windowed-sinc interpolator whose cutoff follows the speed, so raised
//! pitches don't alias.

use std::f64::consts::PI;

use crate::effects::NoOp;
use crate::{Cancelled, Category, Ctx, Effect, ParamSpec, Preset, Processor, Progress, Render};

pub struct Doppler;

const MODES: &[&str] = &["Passing by", "Speed change"];
const DIRECTIONS: &[&str] = &["Left to right", "Right to left"];
const CURVES: &[&str] = &["Even", "Smooth (eases in and out)", "Exponential"];

const MODE_PASS: usize = 0;

const P_MODE: usize = 0;
const P_SPEED: usize = 1;
const P_DISTANCE: usize = 2;
const P_CLOSEST: usize = 3;
const P_DIRECTION: usize = 4;
const P_STEREO: usize = 5;
const P_LOUDNESS: usize = 6;
const P_START: usize = 7;
const P_END: usize = 8;
const P_CURVE: usize = 9;

fn passing(p: &[f32]) -> bool {
    p[P_MODE].round() as usize == MODE_PASS
}
fn speed_change(p: &[f32]) -> bool {
    !passing(p)
}

/// Speed of sound in air at about 20 °C, metres per second.
const SOUND: f64 = 343.0;
/// The source must stay slower than sound (at the speed of sound the
/// wavefronts pile up and there's no well-defined signal): 1200 km/h.
const MAX_KMH: f32 = 1200.0;

static PARAMS: [ParamSpec; 10] = [
    ParamSpec::choice("mode", "Motion", MODES, 0),
    // Passing by
    ParamSpec::number("speed", "Speed", "km/h", 5.0, 300.0, 60.0, 5.0, 0).limits(0.1, MAX_KMH).shown_when(passing),
    ParamSpec::number("distance", "Closest distance", "m", 1.0, 100.0, 10.0, 1.0, 1).limits(0.1, 1000.0).shown_when(passing),
    ParamSpec::number("closest", "Closest point, through the selection", "%", 0.0, 100.0, 50.0, 5.0, 0)
        .limits(-200.0, 300.0)
        .shown_when(passing),
    ParamSpec::choice("direction", "Direction", DIRECTIONS, 0).shown_when(passing),
    ParamSpec::number("stereo", "Stereo movement", "%", 0.0, 100.0, 100.0, 10.0, 0).shown_when(passing),
    ParamSpec::number("loudness", "Louder when closer", "%", 0.0, 100.0, 100.0, 10.0, 0).shown_when(passing),
    // Speed change
    ParamSpec::number("start", "Starting speed", "%", 25.0, 200.0, 100.0, 5.0, 0).limits(5.0, 400.0).shown_when(speed_change),
    ParamSpec::number("end", "Ending speed", "%", 25.0, 200.0, 50.0, 5.0, 0).limits(5.0, 400.0).shown_when(speed_change),
    ParamSpec::choice("curve", "Change", CURVES, 0).shown_when(speed_change),
];

//                         mode  km/h   m     %    dir stereo loud  start end curve
static PRESETS: [Preset; 8] = [
    Preset { name: "Car passing", values: &[0.0, 60.0, 10.0, 50.0, 0.0, 100.0, 100.0, 100.0, 50.0, 0.0] },
    Preset { name: "Train passing", values: &[0.0, 120.0, 25.0, 50.0, 0.0, 100.0, 100.0, 100.0, 50.0, 0.0] },
    Preset { name: "Race car", values: &[0.0, 280.0, 5.0, 50.0, 0.0, 100.0, 100.0, 100.0, 50.0, 0.0] },
    Preset { name: "Siren driving away", values: &[0.0, 80.0, 15.0, 0.0, 0.0, 60.0, 100.0, 100.0, 50.0, 0.0] },
    Preset { name: "Batteries dying", values: &[1.0, 60.0, 10.0, 50.0, 0.0, 100.0, 100.0, 100.0, 40.0, 2.0] },
    Preset { name: "Slowing down", values: &[1.0, 60.0, 10.0, 50.0, 0.0, 100.0, 100.0, 100.0, 50.0, 0.0] },
    Preset { name: "Speeding up", values: &[1.0, 60.0, 10.0, 50.0, 0.0, 100.0, 100.0, 100.0, 200.0, 0.0] },
    Preset { name: "Record starting", values: &[1.0, 60.0, 10.0, 50.0, 0.0, 100.0, 100.0, 10.0, 100.0, 1.0] },
];

/// Values clamped to their hard limits (choices rounded).
fn clamped(params: &[f32]) -> Vec<f32> {
    PARAMS.iter().enumerate().map(|(i, s)| s.clamp(params.get(i).copied().unwrap_or(s.default))).collect()
}

impl Effect for Doppler {
    fn id(&self) -> &'static str {
        "doppler"
    }
    fn name(&self) -> &'static str {
        "&Doppler..."
    }
    fn category(&self) -> Category {
        Category::Special
    }
    fn params(&self) -> &'static [ParamSpec] {
        &PARAMS
    }
    fn presets(&self) -> &'static [Preset] {
        &PRESETS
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
    /// Progress counts output frames. `input` is untouched if cancelled.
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
        let p = clamped(params);
        let rate = if rate.is_finite() && rate > 0.0 { rate as f64 } else { 44100.0 };
        progress.set_done(0);
        let out = if passing(&p) {
            progress.set_stage("Passing by");
            progress.set_total(n as u64);
            pass_by(input, &PassBy::from(&p), rate, progress)?
        } else {
            let (a, b) = (p[P_START] as f64 / 100.0, p[P_END] as f64 / 100.0);
            let curve = p[P_CURVE].round() as usize;
            progress.set_stage("Changing speed");
            progress.set_total(n as u64);
            speed_ramp(input, a, b, curve, progress)?
        };
        for (c, o) in input.iter_mut().zip(out) {
            *c = o;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- reading

/// Kernel half-width in zero crossings at normal speed.
const HALF_TAPS: f64 = 12.0;

/// `ch` at fractional frame `pos` (silence outside it), band-limited for
/// reading at `ratio` input frames per output frame: above 1 the cutoff
/// drops to 1/ratio so raised pitches don't alias.
fn read(ch: &[f32], pos: f64, ratio: f64) -> f32 {
    let scale = ratio.clamp(1.0, 64.0);
    let fc = 1.0 / scale;
    let half = HALF_TAPS * scale;
    let lo = (pos - half).ceil() as isize;
    let hi = (pos + half).floor() as isize;
    if hi < 0 || lo >= ch.len() as isize {
        return 0.0;
    }
    let (mut acc, mut wsum) = (0.0f64, 0.0f64);
    for i in lo..=hi {
        let x = i as f64 - pos;
        // Blackman window over [-half, half].
        let u = x / half;
        let win = 0.42 + 0.5 * (PI * u).cos() + 0.08 * (2.0 * PI * u).cos();
        let arg = PI * fc * x;
        let sinc = if arg.abs() < 1e-9 { 1.0 } else { arg.sin() / arg };
        let w = win * sinc;
        wsum += w;
        if i >= 0 && (i as usize) < ch.len() {
            acc += w * ch[i as usize] as f64;
        }
    }
    // Normalised, so a constant reads back as itself (unity at DC).
    if wsum.abs() > 1e-12 { (acc / wsum) as f32 } else { 0.0 }
}

// -------------------------------------------------------------- passing by

struct PassBy {
    /// Metres per second.
    speed: f64,
    /// Closest distance, metres.
    dist: f64,
    /// Fraction of the selection where it's closest.
    closest: f64,
    /// +1 left to right, -1 right to left.
    dir: f64,
    stereo: f32,
    loudness: f64,
}

impl From<&Vec<f32>> for PassBy {
    fn from(p: &Vec<f32>) -> Self {
        PassBy {
            speed: (p[P_SPEED] as f64 / 3.6).min(SOUND * 0.97),
            dist: p[P_DISTANCE].max(0.1) as f64,
            closest: p[P_CLOSEST] as f64 / 100.0,
            dir: if p[P_DIRECTION].round() as usize == 0 { 1.0 } else { -1.0 },
            stereo: p[P_STEREO] / 100.0,
            loudness: p[P_LOUDNESS] as f64 / 100.0,
        }
    }
}

/// The source's position along its path (metres, negative before the
/// closest point) and distance from the listener at source time `tau`.
fn geometry(pb: &PassBy, tc: f64, tau: f64) -> (f64, f64) {
    let x = pb.speed * (tau - tc);
    (x, (x * x + pb.dist * pb.dist).sqrt())
}

/// Sound arriving at time t left the source at time τ, where
/// t = τ + (d(τ) − d(0)) / c (delays counted from the selection's start,
/// so its first frame stays in place). Each output frame solves for τ by
/// Newton's method from the previous one, reads the input there, and sets
/// loudness and stereo position from where the source was.
fn pass_by(input: &[Vec<f32>], pb: &PassBy, rate: f64, progress: &Progress) -> Result<Vec<Vec<f32>>, Cancelled> {
    let n = input[0].len();
    let tc = pb.closest * n as f64 / rate;
    let d0 = geometry(pb, tc, 0.0).1;
    let mut out: Vec<Vec<f32>> = (0..input.len()).map(|_| Vec::with_capacity(n)).collect();
    let mut tau = 0.0f64;
    let stereo = input.len() >= 2 && pb.stereo > 0.0;
    for i in 0..n {
        if i % 4096 == 0 {
            progress.check()?;
            progress.set_done(i as u64);
        }
        let t = i as f64 / rate;
        for _ in 0..4 {
            let (x, d) = geometry(pb, tc, tau);
            let f = tau + (d - d0) / SOUND - t;
            let df = 1.0 + pb.speed * x / (d * SOUND);
            tau -= f / df;
        }
        let (x, d) = geometry(pb, tc, tau);
        // Input frames per output frame here: the pitch ratio's inverse.
        let ratio = 1.0 / (1.0 + pb.speed * x / (d * SOUND));
        let pos = tau * rate;
        let gain = (pb.dist / d).powf(pb.loudness) as f32;
        for (o, ch) in out.iter_mut().zip(input) {
            o.push(read(ch, pos, ratio) * gain);
        }
        if stereo {
            // Equal-power pan of the mid signal, scaled so the centre keeps
            // its level, blended with the original channels.
            let side = (pb.dir * x / d) as f32; // -1 far left .. 1 far right
            let theta = (side + 1.0) * std::f32::consts::FRAC_PI_4;
            let (l, r) = (out[0][i], out[1][i]);
            let mid = (l + r) * 0.5 * std::f32::consts::SQRT_2;
            let s = pb.stereo;
            out[0][i] = l * (1.0 - s) + mid * theta.cos() * s;
            out[1][i] = r * (1.0 - s) + mid * theta.sin() * s;
        }
    }
    progress.set_done(n as u64);
    Ok(out)
}

// ------------------------------------------------------------ speed change

/// Speed (1 = normal) at fraction `f` of the way through the input.
fn speed_at(a: f64, b: f64, curve: usize, f: f64) -> f64 {
    let f = f.clamp(0.0, 1.0);
    match curve {
        1 => a + (b - a) * f * f * (3.0 - 2.0 * f),
        2 => a * (b / a).powf(f),
        _ => a + (b - a) * f,
    }
}

/// Play the input back at a speed gliding from `a` to `b` (pitch and tempo
/// together, like a tape slowing down). The output is as long as that takes.
fn speed_ramp(input: &[Vec<f32>], a: f64, b: f64, curve: usize, progress: &Progress) -> Result<Vec<Vec<f32>>, Cancelled> {
    let n = input[0].len();
    let (a, b) = (a.max(0.05), b.max(0.05));
    // At most 20 times longer (5% speed throughout).
    let cap = n.saturating_mul(20).max(1);
    let mut out: Vec<Vec<f32>> = (0..input.len()).map(|_| Vec::with_capacity(n)).collect();
    let mut pos = 0.0f64;
    let mut k = 0usize;
    while pos < n as f64 && k < cap {
        if k % 4096 == 0 {
            progress.check()?;
            progress.set_done((pos as u64).min(n as u64));
        }
        let r = speed_at(a, b, curve, pos / n as f64);
        for (o, ch) in out.iter_mut().zip(input) {
            o.push(read(ch, pos, r));
        }
        pos += r;
        k += 1;
    }
    progress.set_done(n as u64);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 44100.0;

    /// Centred stereo sine (both channels the same).
    fn tone(freq: f64, secs: f64) -> Vec<Vec<f32>> {
        let n = (secs * RATE) as usize;
        let c: Vec<f32> = (0..n).map(|i| (0.5 * (2.0 * PI * freq * i as f64 / RATE).sin()) as f32).collect();
        vec![c.clone(), c]
    }

    /// Frequency of `ch` over `range`, from upward zero crossings.
    fn freq(ch: &[f32], range: std::ops::Range<usize>) -> f64 {
        let s = &ch[range];
        let ups: Vec<usize> = (1..s.len()).filter(|&i| s[i - 1] < 0.0 && s[i] >= 0.0).collect();
        let (first, last) = (ups[0], *ups.last().unwrap());
        (ups.len() - 1) as f64 * RATE / (last - first) as f64
    }

    fn rms(ch: &[f32]) -> f64 {
        (ch.iter().map(|x| (*x as f64).powi(2)).sum::<f64>() / ch.len() as f64).sqrt()
    }

    fn run(input: &mut [Vec<f32>], params: &[f32]) {
        Doppler.offline(input, params, RATE as f32);
    }

    #[test]
    fn passing_car_drops_in_pitch_moves_across_and_keeps_length() {
        let mut a = tone(1000.0, 4.0);
        let n = a[0].len();
        // 100 km/h, 10 m away, closest halfway, left to right.
        run(&mut a, &[0.0, 100.0, 10.0, 50.0, 0.0, 100.0, 100.0, 100.0, 50.0, 0.0]);
        assert_eq!(a[0].len(), n, "the selection keeps its length");
        assert!(a.iter().flatten().all(|x| x.is_finite()));
        let early = freq(&a[0], 2000..30_000);
        let late = freq(&a[1], n - 30_000..n - 2000);
        // Approaching: f / (1 − v/c) ≈ 1088 Hz; leaving: f / (1 + v/c) ≈ 925 Hz
        // (a little less than the full shift, since it isn't head-on).
        assert!(early > 1060.0 && early < 1090.0, "approaching {early}");
        assert!(late > 920.0 && late < 945.0, "leaving {late}");
        // Starts on the left, ends on the right.
        let q = n / 8;
        assert!(rms(&a[0][..q]) > 2.0 * rms(&a[1][..q]), "starts left");
        assert!(rms(&a[1][n - q..]) > 2.0 * rms(&a[0][n - q..]), "ends right");
        // Loudest when closest.
        let mid = n / 2;
        let at = |i: usize| rms(&a[0][i..i + 4000]) + rms(&a[1][i..i + 4000]);
        assert!(at(mid - 2000) > 3.0 * at(0), "louder up close");
    }

    #[test]
    fn right_to_left_and_no_stereo_or_loudness_change() {
        let mut a = tone(500.0, 2.0);
        let n = a[0].len();
        run(&mut a, &[0.0, 60.0, 10.0, 50.0, 1.0, 100.0, 0.0, 100.0, 50.0, 0.0]);
        let q = n / 8;
        assert!(rms(&a[1][..q]) > 2.0 * rms(&a[0][..q]), "starts right");
        // Stereo movement 0 and loudness 0: channels stay equal and level.
        let mut b = tone(500.0, 2.0);
        run(&mut b, &[0.0, 60.0, 10.0, 50.0, 0.0, 0.0, 0.0, 100.0, 50.0, 0.0]);
        assert!((rms(&b[0][..q]) - rms(&b[1][..q])).abs() < 1e-3);
        assert!((rms(&b[0][..q]) - rms(&b[0][n - q..])).abs() < 0.02);
    }

    #[test]
    fn mono_works() {
        let mut a = vec![tone(800.0, 1.0).remove(0)];
        run(&mut a, &PRESETS[0].values.to_vec());
        assert_eq!(a.len(), 1);
        assert!(a[0].iter().all(|x| x.is_finite()) && rms(&a[0]) > 0.01);
    }

    #[test]
    fn speed_change_lengthens_and_lowers_pitch() {
        let mut a = tone(1000.0, 2.0);
        let n = a[0].len();
        // 100% to 50%, evenly: length n · ln(2) / 0.5 ≈ 1.386 n.
        run(&mut a, &[1.0, 60.0, 10.0, 50.0, 0.0, 100.0, 100.0, 100.0, 50.0, 0.0]);
        let len = a[0].len() as f64;
        assert!((len / n as f64 - 2f64.ln() / 0.5).abs() < 0.01, "{}", len / n as f64);
        let m = a[0].len();
        assert!((freq(&a[0], 100..4000) - 1000.0).abs() < 15.0);
        assert!((freq(&a[0], m - 4000..m - 100) - 500.0).abs() < 15.0);
        // Speeding up to 200% shortens it.
        let mut b = tone(1000.0, 2.0);
        run(&mut b, &[1.0, 60.0, 10.0, 50.0, 0.0, 100.0, 100.0, 100.0, 200.0, 2.0]);
        assert!(b[0].len() < n);
        assert!(b.iter().flatten().all(|x| x.is_finite() && x.abs() < 1.0));
    }

    #[test]
    fn raised_pitch_does_not_alias() {
        // 15 kHz at 250% would fold back to an audible tone; band-limited
        // reading removes it instead.
        let mut a = tone(15_000.0, 1.0);
        run(&mut a, &[1.0, 60.0, 10.0, 50.0, 0.0, 100.0, 100.0, 250.0, 250.0, 0.0]);
        let m = a[0].len();
        assert!(rms(&a[0][1000..m - 1000]) < 0.02, "{}", rms(&a[0][1000..m - 1000]));
    }

    #[test]
    fn extremes_stay_finite() {
        for values in [
            [0.0, MAX_KMH, 0.1, -200.0, 1.0, 100.0, 100.0, 5.0, 400.0, 2.0],
            [0.0, 0.1, 1000.0, 300.0, 0.0, 0.0, 0.0, 400.0, 5.0, 1.0],
            [1.0, 0.1, 0.1, 0.0, 0.0, 0.0, 0.0, 5.0, 5.0, 2.0],
            [1.0, 0.1, 0.1, 0.0, 0.0, 0.0, 0.0, 400.0, 400.0, 0.0],
        ] {
            let mut a = tone(440.0, 0.25);
            run(&mut a, &values);
            assert!(!a[0].is_empty() && a.iter().flatten().all(|x| x.is_finite()), "{values:?}");
        }
    }

    #[test]
    fn presets_have_a_value_per_param() {
        for p in &PRESETS {
            assert_eq!(p.values.len(), PARAMS.len(), "{}", p.name);
        }
    }

    #[test]
    fn cancelling_leaves_the_input_alone() {
        let mut a = tone(440.0, 1.0);
        let before = a.clone();
        let progress = Progress::new();
        progress.cancel();
        let r = Doppler.offline_progress(&mut a, PRESETS[0].values, RATE as f32, &progress);
        assert!(r.is_err());
        assert_eq!(a, before);
    }
}
