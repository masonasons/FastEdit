//! Offline application of effects to a document range.

use std::ops::Range;

use fastedit_core::{Audio, AudioBuilder, Cancelled, Progress};

use crate::{Ctx, Effect, ParamKind, Processor, Render};

const BLOCK: usize = 4096;
/// Tail samples quieter than this are trimmed (≈ -96 dBFS).
const TAIL_FLOOR: f32 = 1.6e-5;
/// Frames scanned for the peak between progress checks.
const SCAN_BLOCK: usize = 1 << 16;
/// The peak scan counts as this fraction of a frame of processing.
const SCAN_WEIGHT: usize = 4;

/// Analyse `range` of `audio` to build the processor context.
pub fn prepare_ctx(audio: &Audio, range: Range<usize>) -> Ctx {
    match prepare_ctx_with(audio, range, &Progress::none()) {
        Ok(ctx) => ctx,
        Err(Cancelled) => unreachable!("Progress::none never cancels"),
    }
}

/// [`prepare_ctx`], scanning in blocks: progress goes up from 0 by a
/// [`SCAN_WEIGHT`]th of a unit per frame.
fn prepare_ctx_with(audio: &Audio, range: Range<usize>, progress: &Progress) -> Result<Ctx, Cancelled> {
    let mut peak = vec![0.0f32; audio.channels()];
    let mut at = range.start;
    let scan_end = range.end.min(audio.len());
    while at < scan_end {
        progress.check()?;
        let end = (at + SCAN_BLOCK).min(scan_end);
        for (p, q) in peak.iter_mut().zip(audio.peak(at..end)) {
            *p = p.max(q);
        }
        at = end;
        progress.set_done(((at - range.start) / SCAN_WEIGHT) as u64);
    }
    Ok(Ctx { rate: audio.rate() as f32, channels: audio.channels(), range_len: range.len() as u64, peak })
}

/// Result of rendering: replace `replace` in the source with `audio`.
pub struct Rendered {
    pub audio: Audio,
    pub replace: Range<usize>,
}

/// Run `effect` over `range` of `audio`. Effects with tails mix the tail
/// into whatever follows the range, extending the file only past its end.
pub fn apply(effect: &dyn Effect, params: &[f32], audio: &Audio, range: Range<usize>) -> Rendered {
    match apply_with(effect, params, audio, range, &Progress::none()) {
        Ok(r) => r,
        Err(Cancelled) => unreachable!("Progress::none never cancels"),
    }
}

/// [`apply`], reporting progress and checking for pause and cancel every
/// block.
///
/// Whole-selection (offline) effects report through
/// [`Effect::offline_progress`]. Streamed effects count frames: a quarter
/// per frame for the peak scan (stage "Analysing"), one per frame for the
/// range and the latency flush ("Applying"), and, for effects with a tail,
/// one per frame of the longest tail possible ("Rendering tail"); a tail
/// that dies away sooner jumps to the end.
pub fn apply_with(
    effect: &dyn Effect,
    params: &[f32],
    audio: &Audio,
    range: Range<usize>,
    progress: &Progress,
) -> Result<Rendered, Cancelled> {
    let nch = audio.channels();
    progress.set_done(0);
    progress.set_total(0);

    if effect.render() == Render::Offline {
        progress.set_stage("Applying");
        progress.check()?;
        let mut chans: Vec<Vec<f32>> = (0..nch).map(|_| Vec::with_capacity(range.len())).collect();
        audio.for_each_chunk(range.clone(), |_, c| {
            for (d, s) in chans.iter_mut().zip(c) {
                d.extend_from_slice(s);
            }
        });
        effect.offline_progress(&mut chans, params, audio.rate() as f32, progress)?;
        let rendered = Rendered { audio: Audio::from_planar(audio.rate(), chans), replace: range };
        progress.finish();
        return Ok(rendered);
    }

    let tail_secs = match effect.render() {
        Render::Tail(s) => s,
        _ => 0.0,
    };
    let tail_max = if tail_secs > 0.0 { (tail_secs * audio.rate() as f32) as usize } else { 0 };
    // The share of each phase, as described above; the latency is only
    // known once the processor exists, so it's added then.
    let scan_share = (range.len() / SCAN_WEIGHT) as u64;
    progress.set_total(scan_share + range.len() as u64 + tail_max as u64);
    progress.set_stage("Analysing");
    let ctx = prepare_ctx_with(audio, range.clone(), progress)?;
    progress.set_stage("Applying");

    let mut proc = effect.create(&ctx, params);
    proc.reset();
    // A tail gives up once it has been silent for a second plus every delay
    // the effect is set to (in ms), so a long echo's repeats are still
    // waited for.
    let delays: f32 = effect
        .params()
        .iter()
        .zip(params)
        .filter(|(p, _)| p.unit == "ms" && matches!(p.kind, ParamKind::Number { .. }))
        .map(|(p, &v)| p.clamp(v).max(0.0) * 0.001)
        .sum();
    let quiet_limit = ((1.0 + delays.min(tail_secs)) * audio.rate() as f32) as usize;
    stream(proc.as_mut(), audio, range, tail_max, quiet_limit, scan_share, progress)
}

