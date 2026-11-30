//! Offline application of effects to a document range.

use std::ops::Range;

use fastedit_core::{Audio, AudioBuilder};

use crate::{Ctx, Effect, Render};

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
        effect.offline(&mut chans, params);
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
        // Stop once a whole second has been silent.
        if !block_loud && done - last_loud > audio.rate() as usize {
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
}
