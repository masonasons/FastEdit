//! Offline application of effects to a document range.

use std::ops::Range;

use fastedit_core::{Audio, AudioBuilder};

use crate::{Ctx, Effect, ParamKind, Render};

const BLOCK: usize = 4096;
/// Tail samples quieter than this are trimmed (≈ -96 dBFS).
const TAIL_FLOOR: f32 = 1.6e-5;

/// Analyse `range` of `audio` to build the processor context.
pub fn prepare_ctx(audio: &Audio, range: Range<usize>) -> Ctx {
    Ctx {
        rate: audio.rate() as f32,
        channels: audio.channels(),
        range_len: range.len() as u64,
        peak: audio.peak(range),
    }
}

/// Result of rendering: replace `replace` in the source with `audio`.
pub struct Rendered {
    pub audio: Audio,
    pub replace: Range<usize>,
}

/// Run `effect` over `range` of `audio`. Effects with tails mix the tail
/// into whatever follows the range, extending the file only past its end.
pub fn apply(effect: &dyn Effect, params: &[f32], audio: &Audio, range: Range<usize>) -> Rendered {
    let nch = audio.channels();
    let ctx = prepare_ctx(audio, range.clone());

    if effect.render() == Render::Offline {
        let mut chans: Vec<Vec<f32>> = vec![Vec::with_capacity(range.len()); nch];
        audio.for_each_chunk(range.clone(), |_, c| {
            for (d, s) in chans.iter_mut().zip(c) {
                d.extend_from_slice(s);
            }
        });
        effect.offline(&mut chans, params, audio.rate() as f32);
        return Rendered { audio: Audio::from_planar(audio.rate(), chans), replace: range };
    }

    let mut proc = effect.create(&ctx, params);
    proc.reset();
    let mut scratch: Vec<Vec<f32>> = vec![vec![0.0; BLOCK]; nch];
    let mut out = AudioBuilder::new(audio.rate(), nch);

    // Latency compensation: drop the first `latency` output frames, and feed
    // that many frames of silence after the range to flush the rest out.
    let latency = proc.latency();
    let mut skip = latency;
    let total = range.len() + latency;
    let mut done = 0;
    while done < total {
        let n = BLOCK.min(total - done);
        let mut bufs: Vec<&mut [f32]> = scratch.iter_mut().map(|v| &mut v[..n]).collect();
        let real = n.min(range.len().saturating_sub(done));
        if real > 0 {
            let mut head: Vec<&mut [f32]> = bufs.iter_mut().map(|b| &mut b[..real]).collect();
            audio.read(range.start + done, &mut head);
        }
        for b in bufs.iter_mut() {
            b[real..].fill(0.0);
        }
        proc.process(done as u64, &mut bufs);
        let from = skip.min(n);
        skip -= from;
        if from < n {
            let refs: Vec<&[f32]> = bufs.iter().map(|b| &b[from..]).collect();
            out.push(&refs);
        }
        done += n;
    }

    let tail_secs = match effect.render() {
        Render::Tail(s) => s,
        _ => 0.0,
    };
    if tail_secs <= 0.0 {
        return Rendered { audio: out.finish(), replace: range };
    }

    // Render the tail with silent input, then trim it to where it decays.
    let tail_max = (tail_secs * audio.rate() as f32) as usize;
    // Give up once it has been silent for a second plus every delay the
    // effect is set to (in ms), so a long echo's repeats are still waited for.
    let delays: f32 = effect
        .params()
        .iter()
        .zip(params)
        .filter(|(p, _)| p.unit == "ms" && matches!(p.kind, ParamKind::Number { .. }))
        .map(|(p, &v)| p.clamp(v).max(0.0) * 0.001)
        .sum();
    let quiet_limit = ((1.0 + delays.min(tail_secs)) * audio.rate() as f32) as usize;
    let mut tail: Vec<Vec<f32>> = vec![Vec::with_capacity(tail_max.min(1 << 20)); nch];
    let mut done = 0;
    let mut last_loud = 0;
    while done < tail_max {
        let n = BLOCK.min(tail_max - done);
        for v in scratch.iter_mut() {
            v[..n].fill(0.0);
        }
        let mut bufs: Vec<&mut [f32]> = scratch.iter_mut().map(|v| &mut v[..n]).collect();
        proc.process((range.len() + done) as u64, &mut bufs);
        let mut block_loud = false;
        for (ch, b) in bufs.iter().enumerate() {
            if let Some(i) = b.iter().rposition(|s| s.abs() > TAIL_FLOOR) {
                last_loud = last_loud.max(done + i + 1);
                block_loud = true;
            }
            tail[ch].extend_from_slice(b);
        }
        done += n;
        if !block_loud && done - last_loud > quiet_limit {
            break;
        }
    }
    for t in tail.iter_mut() {
        t.truncate(last_loud);
    }
    let tail_len = last_loud;
    // Mix the tail over the audio that follows the range.
    let follow = range.end..(range.end + tail_len).min(audio.len());
    audio.for_each_chunk(follow.clone(), |off, c| {
        for (t, s) in tail.iter_mut().zip(c) {
            for (d, x) in t[off..off + s.len()].iter_mut().zip(s.iter()) {
                *d += x;
            }
        }
    });
    let refs: Vec<&[f32]> = tail.iter().map(Vec::as_slice).collect();
    out.push(&refs);
    Rendered { audio: out.finish(), replace: range.start..follow.end }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry;

    fn tone(n: usize) -> Audio {
        let s: Vec<f32> = (0..n).map(|i| (i as f32 * 0.03).sin() * 0.5).collect();
        Audio::from_planar(44100, vec![s.clone(), s])
    }

    #[test]
    fn every_effect_renders_finite_output() {
        let a = tone(20_000);
        for e in registry() {
            let r = apply(*e, &e.defaults(), &a, 1000..9000);
            assert!(r.audio.len() >= 8000, "{} too short", e.id());
            let mut ok = true;
            r.audio.for_each_chunk(0..r.audio.len(), |_, c| {
                ok &= c.iter().all(|ch| ch.iter().all(|s| s.is_finite()));
            });
            assert!(ok, "{} produced non-finite samples", e.id());
        }
    }

    #[test]
    fn maximize_hits_target() {
        let a = tone(10_000);
        let e = registry().iter().find(|e| e.id() == "maximize").unwrap();
        let r = apply(*e, &[-1.0], &a, 0..10_000);
        let p = r.audio.peak(0..r.audio.len())[0];
        assert!((crate::gain_to_db(p) + 1.0).abs() < 0.05, "peak {p}");
    }

    #[test]
    fn echo_tail_mixes_into_following_audio() {
        let a = tone(44100);
        let e = registry().iter().find(|e| e.id() == "echo").unwrap();
        let r = apply(*e, &e.defaults(), &a, 0..10_000);
        assert!(r.replace.end > 10_000);
        // Tail runs past the end of this 1 s file, so the file grows.
        assert_eq!(r.replace.end, 44100);
        assert!(r.audio.len() > r.replace.len());
    }

    /// Effects with lookahead (Auto Gain) or FFT blocks (Reduce Vocals) delay
    /// their output; applying them must not shift the audio in the file.
    #[test]
    fn latency_is_compensated() {
        // A single loud click in silence, with different left and right
        // so Reduce Vocals has side content to keep.
        let n = 30_000;
        let click = 12_000;
        let mut l = vec![0.0f32; n];
        let mut r = vec![0.0f32; n];
        l[click] = 0.5;
        r[click] = -0.5;
        let a = Audio::from_planar(44100, vec![l, r]);
        for id in ["auto_gain", "reduce_vocals"] {
            let e = registry().iter().find(|e| e.id() == id).unwrap();
            let out = apply(*e, &e.defaults(), &a, 0..n);
            assert_eq!(out.audio.len(), n, "{id} changed the length");
            let mut peak_at = 0;
            let mut peak = 0.0f32;
            for i in 0..n {
                let s = out.audio.sample(0, i).abs();
                if s > peak {
                    peak = s;
                    peak_at = i;
                }
            }
            assert!(peak > 0.1, "{id} lost the click");
            assert!(peak_at.abs_diff(click) <= 1, "{id} moved the click from {click} to {peak_at}");
        }
    }

    #[test]
    fn reverse_offline() {
        let a = Audio::from_planar(1000, vec![vec![1.0, 2.0, 3.0]]);
        let e = registry().iter().find(|e| e.id() == "reverse").unwrap();
        let r = apply(*e, &[], &a, 0..3);
        assert_eq!(r.audio.sample(0, 0), 3.0);
    }

    /// An echo longer than the selection plus a second still gets its
    /// repeats: the tail waits out the delay before deciding it's silent.
    #[test]
    fn long_echo_delay_reaches_the_tail() {
        let rate = 8000;
        // A quarter of a second of tone at 8 kHz.
        let s: Vec<f32> = (0..rate / 4).map(|i| (i as f32 * 0.03).sin() * 0.5).collect();
        let a = Audio::from_planar(rate as u32, vec![s.clone(), s]);
        let e = registry().iter().find(|e| e.id() == "echo").unwrap();
        let mut p = e.defaults();
        p[0] = 5000.0; // 5 s, past the normal range
        let r = apply(*e, &p, &a, 0..a.len());
        let at = 5 * rate;
        assert!(r.audio.len() >= at + rate / 4, "tail ends at {}", r.audio.len());
        let repeat = r.audio.peak(at..at + rate / 4)[0];
        assert!(repeat > 0.1, "repeat at 5 s only {repeat}");
    }
}