/// Run a processor that already exists (a hosted plugin's) over `range` of
/// `audio`, the way [`apply_with`] runs a streamed effect: in blocks, with
/// the processor's [`latency`](crate::Processor::latency) compensated (its
/// first output frames dropped and silence fed after the range to flush the
/// rest out), so the result lines up with the original.
///
/// `tail_frames` is the longest tail to render after the range (0 for
/// none): it's mixed into the audio that follows, extending the file only
/// past its end, and trimmed to where it falls below about -96 dBFS. It stops
/// early once it has been silent for half of `tail_frames` (at least 2 s).
///
/// The processor gets every channel of `audio`; it's [`reset`] first and
/// [`stop`]ped at the end (also when cancelled), on this thread. Progress:
/// stage "Applying", one unit per frame of the range and latency, then
/// "Rendering tail", one per frame of `tail_frames`.
///
/// [`reset`]: crate::Processor::reset
/// [`stop`]: crate::Processor::stop
pub fn apply_processor(
    proc: &mut dyn Processor,
    audio: &Audio,
    range: Range<usize>,
    tail_frames: usize,
    progress: &Progress,
) -> Result<Rendered, Cancelled> {
    progress.set_done(0);
    progress.set_total(range.len() as u64 + tail_frames as u64);
    progress.set_stage("Applying");
    proc.reset();
    let quiet_limit = (tail_frames / 2).max(2 * audio.rate() as usize).min(tail_frames);
    let r = stream(proc, audio, range, tail_frames, quiet_limit, 0, progress);
    proc.stop();
    r
}

/// The streamed part of rendering: the range plus latency flush in blocks,
/// then (if `tail_max` > 0) the tail with silent input, trimmed to where it
/// decays and mixed over the audio that follows. Progress counts from
/// `main_base`, one unit per frame.
fn stream(
    proc: &mut dyn Processor,
    audio: &Audio,
    range: Range<usize>,
    tail_max: usize,
    quiet_limit: usize,
    main_base: u64,
    progress: &Progress,
) -> Result<Rendered, Cancelled> {
    let nch = audio.channels();
    let mut scratch: Vec<Vec<f32>> = vec![vec![0.0; BLOCK]; nch];
    let mut out = AudioBuilder::new(audio.rate(), nch);

    // Latency compensation: drop the first `latency` output frames, and feed
    // that many frames of silence after the range to flush the rest out.
    let latency = proc.latency();
    let mut skip = latency;
    let total = range.len() + latency;
    let tail_base = main_base + total as u64;
    progress.set_total(tail_base + tail_max as u64);
    progress.set_done(main_base);
    let mut done = 0;
    while done < total {
        progress.check()?;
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
        progress.set_done(main_base + done as u64);
    }

    if tail_max == 0 {
        let rendered = Rendered { audio: out.finish(), replace: range };
        progress.finish();
        return Ok(rendered);
    }

    // Render the tail with silent input, then trim it to where it decays,
    // giving up once it has been silent for `quiet_limit` frames.
    progress.set_stage("Rendering tail");
    let mut tail: Vec<Vec<f32>> = (0..nch).map(|_| Vec::with_capacity(tail_max.min(1 << 20))).collect();
    let mut done = 0;
    let mut last_loud = 0;
    while done < tail_max {
        progress.check()?;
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
        progress.set_done(tail_base + done as u64);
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
    let rendered = Rendered { audio: out.finish(), replace: range.start..follow.end };
    progress.finish();
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::registry;
    use crate::test_util::{assert_complete, cancel_when, samples, wait_for, watched};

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

    fn effect(id: &str) -> &'static dyn Effect {
        *registry().iter().find(|e| e.id() == id).unwrap()
    }

    /// `secs` of stereo tone, sharing one block of storage.
    fn long_tone(secs: usize) -> Audio {
        let block = tone(fastedit_core::audio::BLOCK_FRAMES);
        let mut a = Audio::empty(44100, 2);
        while a.len() < secs * 44100 {
            a.insert(a.len(), &block);
        }
        a.crop(0..secs * 44100);
        a
    }

    /// Every effect, through `apply_with`: the same result as `apply`, the
    /// progress never past its total and complete at the end.
    #[test]
    fn every_effect_reports_progress_to_the_end() {
        let a = tone(60_000);
        for e in registry() {
            let p = Progress::new();
            let (r, _) = watched(&p, || apply_with(*e, &e.defaults(), &a, 1000..50_000, &p));
            let r = r.unwrap();
            assert_complete(&p, e.id());
            let plain = apply(*e, &e.defaults(), &a, 1000..50_000);
            assert_eq!(r.replace, plain.replace, "{}", e.id());
            assert_eq!(samples(&r.audio), samples(&plain.audio), "{}", e.id());
        }
    }

    /// A long streamed effect (with a tail), a long one with latency and a
    /// long whole-selection one each stop promptly when cancelled part way,
    /// and at once when cancelled before they start.
    #[test]
    fn apply_with_cancels_quickly_on_long_input() {
        if crate::test_util::on_ci() {
            return;
        }
        let a = long_tone(300);
        for id in ["echo", "auto_gain", "reverse"] {
            let e = effect(id);
            let p = Progress::new();
            p.cancel();
            let t = Instant::now();
            assert!(matches!(apply_with(e, &e.defaults(), &a, 0..a.len(), &p), Err(Cancelled)), "{id}");
            assert!(t.elapsed() < Duration::from_millis(1000), "{id}: {:?} to notice", t.elapsed());

            let a2 = a.clone();
            let (r, took) = cancel_when(
                |p| p.fraction().is_some_and(|f| f > 0.3),
                move |p| apply_with(e, &e.defaults(), &a2, 0..a2.len(), p).map(|r| r.audio.len()),
            );
            assert_eq!(r, Err(Cancelled), "{id}");
            assert!(took < Duration::from_millis(1000), "{id}: took {took:?} to stop");
        }
    }

    /// Writes a constant 0.5 (so its tail never dies away) and takes 1 ms
    /// per block, so each phase lasts long enough to catch.
    struct Slow;
    struct SlowProc;
    impl crate::Processor for SlowProc {
        fn set_params(&mut self, _: &[f32]) {}
        fn reset(&mut self) {}
        fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
            std::thread::sleep(Duration::from_millis(1));
            for b in bufs.iter_mut() {
                b.fill(0.5);
            }
        }
    }
    impl Effect for Slow {
        fn id(&self) -> &'static str {
            "slow"
        }
        fn name(&self) -> &'static str {
            "Slow"
        }
        fn category(&self) -> crate::Category {
            crate::Category::Special
        }
        fn render(&self) -> Render {
            Render::Tail(5.0)
        }
        fn create(&self, _: &Ctx, _: &[f32]) -> Box<dyn crate::Processor> {
            Box::new(SlowProc)
        }
    }

    /// Stages in order, a tail that takes its share of the bar, and a cancel
    /// caught in each phase.
    #[test]
    fn apply_with_stages_and_cancel_in_each_phase() {
        let a = long_tone(2);
        let range = 0..a.len();
        let p = Progress::new();
        let stages = std::sync::Mutex::new(Vec::<String>::new());
        let (r, between) = watched(&p, || {
            let q = p.clone();
            let watcher = std::thread::spawn(move || {
                let mut seen: Vec<String> = Vec::new();
                while q.fraction() != Some(1.0) {
                    let s = q.stage();
                    if seen.last() != Some(&s) {
                        seen.push(s);
                    }
                    std::thread::yield_now();
                }
                seen
            });
            let r = apply_with(&Slow, &[], &a, range.clone(), &p);
            *stages.lock().unwrap() = watcher.join().unwrap();
            r
        });
        let r = r.unwrap();
        assert_complete(&p, "slow");
        assert!(between > 10);
        // The whole tail (5 s, never quiet) is rendered.
        assert_eq!(r.audio.len(), a.len() + 5 * 44100);
        let stages = stages.into_inner().unwrap();
        let stages: Vec<&str> = stages.iter().map(String::as_str).filter(|s| !s.is_empty()).collect();
        assert!(stages.ends_with(&["Applying", "Rendering tail"]), "{stages:?}");

        for (stage, after) in [("Applying", 0.1), ("Rendering tail", 0.5)] {
            let (a2, r2) = (a.clone(), range.clone());
            let (r, took) = cancel_when(
                move |p| p.stage() == stage && p.fraction().is_some_and(|f| f > after),
                move |p| apply_with(&Slow, &[], &a2, r2.clone(), p).map(|r| r.audio.len()),
            );
            assert_eq!(r, Err(Cancelled), "{stage}");
            assert!(took < Duration::from_millis(1000), "{stage}: took {took:?}");
        }
    }

    /// Paused part way, `apply_with` stops advancing; resumed, it finishes
    /// with the same result.
    #[test]
    fn apply_with_pauses_and_resumes() {
        let a = long_tone(2);
        let p = Progress::new();
        p.set_paused(true);
        let (q, a2) = (p.clone(), a.clone());
        let worker = std::thread::spawn(move || apply_with(&Slow, &[], &a2, 0..a2.len(), &q).map(|r| samples(&r.audio)));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(p.done(), 0, "started while paused");
        assert!(!worker.is_finished());
        p.set_paused(false);
        wait_for("some progress", || p.fraction().is_some_and(|f| f > 0.3));
        p.set_paused(true);
        std::thread::sleep(Duration::from_millis(100));
        let held = p.done();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(p.done(), held, "advanced while paused");
        assert!(!worker.is_finished(), "finished while paused");
        p.set_paused(false);
        let out = worker.join().unwrap().unwrap();
        assert_complete(&p, "resumed");
        assert_eq!(out, samples(&apply(&Slow, &[], &a, 0..a.len()).audio));
    }

    #[test]
    fn generate_with_reports_and_cancels() {
        for g in crate::generators() {
            let p = Progress::new();
            let (out, _) = watched(&p, || crate::generate_with(*g, &g.defaults(), 44100, 2, 441_000, &p));
            let out = out.unwrap();
            assert_complete(&p, g.id());
            assert_eq!(p.stage(), "Generating");
            assert_eq!(samples(&out), samples(&crate::generate(*g, &g.defaults(), 44100, 2, 441_000)));

            let p = Progress::new();
            p.cancel();
            assert!(crate::generate_with(*g, &g.defaults(), 44100, 2, 441_000, &p).is_err());
            let (r, took) = cancel_when(
                |p| p.done() > 0,
                move |p| crate::generate_with(*g, &g.defaults(), 44100, 2, 44100 * 600, p).map(|a| a.len()),
            );
            assert_eq!(r, Err(Cancelled), "{}", g.id());
            assert!(took < Duration::from_millis(1000), "{}: took {took:?}", g.id());
        }
    }

    /// Reverse swaps in blocks: the same as reversing each channel whole, at
    /// lengths around the block size, odd and even.
    #[test]
    fn reverse_in_blocks_matches_a_plain_reverse() {
        let e = effect("reverse");
        let b = crate::effects::OFFLINE_BLOCK;
        for n in [0, 1, 2, 3, 100, 2 * b - 1, 2 * b, 2 * b + 1, 5 * b + 7] {
            let x: Vec<Vec<f32>> = (0..2).map(|c| (0..n).map(|i| (i * 2 + c) as f32).collect()).collect();
            let mut got = x.clone();
            let p = Progress::new();
            e.offline_progress(&mut got, &[], 44100.0, &p).unwrap();
            let want: Vec<Vec<f32>> = x.iter().map(|c| c.iter().rev().copied().collect()).collect();
            assert!(got == want, "length {n}");
            assert_eq!(p.done(), p.total().unwrap_or(0), "length {n}");
        }
    }

    /// Trim Silence scans in from each end in blocks: silence many blocks
    /// long is trimmed just as before.
    #[test]
    fn trim_silence_scans_long_silence_in_blocks() {
        let e = effect("trim_silence");
        let pad = 3 * crate::effects::OFFLINE_BLOCK + 123;
        let mut x = vec![0.0f32; pad];
        x.extend((0..1000).map(|i| ((i as f32) * 0.3).sin() * 0.5));
        x.extend(vec![0.0f32; pad + 77]);
        let loud: Vec<usize> = x.iter().enumerate().filter(|(_, s)| s.abs() > crate::db_to_gain(-40.0)).map(|(i, _)| i).collect();
        let (first, last) = (loud[0], *loud.last().unwrap());
        let mut v = vec![x.clone(), vec![0.0; x.len()]];
        let p = Progress::new();
        let (r, _) = watched(&p, || e.offline_progress(&mut v, &[2.0, -40.0, 0.0], 44100.0, &p));
        r.unwrap();
        assert_complete(&p, "trim");
        assert_eq!(v[0], x[first..=last]);
        assert_eq!(v[1].len(), v[0].len());
    }

    /// Delays its input by `delay` frames, reporting that as latency if
    /// `report`; otherwise it acts as a one-repeat echo (dry plus the
    /// delayed copy). Counts `stop` calls.
    struct DelayProc {
        delay: usize,
        report: bool,
        lines: Vec<Vec<f32>>,
        at: usize,
        stops: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    impl crate::Processor for DelayProc {
        fn set_params(&mut self, _: &[f32]) {}
        fn reset(&mut self) {
            for l in self.lines.iter_mut() {
                l.fill(0.0);
            }
            self.at = 0;
        }
        fn process(&mut self, _: u64, bufs: &mut [&mut [f32]]) {
            let n = bufs[0].len();
            for i in 0..n {
                let slot = (self.at + i) % self.delay;
                for (b, line) in bufs.iter_mut().zip(self.lines.iter_mut()) {
                    let old = line[slot];
                    line[slot] = b[i];
                    b[i] = if self.report { old } else { b[i] + old };
                }
            }
            self.at = (self.at + n) % self.delay;
        }
        fn latency(&self) -> usize {
            if self.report { self.delay } else { 0 }
        }
        fn stop(&mut self) {
            self.stops.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn delay_proc(delay: usize, report: bool) -> (DelayProc, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let stops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let p = DelayProc { delay, report, lines: vec![vec![0.0; delay]; 2], at: 7, stops: stops.clone() };
        (p, stops)
    }

    /// A processor reporting latency: the result lines up with the original
    /// (a click stays put), keeps its length, and `stop` is called once.
    #[test]
    fn apply_processor_compensates_latency_and_stops() {
        let (n, click) = (30_000, 12_345);
        let mut l = vec![0.0f32; n];
        l[click] = 0.5;
        let a = Audio::from_planar(44100, vec![l.clone(), l]);
        let (mut p, stops) = delay_proc(BLOCK + 300, true);
        let r = apply_processor(&mut p, &a, 1000..n, 0, &Progress::none()).unwrap();
        assert_eq!(r.replace, 1000..n);
        assert_eq!(r.audio.len(), n - 1000);
        assert_eq!(r.audio.sample(0, click - 1000), 0.5);
        assert_eq!(r.audio.sample(1, click - 1000), 0.5);
        assert_eq!(stops.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    /// A tail (an echo past the end of the range) is mixed into the audio
    /// that follows, and trimmed once it has died away.
    #[test]
    fn apply_processor_mixes_its_tail_into_what_follows() {
        let n = 44100 * 4;
        let mut x = vec![0.1f32; n];
        x[9_000] = 0.5;
        let a = Audio::from_planar(44100, vec![x.clone(), x]);
        let (mut p, _) = delay_proc(5_000, false);
        let p_ref = Progress::new();
        let r = apply_processor(&mut p, &a, 0..10_000, 44100, &p_ref).unwrap();
        assert_complete(&p_ref, "tail");
        // The echo of the click lands at 14_000, over the following 0.1.
        assert_eq!(r.replace.start, 0);
        assert!(r.replace.end >= 14_001, "{:?}", r.replace);
        assert!((r.audio.sample(0, 14_000) - 0.6).abs() < 1e-6, "{}", r.audio.sample(0, 14_000));
        assert!((r.audio.sample(0, 12_000) - 0.2).abs() < 1e-6);
        // Past the echo the original carries on untouched.
        assert!(r.replace.end < 15_001, "tail not trimmed: {:?}", r.replace);
    }

    #[test]
    fn apply_processor_cancels_and_still_stops() {
        let a = long_tone(2);
        let (mut p, stops) = delay_proc(100, true);
        let pr = Progress::new();
        pr.cancel();
        assert!(matches!(apply_processor(&mut p, &a, 0..a.len(), 0, &pr), Err(Cancelled)));
        assert_eq!(stops.load(std::sync::atomic::Ordering::Relaxed), 1);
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