/// Typed values may go as far as each parameter's hard limits: every effect
/// and generator must stay finite and sane anywhere within them.
#[cfg(test)]
mod extremes {
    use fastedit_core::Audio;

    use super::apply;
    use crate::{Ctx, Effect, ParamKind, Render, generate, generators, registry};

    const RATE: u32 = 44100;
    /// About 0.3 s.
    const FRAMES: usize = 13_230;
    /// No output sample may reach this.
    const SANE: f32 = 1000.0;

    /// xorshift32: deterministic, no dependencies.
    struct Rng(u32);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0
        }
        /// Uniform in [0, 1).
        fn unit(&mut self) -> f32 {
            (self.next() >> 8) as f32 / (1u32 << 24) as f32
        }
    }

    /// Input sample: a centred 220 Hz sine at half scale plus a little noise
    /// that differs between channels.
    fn input_sample(rng: &mut Rng, frame: usize) -> f32 {
        let t = frame as f32 / RATE as f32;
        (std::f32::consts::TAU * 220.0 * t).sin() * 0.5 + (rng.unit() * 2.0 - 1.0) * 0.1
    }

    fn input(channels: usize) -> Audio {
        let mut rng = Rng(0x2545_F491);
        let chans = (0..channels).map(|_| (0..FRAMES).map(|i| input_sample(&mut rng, i)).collect()).collect();
        Audio::from_planar(RATE, chans)
    }

    /// Index and hard limits of every number parameter.
    fn numbers(e: &dyn Effect) -> Vec<(usize, f32, f32)> {
        e.params()
            .iter()
            .enumerate()
            .filter(|(_, p)| matches!(p.kind, ParamKind::Number { .. }))
            .map(|(i, p)| (i, p.limit_min, p.limit_max))
            .collect()
    }

    fn all() -> impl Iterator<Item = &'static &'static dyn Effect> {
        registry().iter().chain(generators())
    }

    fn check(audio: &Audio, what: &str) {
        let mut bad = None;
        audio.for_each_chunk(0..audio.len(), |off, chans| {
            for (ch, b) in chans.iter().enumerate() {
                if bad.is_some() {
                    return;
                }
                if let Some(i) = b.iter().position(|s| !(s.is_finite() && s.abs() < SANE)) {
                    bad = Some((ch, off + i, b[i]));
                }
            }
        });
        if let Some((ch, frame, s)) = bad {
            panic!("{what}: channel {ch}, frame {frame}: {s}");
        }
    }

    #[test]
    fn limits_contain_the_normal_range_defaults_and_presets() {
        for e in all() {
            for p in e.params() {
                if let ParamKind::Number { min, max, .. } = p.kind {
                    assert!(
                        p.limit_min <= min && min <= p.default && p.default <= max && max <= p.limit_max,
                        "{} {}",
                        e.id(),
                        p.id
                    );
                }
            }
            for preset in e.presets() {
                for (v, p) in preset.values.iter().zip(e.params()) {
                    assert_eq!(p.clamp(*v), *v, "{} preset {}: {}", e.id(), preset.name, p.id);
                }
            }
        }
    }

    /// Each number parameter at its hard minimum and then its maximum, the
    /// others at their defaults, rendered offline in stereo and in mono.
    #[test]
    fn every_number_param_at_its_hard_limits() {
        for channels in [2, 1] {
            let source = input(channels);
            for e in registry() {
                for (i, lo, hi) in numbers(*e) {
                    for v in [lo, hi] {
                        let mut params = e.defaults();
                        params[i] = v;
                        let what = format!("{} {} = {v}, {channels} ch", e.id(), e.params()[i].id);
                        let out = apply(*e, &params, &source, 0..FRAMES);
                        // Offline effects may change the length (Time, Pitch).
                        if e.render() != Render::Offline {
                            assert!(out.audio.len() >= FRAMES, "{what}: too short");
                        }
                        assert!(!out.audio.is_empty(), "{what}: empty");
                        assert_eq!(out.audio.channels(), channels, "{what}");
                        check(&out.audio, &what);
                    }
                }
            }
            for g in generators() {
                for (i, lo, hi) in numbers(*g) {
                    for v in [lo, hi] {
                        let mut params = g.defaults();
                        params[i] = v;
                        let what = format!("{} {} = {v}, {channels} ch", g.id(), g.params()[i].id);
                        let out = generate(*g, &params, RATE, channels, FRAMES);
                        assert_eq!(out.len(), FRAMES, "{what}");
                        check(&out, &what);
                    }
                }
            }
        }
    }

    /// Random values anywhere within the hard limits (often at an end),
    /// one set per block.
    fn random_values(e: &dyn Effect, rng: &mut Rng) -> Vec<f32> {
        e.params()
            .iter()
            .map(|p| match p.kind {
                ParamKind::Number { .. } => match rng.next() % 5 {
                    0 => p.limit_min,
                    1 => p.limit_max,
                    2 => p.default,
                    _ => p.limit_min + (p.limit_max - p.limit_min) * rng.unit(),
                },
                ParamKind::Choice(o) => (rng.next() as usize % o.len()) as f32,
                ParamKind::Toggle => (rng.next() & 1) as f32,
            })
            .collect()
    }

    /// Live preview: parameters jump around the hard limits between blocks of
    /// uneven sizes, on the processor itself. The output stays finite.
    #[test]
    fn live_changes_across_hard_limits_stay_finite() {
        const BLOCKS: [usize; 8] = [1, 37, 64, 65, 500, 4096, 2999, 13];
        let total = RATE as usize * 2;
        for e in all() {
            for channels in [1, 2] {
                let mut rng = Rng(0x9E37_79B9 ^ channels as u32);
                let ctx = Ctx { rate: RATE as f32, channels, range_len: total as u64, peak: vec![0.6; channels] };
                let mut proc = e.create(&ctx, &e.defaults());
                proc.reset();
                let mut bufs = vec![vec![0.0f32; 4096]; channels];
                let (mut done, mut k) = (0, 0);
                while done < total {
                    let n = BLOCKS[k % BLOCKS.len()].min(total - done);
                    k += 1;
                    for b in bufs.iter_mut() {
                        for (j, s) in b[..n].iter_mut().enumerate() {
                            *s = input_sample(&mut rng, done + j);
                        }
                    }
                    let vals = random_values(*e, &mut rng);
                    proc.set_params(&vals);
                    let mut refs: Vec<&mut [f32]> = bufs.iter_mut().map(|b| &mut b[..n]).collect();
                    proc.process(done as u64, &mut refs);
                    for (ch, b) in bufs.iter().enumerate() {
                        if let Some(s) = b[..n].iter().find(|s| !s.is_finite()) {
                            panic!("{}: {channels} ch, channel {ch}, block at {done}: {s} after {vals:?}", e.id());
                        }
                    }
                    done += n;
                }
            }
        }
    }
}
