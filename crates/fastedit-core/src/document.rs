//! An open sound: audio, markers, cursor, undo history.

use std::ops::Range;
use std::path::PathBuf;

use crate::audio::Audio;
use crate::channels::ChannelMask;
use crate::loops::LoopPoints;

/// Selection between the start and finish markers, GoldWave style. Always
/// `start <= end`. A fresh document selects everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Selection {
    pub start: usize,
    pub end: usize,
}

impl Selection {
    pub fn range(&self) -> Range<usize> {
        self.start..self.end
    }
    pub fn len(&self) -> usize {
        self.end - self.start
    }
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

#[derive(Clone)]
struct Snapshot {
    label: String,
    audio: Audio,
    sel: Selection,
    cursor: usize,
    loop_points: Option<LoopPoints>,
}

pub struct Document {
    audio: Audio,
    pub path: Option<PathBuf>,
    pub modified: bool,
    sel: Selection,
    cursor: usize,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// Max undo levels kept. Snapshots share sample storage, so this mostly
    /// bounds memory held by superseded effect output.
    pub undo_limit: usize,
    /// The channels edits and effects act on (see [`ChannelMask`]).
    chans: ChannelMask,
    /// Loop points, read from and saved to the file (WAV, FLAC). They move
    /// with edits before them; undo restores them.
    loop_points: Option<LoopPoints>,
}

impl Document {
    pub fn new(audio: Audio, path: Option<PathBuf>) -> Self {
        let len = audio.len();
        Self {
            audio,
            path,
            modified: false,
            sel: Selection { start: 0, end: len },
            cursor: 0,
            undo: Vec::new(),
            redo: Vec::new(),
            undo_limit: 200,
            chans: ChannelMask::ALL,
            loop_points: None,
        }
    }

    // ---- loop points ------------------------------------------------------

    pub fn loop_points(&self) -> Option<LoopPoints> {
        self.loop_points
    }

    /// Set the loop as loaded from the file (not an edit: no undo step).
    pub fn with_loop_points(mut self, lp: Option<LoopPoints>) -> Self {
        self.loop_points = lp.filter(|l| l.end <= self.len() as u64);
        self
    }

    /// Edit > Loop Points: set them (None removes them). Undoable. False if
    /// nothing changed.
    pub fn set_loop_points(&mut self, label: &str, lp: Option<LoopPoints>) -> bool {
        // A loop past the end is refused (not taken as "remove").
        if lp.is_some_and(|l| l.end > self.len() as u64) || lp == self.loop_points {
            return false;
        }
        self.checkpoint(label);
        self.loop_points = lp;
        true
    }

    /// Move the loop for `range` having been replaced by `new_len` frames:
    /// points after it shift, points inside it stay in what replaced it.
    fn shift_loop(&mut self, range: Range<usize>, new_len: usize) {
        let Some(lp) = self.loop_points else { return };
        let (s, e, n) = (range.start as u64, range.end as u64, new_len as u64);
        let f = |p: u64| {
            if p <= s {
                p
            } else if p >= e {
                p - (e - s) + n
            } else {
                s + (p - s).min(n)
            }
        };
        self.loop_points = LoopPoints::new(f(lp.start), f(lp.end));
    }

    // ---- channel selection ------------------------------------------------

    /// The selected channels, valid for this sound's channel count.
    pub fn channel_mask(&self) -> ChannelMask {
        self.chans.normalized(self.channels())
    }

    pub fn set_channel_mask(&mut self, mask: ChannelMask) {
        self.chans = mask.normalized(self.channels());
    }

    /// Every channel is selected (the usual case: edits act on the whole
    /// sound).
    pub fn all_channels(&self) -> bool {
        self.chans.is_all(self.channels())
    }

    /// Tab / Shift+Tab: step the selection through the channels.
    pub fn cycle_channels(&mut self, forward: bool) {
        self.chans = self.channel_mask().cycle(self.channels(), forward);
    }

    pub fn audio(&self) -> &Audio {
        &self.audio
    }
    pub fn len(&self) -> usize {
        self.audio.len()
    }
    pub fn is_empty(&self) -> bool {
        self.audio.is_empty()
    }
    pub fn rate(&self) -> u32 {
        self.audio.rate()
    }
    pub fn channels(&self) -> usize {
        self.audio.channels()
    }

    pub fn title(&self) -> String {
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".into())
    }

    // ---- cursor & markers -------------------------------------------------

    pub fn cursor(&self) -> usize {
        self.cursor
    }
    pub fn set_cursor(&mut self, frame: usize) {
        self.cursor = frame.min(self.len());
    }
    pub fn selection(&self) -> Selection {
        self.sel
    }

    /// The range edits and effects act on: the selection, or the whole file
    /// when the selection is empty.
    pub fn target_range(&self) -> Range<usize> {
        if self.sel.is_empty() { 0..self.len() } else { self.sel.range() }
    }

    /// Set the start marker. If it passes the finish marker, the finish
    /// marker moves to the end of the file.
    pub fn set_start(&mut self, frame: usize) {
        let f = frame.min(self.len());
        self.sel.start = f;
        if self.sel.end < f {
            self.sel.end = self.len();
        }
    }

    /// Set the finish marker. If it precedes the start marker, the start
    /// marker moves to the beginning of the file.
    pub fn set_end(&mut self, frame: usize) {
        let f = frame.min(self.len());
        self.sel.end = f;
        if self.sel.start > f {
            self.sel.start = 0;
        }
    }

    pub fn set_selection(&mut self, start: usize, end: usize) {
        let (a, b) = if start <= end { (start, end) } else { (end, start) };
        self.sel = Selection { start: a.min(self.len()), end: b.min(self.len()) };
    }

    pub fn select_all(&mut self) {
        self.sel = Selection { start: 0, end: self.len() };
    }

    pub fn select_none(&mut self) {
        self.sel = Selection { start: self.cursor, end: self.cursor };
    }

    /// Extend the selection from the cursor by `delta` frames (Sound Forge's
    /// Shift+arrows). The cursor moves with the growing edge and the other
    /// end stays put; with no selection, or the cursor away from it, the
    /// selection starts at the cursor.
    pub fn extend_selection(&mut self, delta: isize) {
        let (sel, cur) = (self.sel, self.cursor);
        let anchor = if sel.is_empty() {
            cur
        } else if cur == sel.end {
            sel.start
        } else if cur == sel.start {
            sel.end
        } else {
            cur
        };
        let new = (cur as isize + delta).clamp(0, self.len() as isize) as usize;
        self.set_selection(anchor, new);
        self.cursor = new;
    }

    /// Select from the cursor to the start or end of the sound.
    pub fn select_to_edge(&mut self, to_end: bool) {
        let edge = if to_end { self.len() } else { 0 };
        self.set_selection(self.cursor, edge);
    }

    /// Halve or double the selection's length, keeping its start. False if
    /// there's no selection.
    pub fn scale_selection(&mut self, double: bool) -> bool {
        let sel = self.sel;
        if sel.is_empty() {
            return false;
        }
        let len = if double { sel.len() * 2 } else { (sel.len() / 2).max(1) };
        self.set_selection(sel.start, (sel.start + len).min(self.len()));
        true
    }

    /// Move the selection back or forward by its own length, keeping it
    /// inside the sound. False if there's no selection.
    pub fn shift_selection(&mut self, forward: bool) -> bool {
        let sel = self.sel;
        if sel.is_empty() {
            return false;
        }
        let len = sel.len();
        let start = if forward {
            (sel.start + len).min(self.len().saturating_sub(len))
        } else {
            sel.start.saturating_sub(len)
        };
        self.set_selection(start, start + len);
        true
    }

    // ---- undo -------------------------------------------------------------

    fn snapshot(&self, label: &str) -> Snapshot {
        Snapshot {
            label: label.into(),
            audio: self.audio.clone(),
            sel: self.sel,
            cursor: self.cursor,
            loop_points: self.loop_points,
        }
    }

    /// Record the current state before a modification.
    pub fn checkpoint(&mut self, label: &str) {
        self.undo.push(self.snapshot(label));
        if self.undo.len() > self.undo_limit {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.modified = true;
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Returns the label of the undone action.
    pub fn undo(&mut self) -> Option<String> {
        let s = self.undo.pop()?;
        let label = s.label.clone();
        self.redo.push(Snapshot { label: label.clone(), ..self.snapshot("") });
        self.restore(s);
        Some(label)
    }

    pub fn redo(&mut self) -> Option<String> {
        let s = self.redo.pop()?;
        let label = s.label.clone();
        self.undo.push(Snapshot { label: label.clone(), ..self.snapshot("") });
        self.restore(s);
        Some(label)
    }

    fn restore(&mut self, s: Snapshot) {
        self.audio = s.audio;
        self.sel = s.sel;
        self.cursor = s.cursor.min(self.audio.len());
        self.loop_points = s.loop_points;
        self.modified = true;
    }

    // ---- edits ------------------------------------------------------------

    /// Replace the whole audio (e.g. after a format conversion).
    pub fn replace_audio(&mut self, label: &str, audio: Audio) {
        self.checkpoint(label);
        self.audio = audio;
        let len = self.len() as u64;
        self.loop_points = self.loop_points.filter(|l| l.end <= len);
        self.select_all();
        self.cursor = self.cursor.min(self.len());
    }

    /// Replace `range` with processed audio of possibly different length.
    /// The selection is set to the new material.
    /// `with` has this sound's channel count; only the selected channels
    /// take it (see [`Document::splice`]).
    pub fn replace_range(&mut self, label: &str, range: Range<usize>, with: &Audio) {
        self.checkpoint(label);
        self.splice(range.clone(), with);
        self.sel = Selection { start: range.start, end: range.start + with.len() };
        // The cursor goes to the start of what was processed, so playing
        // from the cursor hears the result.
        self.cursor = range.start.min(self.len());
    }

    /// Replace `range` with `with` (which has this sound's channel count) in
    /// the selected channels only. Unselected channels keep their audio.
    /// If the lengths differ, what follows the range moves in the selected
    /// channels only, and whichever channels end up shorter are padded with
    /// silence at the end (GoldWave does the same), so the sound stays
    /// rectangular.
    fn splice(&mut self, range: Range<usize>, with: &Audio) {
        if self.all_channels() {
            self.shift_loop(range.clone(), with.len());
            self.audio.splice(range, with);
            return;
        }
        let n = self.channels();
        let with = if with.channels() == n { with.clone() } else { with.with_channels(n) };
        let mask = self.channel_mask();
        let end = if with.len() == range.len() { range.end } else { self.len() };
        // Selected channels: the new audio, then what followed the range.
        // The others: as they were. Built a chunk at a time.
        let layout: Vec<Vec<Part>> = (0..n)
            .map(|c| {
                if mask.contains(c) {
                    vec![(&with, c, 0..with.len()), (&self.audio, c, range.end..end)]
                } else {
                    vec![(&self.audio, c, range.start..end)]
                }
            })
            .collect();
        let out_len = (with.len() + end - range.end).max(end - range.start);
        let new = compose(self.rate(), out_len, &layout);
        drop(layout);
        self.audio.splice(range.start..end, &new);
    }

    /// `processed` (this sound's channel count) with its unselected
    /// channels put back to the original audio from `start` on: what
    /// applying it would sound like. For previews rendered off to the side.
    pub fn keep_unselected(&self, start: usize, processed: &Audio) -> Audio {
        if self.all_channels() || processed.channels() != self.channels() {
            return processed.clone();
        }
        let mask = self.channel_mask();
        let len = processed.len();
        let start = start.min(self.len());
        let layout: Vec<Vec<Part>> = (0..self.channels())
            .map(|c| {
                if mask.contains(c) {
                    vec![(processed, c, 0..len)]
                } else {
                    vec![(&self.audio, c, start..(start + len).min(self.len()))]
                }
            })
            .collect();
        compose(processed.rate(), len, &layout)
    }

    /// The selection's audio, in the selected channels only (one channel
    /// selected gives a mono clip).
    pub fn copy(&self) -> Option<Audio> {
        if self.sel.is_empty() {
            return None;
        }
        if self.all_channels() {
            return Some(self.audio.slice(self.sel.range()));
        }
        let range = self.sel.range();
        let layout: Vec<Vec<Part>> = self
            .channel_mask()
            .indices(self.channels())
            .into_iter()
            .map(|c| vec![(&self.audio, c, range.clone())])
            .collect();
        Some(compose(self.rate(), range.len(), &layout))
    }

    pub fn cut(&mut self) -> Option<Audio> {
        let clip = self.copy()?;
        self.delete();
        Some(clip)
    }

    pub fn delete(&mut self) -> bool {
        if self.sel.is_empty() {
            return false;
        }
        self.checkpoint("Delete");
        let start = self.sel.start;
        self.splice(self.sel.range(), &Audio::silence(self.rate(), self.channels(), 0));
        self.sel = Selection { start, end: start };
        self.cursor = start;
        true
    }

    /// Keep only the selection (in the selected channels; others keep
    /// their audio and the sound keeps its length).
    pub fn trim(&mut self) -> bool {
        if self.sel.is_empty() {
            return false;
        }
        self.checkpoint("Trim");
        if self.all_channels() {
            let (s, len) = (self.sel.start, self.len());
            self.shift_loop(self.sel.end..len, 0);
            self.shift_loop(0..s, 0);
            self.audio.crop(self.sel.range());
        } else {
            let kept = self.audio.slice(self.sel.range());
            self.splice(0..self.len(), &kept);
        }
        self.sel = Selection { start: 0, end: self.sel.len() };
        self.cursor = 0;
        true
    }

    /// Insert at the cursor, converting rate and channel layout as needed.
    /// The pasted material becomes the selection.
    pub fn paste(&mut self, clip: &Audio) {
        let clip = self.conform(clip);
        self.checkpoint("Paste");
        let at = self.cursor;
        self.splice(at..at, &clip);
        self.sel = Selection { start: at, end: at + clip.len() };
    }

    /// Insert the clipboard at `at` (GoldWave's Paste at Beginning / End /
    /// Finish); the pasted audio becomes the selection.
    pub fn paste_at(&mut self, label: &str, at: usize, clip: &Audio) {
        let clip = self.conform(clip);
        let at = at.min(self.len());
        self.checkpoint(label);
        self.splice(at..at, &clip);
        self.sel = Selection { start: at, end: at + clip.len() };
    }

    /// Overwrite audio from `at` with the clipboard (same length as the
    /// clipboard; the sound grows if it runs past the end).
    pub fn overwrite(&mut self, at: usize, clip: &Audio) {
        let clip = self.conform(clip);
        let at = at.min(self.len());
        let end = (at + clip.len()).min(self.len());
        self.checkpoint("Overwrite");
        self.splice(at..end, &clip);
        self.sel = Selection { start: at, end: at + clip.len() };
    }

    /// Replace the selection with the clipboard. False if there's no
    /// selection.
    pub fn replace_selection(&mut self, clip: &Audio) -> bool {
        if self.sel.is_empty() {
            return false;
        }
        let clip = self.conform(clip);
        let start = self.sel.start;
        self.checkpoint("Replace");
        self.splice(self.sel.range(), &clip);
        self.sel = Selection { start, end: start + clip.len() };
        true
    }

    /// Mix into the existing audio starting at the cursor, at full volume.
    pub fn mix_paste(&mut self, clip: &Audio, gain: f32) {
        let at = self.cursor;
        self.mix("Mix", clip, MixOptions { at, gain, ..MixOptions::default() });
    }

    /// What mixing `clip` would produce: the document range it changes
    /// (which may run past the end, growing the sound) and the mixed audio
    /// for that range. Used both to apply a mix and to preview it.
    pub fn mix_result(&self, clip: &Audio, opts: MixOptions) -> (Range<usize>, Audio) {
        let mut clip = self.conform(clip);
        if let Some(n) = opts.fit_len {
            clip = fit_length(&clip, n);
        }
        let at = opts.at.min(self.len());
        let end = at + clip.len();
        // The original's volume under the mix, in the selected channels:
        // a fixed level, times the ducking where the clipboard is loud.
        let duck = opts.duck.map(|d| duck_gains(&clip, opts.gain, d, self.rate()));
        let scaled = opts.original_gain != 1.0 || duck.is_some();
        let mask = self.channel_mask();
        let mut add = Vec::new();
        let mixed = Audio::build(self.rate(), self.channels(), clip.len(), |off, out| {
            for (c, o) in out.iter_mut().enumerate() {
                // Past the end of the sound the mix lands on silence.
                self.audio.read_channel(c, at + off, o);
                if scaled && mask.contains(c) {
                    for (i, s) in o.iter_mut().enumerate() {
                        *s *= opts.original_gain * duck.as_ref().map_or(1.0, |g| g[off + i]);
                    }
                }
                add.resize(o.len(), 0.0);
                clip.read_channel(c, off, &mut add);
                for (d, s) in o.iter_mut().zip(&add) {
                    *d += s * opts.gain;
                }
            }
        });
        (at..end, mixed)
    }

    /// Mix `clip` into the sound (undoable as `label`); the mixed range
    /// becomes the selection.
    pub fn mix(&mut self, label: &str, clip: &Audio, opts: MixOptions) {
        let (range, mixed) = self.mix_result(clip, opts);
        self.checkpoint(label);
        let replace = range.start..range.end.min(self.len());
        self.audio.splice(replace, &mixed);
        self.sel = Selection { start: range.start, end: range.end };
    }

    pub fn insert_silence(&mut self, frames: usize) {
        self.checkpoint("Insert silence");
        let s = Audio::silence(self.rate(), self.channels(), frames);
        let at = self.cursor;
        self.splice(at..at, &s);
        self.sel = Selection { start: at, end: at + frames };
    }

    /// `clip` converted to this document's sample rate and laid out for its
    /// channels: with every channel selected, converted to this sound's
    /// channel count; otherwise converted to as many channels as are
    /// selected and placed in those (a mono clip goes into the one selected
    /// channel), with the unselected channels silent.
    pub fn conform(&self, clip: &Audio) -> Audio {
        let mut clip = clip.clone();
        if clip.rate() != self.rate() {
            clip = clip.resampled(self.rate());
        }
        let n = self.channels();
        if self.all_channels() {
            return clip.with_channels(n);
        }
        let idx = self.channel_mask().indices(n);
        let src = clip.with_channels(idx.len());
        // Selected channels get the clip's channels in order; the rest
        // stay silent (no parts).
        let layout: Vec<Vec<Part>> = (0..n)
            .map(|c| match idx.iter().position(|&i| i == c) {
                Some(k) => vec![(&src, k, 0..src.len())],
                None => Vec::new(),
            })
            .collect();
        compose(self.rate(), clip.len(), &layout)
    }
}

/// One channel of some audio over a range of frames.
type Part<'a> = (&'a Audio, usize, Range<usize>);

/// Fill `out` with the frames from `at` on of the channel made by putting
/// `parts` end to end (silence after the last).
fn read_parts(parts: &[Part], mut at: usize, out: &mut [f32]) {
    let mut o = 0;
    for (audio, ch, range) in parts {
        if o == out.len() {
            break;
        }
        if at >= range.len() {
            at -= range.len();
            continue;
        }
        let k = (range.len() - at).min(out.len() - o);
        audio.read_channel(*ch, range.start + at, &mut out[o..o + k]);
        o += k;
        at = 0;
    }
    out[o..].fill(0.0);
}

/// `len` frames whose channel `c` is `layout[c]`'s parts end to end,
/// padded with silence. Built a chunk at a time (no full-length copies).
fn compose(rate: u32, len: usize, layout: &[Vec<Part>]) -> Audio {
    Audio::build(rate, layout.len(), len, |off, out| {
        for (parts, o) in layout.iter().zip(out.iter_mut()) {
            read_parts(parts, off, o);
        }
    })
}

/// How to mix the clipboard in (Edit > Mix).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixOptions {
    /// Frame where the mix begins.
    pub at: usize,
    /// Linear gain for the clipboard; negative inverts it.
    pub gain: f32,
    /// Linear gain for the original audio where the clipboard is mixed in
    /// (1 leaves it as it is).
    pub original_gain: f32,
    /// Lower the original wherever the clipboard is loud.
    pub duck: Option<Duck>,
    /// Trim or loop the clipboard to exactly this many frames.
    pub fit_len: Option<usize>,
}

/// How a crossfade fades (Edit > Crossfade).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FadeCurve {
    /// No fading: the overlap is simply mixed (for songs already faded).
    None,
    #[default]
    Linear,
    /// Constant power through the overlap (no dip in the middle).
    EqualPower,
    /// Straight in decibels (from −60 dB).
    Logarithmic,
}

impl FadeCurve {
    /// Fade-in gain `t` of the way through (0 to 1); the fade-out is the
    /// same curve run backwards.
    pub fn gain_in(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            FadeCurve::None => 1.0,
            FadeCurve::Linear => t,
            FadeCurve::EqualPower => (t * std::f32::consts::FRAC_PI_2).sin(),
            FadeCurve::Logarithmic => {
                if t <= 0.0 {
                    0.0
                } else {
                    10f32.powf((-60.0 + 60.0 * t) / 20.0)
                }
            }
        }
    }
}

/// Edit > Crossfade (GoldWave's).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CrossfadeOptions {
    /// How long the two overlap, in frames (shortened to fit).
    pub frames: usize,
    /// The clipboard goes after the selection (the selection fades out, the
    /// clipboard fades in); otherwise before it (the clipboard fades out,
    /// the selection fades in).
    pub clip_after: bool,
    pub curve: FadeCurve,
}

impl Document {
    /// What crossfading `clip` with the selection (or the whole sound with
    /// no selection) makes: the range it replaces, the new audio, and where
    /// in that audio the overlap is.
    pub fn crossfade_result(&self, clip: &Audio, opts: CrossfadeOptions) -> (Range<usize>, Audio, Range<usize>) {
        let range = self.target_range();
        let sel = self.audio.slice(range.clone());
        let clip = self.conform(clip);
        let (first, second) = if opts.clip_after { (&sel, &clip) } else { (&clip, &sel) };
        let (la, lb) = (first.len(), second.len());
        let overlap = opts.frames.min(la).min(lb);
        let start = la - overlap;
        // `first` fills 0..la, `second` start..start + lb; where they
        // overlap, one fades out as the other fades in.
        let gains = |pos: usize| {
            let i = pos - start;
            let t = if overlap > 1 { i as f32 / (overlap - 1) as f32 } else { 1.0 };
            (opts.curve.gain_in(1.0 - t), opts.curve.gain_in(t))
        };
        let mut b = Vec::new();
        let out = Audio::build(self.rate(), self.channels(), la + lb - overlap, |off, out| {
            for (c, o) in out.iter_mut().enumerate() {
                let k = o.len();
                first.read_channel(c, off, o);
                for pos in off.max(start)..(off + k).min(la) {
                    o[pos - off] *= gains(pos).0;
                }
                let from = off.max(start);
                if from < off + k {
                    b.resize(off + k - from, 0.0);
                    second.read_channel(c, from - start, &mut b);
                    for (j, &x) in b.iter().enumerate() {
                        let pos = from + j;
                        o[pos - off] = if pos < la { o[pos - off] + x * gains(pos).1 } else { x };
                    }
                }
            }
        });
        (range, out, start..start + overlap)
    }

    /// Effect > Resample: take `audio`, this sound converted to another
    /// sample rate. Markers, cursor and loop points move to the same times.
    pub fn resampled(&mut self, audio: Audio) {
        let ratio = audio.rate() as f64 / self.rate().max(1) as f64;
        let new_len = audio.len();
        let scale = |p: usize| ((p as f64 * ratio).round() as usize).min(new_len);
        let (sel, cursor, lp) = (self.sel, self.cursor, self.loop_points);
        self.checkpoint("Resample");
        self.audio = audio;
        self.sel = Selection { start: scale(sel.start), end: scale(sel.end) };
        self.cursor = scale(cursor);
        self.loop_points = lp.and_then(|l| {
            LoopPoints::new(scale(l.start as usize) as u64, scale(l.end as usize) as u64)
        });
    }

    /// Effect > Playback Rate: say the samples are at `rate` (they play
    /// faster or slower, pitch with them; nothing is recalculated).
    pub fn set_playback_rate(&mut self, rate: u32) -> bool {
        if rate == 0 || rate == self.rate() {
            return false;
        }
        self.checkpoint("Playback rate");
        self.audio.set_rate_raw(rate);
        true
    }

    /// Crossfade `clip` with the selection; the result becomes the
    /// selection (undoable as "Crossfade").
    pub fn crossfade(&mut self, clip: &Audio, opts: CrossfadeOptions) {
        let (range, audio, _) = self.crossfade_result(clip, opts);
        self.replace_range("Crossfade", range, &audio);
    }
}

impl Default for MixOptions {
    /// At the start, full volume, nothing else.
    fn default() -> Self {
        MixOptions { at: 0, gain: 1.0, original_gain: 1.0, duck: None, fit_len: None }
    }
}

/// Ducking for Edit > Mix: where the clipboard (at its mix volume) is above
/// `threshold`, the original under it drops to `depth`, smoothly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Duck {
    /// Clipboard level (linear peak) that starts the ducking.
    pub threshold: f32,
    /// Linear gain for the ducked original (e.g. 0.25 for 12 dB down).
    pub depth: f32,
}

/// How fast the original goes down when the clipboard gets loud, and back
/// up after it goes quiet (seconds, 63% of the way).
const DUCK_ATTACK: f32 = 0.01;
const DUCK_RELEASE: f32 = 0.3;
/// The clipboard has to stay quiet this long before the original comes
/// back up, so ducking doesn't pump between words.
const DUCK_HOLD: f32 = 0.15;

/// The original's gain for each frame of `clip`.
fn duck_gains(clip: &Audio, gain: f32, duck: Duck, rate: u32) -> Vec<f32> {
    let rate = rate.max(1) as f32;
    let coef = |secs: f32| 1.0 - (-1.0 / (secs * rate)).exp();
    let (down, up) = (coef(DUCK_ATTACK), coef(DUCK_RELEASE));
    let hold = (DUCK_HOLD * rate) as usize;
    let depth = duck.depth.clamp(0.0, 1.0);
    let mut out = Vec::with_capacity(clip.len());
    let (mut g, mut quiet_for) = (1.0f32, usize::MAX);
    clip.for_each_chunk(0..clip.len(), |_, c| {
        let n = c.first().map_or(0, |ch| ch.len());
        for i in 0..n {
            let level = c.iter().map(|ch| (ch[i] * gain).abs()).fold(0.0f32, f32::max);
            quiet_for = if level >= duck.threshold { 0 } else { quiet_for.saturating_add(1) };
            let target = if quiet_for <= hold { depth } else { 1.0 };
            g += (target - g) * if target < g { down } else { up };
            out.push(g);
        }
    });
    out
}

/// `clip` trimmed, or looped end to end, to exactly `n` frames.
fn fit_length(clip: &Audio, n: usize) -> Audio {
    if clip.is_empty() || n == 0 {
        return Audio::silence(clip.rate(), clip.channels(), n);
    }
    if clip.len() >= n {
        return clip.slice(0..n);
    }
    let len = clip.len();
    Audio::build(clip.rate(), clip.channels(), n, |off, out| {
        for (c, o) in out.iter_mut().enumerate() {
            let mut i = 0;
            while i < o.len() {
                let p = (off + i) % len;
                let k = (len - p).min(o.len() - i);
                clip.read_channel(c, p, &mut o[i..i + k]);
                i += k;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(rate: u32, n: usize, v: f32) -> Audio {
        Audio::from_planar(rate, vec![vec![v; n], vec![v; n]])
    }

    #[test]
    fn mix_adds_at_position_with_gain_and_grows_past_end() {
        let mut d = Document::new(ramp(1000, 100, 0.25), None);
        let clip = ramp(1000, 30, 0.5);
        d.mix("Mix", &clip, MixOptions { at: 80, gain: 0.5, original_gain: 1.0, duck: None, fit_len: None });
        assert_eq!(d.len(), 110);
        assert!((d.audio().sample(0, 79) - 0.25).abs() < 1e-6);
        assert!((d.audio().sample(0, 85) - 0.5).abs() < 1e-6, "{}", d.audio().sample(0, 85));
        // Past the old end: clip only.
        assert!((d.audio().sample(1, 105) - 0.25).abs() < 1e-6);
        assert_eq!(d.selection().range(), 80..110);
        // Undo restores the original.
        d.undo();
        assert_eq!(d.len(), 100);
    }

    #[test]
    fn paste_at_overwrite_and_replace() {
        let clip = ramp(1000, 10, 0.5);
        let mut d = Document::new(ramp(1000, 100, 0.0), None);
        d.paste_at("Paste at end", 1000, &clip);
        assert_eq!(d.len(), 110);
        assert_eq!(d.selection().range(), 100..110);
        assert!((d.audio().sample(0, 105) - 0.5).abs() < 1e-6);

        let mut d = Document::new(ramp(1000, 100, 0.0), None);
        d.overwrite(95, &clip);
        assert_eq!(d.len(), 105);
        assert!((d.audio().sample(0, 94)).abs() < 1e-6);
        assert!((d.audio().sample(0, 96) - 0.5).abs() < 1e-6);
        d.overwrite(10, &clip);
        assert_eq!(d.len(), 105);
        assert_eq!(d.selection().range(), 10..20);

        let mut d = Document::new(ramp(1000, 100, 0.0), None);
        d.set_selection(20, 60);
        assert!(d.replace_selection(&clip));
        assert_eq!(d.len(), 70);
        assert_eq!(d.selection().range(), 20..30);
        d.set_selection(5, 5);
        assert!(!d.replace_selection(&clip));
    }

    #[test]
    fn mix_inverted_cancels_identical_audio() {
        let mut d = Document::new(ramp(1000, 100, 0.3), None);
        d.mix("Mix", &ramp(1000, 100, 0.3), MixOptions { at: 0, gain: -1.0, original_gain: 1.0, duck: None, fit_len: None });
        assert!((0..100).all(|i| d.audio().sample(0, i).abs() < 1e-6));
    }

    #[test]
    fn fit_loops_short_and_trims_long_clips() {
        let short = Audio::from_planar(1000, vec![vec![1.0, 2.0, 3.0]]);
        let f = fit_length(&short, 7);
        let got: Vec<f32> = (0..7).map(|i| f.sample(0, i)).collect();
        assert_eq!(got, vec![1.0, 2.0, 3.0, 1.0, 2.0, 3.0, 1.0]);
        assert_eq!(fit_length(&short, 2).len(), 2);
        let mut d = Document::new(ramp(1000, 100, 0.0), None);
        d.mix("Mix", &ramp(1000, 10, 0.1), MixOptions { at: 20, gain: 1.0, original_gain: 1.0, duck: None, fit_len: Some(50) });
        assert_eq!(d.len(), 100);
        assert_eq!(d.selection().range(), 20..70);
        assert!((d.audio().sample(0, 65) - 0.1).abs() < 1e-6);
        assert!(d.audio().sample(0, 75).abs() < 1e-6);
    }

    #[test]
    fn mix_conforms_rate_and_channels() {
        let mut d = Document::new(ramp(2000, 100, 0.0), None);
        let mono_half_rate = Audio::from_planar(1000, vec![vec![0.5; 10]]);
        d.mix("Mix", &mono_half_rate, MixOptions { at: 0, gain: 1.0, original_gain: 1.0, duck: None, fit_len: None });
        assert_eq!(d.selection().len(), 20);
        assert_eq!(d.audio().channels(), 2);
    }

    fn doc(n: usize) -> Document {
        Document::new(Audio::from_planar(1000, vec![(0..n).map(|i| i as f32).collect()]), None)
    }

    #[test]
    fn extend_selection_grows_from_the_cursor_both_ways() {
        let mut d = doc(1000);
        d.select_none();
        d.set_cursor(100);
        d.select_none();
        d.extend_selection(50);
        assert_eq!((d.selection().range(), d.cursor()), (100..150, 150));
        d.extend_selection(50);
        assert_eq!(d.selection().range(), 100..200);
        // Back past the anchor flips to the other side of it.
        d.extend_selection(-150);
        assert_eq!((d.selection().range(), d.cursor()), (50..100, 50));
        // Clamped to the sound.
        d.extend_selection(-500);
        assert_eq!(d.selection().range(), 0..100);
        d.set_cursor(990);
        d.extend_selection(100);
        assert_eq!(d.selection().range(), 990..1000);
    }

    #[test]
    fn extend_from_the_other_edge_keeps_the_far_end() {
        let mut d = doc(1000);
        d.set_selection(200, 400);
        d.set_cursor(200);
        d.extend_selection(-50);
        assert_eq!(d.selection().range(), 150..400);
    }

    #[test]
    fn select_to_edges_halve_double_shift() {
        let mut d = doc(1000);
        d.set_cursor(300);
        d.select_to_edge(true);
        assert_eq!(d.selection().range(), 300..1000);
        d.select_to_edge(false);
        assert_eq!(d.selection().range(), 0..300);

        d.set_selection(100, 300);
        assert!(d.scale_selection(false));
        assert_eq!(d.selection().range(), 100..200);
        assert!(d.scale_selection(true));
        assert_eq!(d.selection().range(), 100..300);
        d.set_selection(800, 950);
        assert!(d.scale_selection(true));
        assert_eq!(d.selection().range(), 800..1000);

        d.set_selection(100, 300);
        assert!(d.shift_selection(true));
        assert_eq!(d.selection().range(), 300..500);
        assert!(d.shift_selection(false));
        assert_eq!(d.selection().range(), 100..300);
        assert!(d.shift_selection(false));
        assert_eq!(d.selection().range(), 0..200);
        d.set_selection(900, 1000);
        assert!(d.shift_selection(true));
        assert_eq!(d.selection().range(), 900..1000);

        d.set_selection(5, 5);
        assert!(!d.scale_selection(true));
        assert!(!d.shift_selection(true));
    }

    #[test]
    fn markers() {
        let mut d = doc(100);
        assert_eq!(d.selection().range(), 0..100);
        d.set_start(30);
        assert_eq!(d.selection().range(), 30..100);
        d.set_end(50);
        assert_eq!(d.selection().range(), 30..50);
        d.set_end(10);
        assert_eq!(d.selection().range(), 0..10);
        d.set_start(60);
        assert_eq!(d.selection().range(), 60..100);
    }

    #[test]
    fn cut_paste_undo_redo() {
        let mut d = doc(100);
        d.set_selection(10, 20);
        let clip = d.cut().unwrap();
        assert_eq!(d.len(), 90);
        d.set_cursor(0);
        d.paste(&clip);
        assert_eq!(d.len(), 100);
        assert_eq!(d.audio().sample(0, 0), 10.0);
        assert_eq!(d.undo().as_deref(), Some("Paste"));
        assert_eq!(d.len(), 90);
        assert_eq!(d.undo().as_deref(), Some("Delete"));
        assert_eq!(d.len(), 100);
        assert_eq!(d.audio().sample(0, 15), 15.0);
        assert_eq!(d.redo().as_deref(), Some("Delete"));
        assert_eq!(d.len(), 90);
    }

    #[test]
    fn mix_paste_extends() {
        let mut d = doc(10);
        let clip = Audio::from_planar(1000, vec![vec![1.0; 5]]);
        d.set_cursor(8);
        d.mix_paste(&clip, 1.0);
        assert_eq!(d.len(), 13);
        assert_eq!(d.audio().sample(0, 8), 9.0);
        assert_eq!(d.audio().sample(0, 12), 1.0);
    }

    /// Left counts 0, 1, 2…; right counts 100, 101, 102…
    fn counting_stereo(n: usize) -> Document {
        let l: Vec<f32> = (0..n).map(|i| i as f32).collect();
        let r: Vec<f32> = (0..n).map(|i| 100.0 + i as f32).collect();
        Document::new(Audio::from_planar(1000, vec![l, r]), None)
    }

    fn chan(d: &Document, c: usize) -> Vec<f32> {
        (0..d.len()).map(|i| d.audio().sample(c, i)).collect()
    }

    fn right_only(d: &mut Document) {
        d.set_channel_mask(ChannelMask::only(1));
        assert!(!d.all_channels());
    }

    #[test]
    fn delete_in_one_channel_pads_it_and_leaves_the_other() {
        let mut d = counting_stereo(10);
        right_only(&mut d);
        d.set_selection(2, 5);
        assert!(d.delete());
        assert_eq!(d.len(), 10);
        assert_eq!(chan(&d, 0), (0..10).map(|i| i as f32).collect::<Vec<_>>());
        assert_eq!(chan(&d, 1), vec![100.0, 101.0, 105.0, 106.0, 107.0, 108.0, 109.0, 0.0, 0.0, 0.0]);
        d.undo();
        assert_eq!(chan(&d, 1)[2], 102.0);
    }

    #[test]
    fn copy_of_one_channel_is_mono_and_pastes_into_one_channel() {
        let mut d = counting_stereo(10);
        d.set_channel_mask(ChannelMask::only(0));
        d.set_selection(0, 2);
        let clip = d.copy().unwrap();
        assert_eq!(clip.channels(), 1);
        assert_eq!(clip.sample(0, 1), 1.0);
        // Paste into the right channel only: it grows there; the left is
        // padded with silence at the end.
        right_only(&mut d);
        d.set_cursor(1);
        d.paste(&clip);
        assert_eq!(d.len(), 12);
        assert_eq!(chan(&d, 1)[..5], [100.0, 0.0, 1.0, 101.0, 102.0]);
        assert_eq!(chan(&d, 0)[..3], [0.0, 1.0, 2.0]);
        assert_eq!(chan(&d, 0)[10..], [0.0, 0.0]);
        assert_eq!(d.selection().range(), 1..3);
    }

    #[test]
    fn same_length_replace_touches_only_the_selected_channel() {
        let mut d = counting_stereo(10);
        right_only(&mut d);
        // An effect's output for 3..6 (both channels; only the right is used).
        let fx = Audio::from_planar(1000, vec![vec![-1.0; 3], vec![-2.0; 3]]);
        d.replace_range("Effect", 3..6, &fx);
        assert_eq!(d.len(), 10);
        assert_eq!(chan(&d, 0)[3], 3.0);
        assert_eq!(chan(&d, 1)[2..7], [102.0, -2.0, -2.0, -2.0, 106.0]);
        // A preview rendered off to the side keeps the left as it is.
        let p = d.keep_unselected(3, &fx);
        assert_eq!((p.sample(0, 0), p.sample(1, 0)), (3.0, -2.0));
    }

    #[test]
    fn mix_silence_and_trim_in_one_channel() {
        let mut d = counting_stereo(10);
        right_only(&mut d);
        let clip = Audio::from_planar(1000, vec![vec![1000.0; 2]]);
        // The original at half volume under the mix, in the right only.
        d.mix("Mix", &clip, MixOptions { at: 0, gain: 1.0, original_gain: 0.5, duck: None, fit_len: None });
        assert_eq!((chan(&d, 0)[0], chan(&d, 1)[0], chan(&d, 1)[1]), (0.0, 1050.0, 1050.5));
        assert_eq!(chan(&d, 1)[2], 102.0, "past the mix the original is untouched");
        d.set_cursor(0);
        d.insert_silence(2);
        assert_eq!(d.len(), 12);
        assert_eq!(chan(&d, 0)[..2], [0.0, 1.0]);
        assert_eq!(chan(&d, 1)[..3], [0.0, 0.0, 1050.0]);
        d.set_selection(4, 6);
        assert!(d.trim());
        assert_eq!(d.len(), 12);
        assert_eq!(chan(&d, 1)[..3], [102.0, 103.0, 0.0]);
        assert_eq!(chan(&d, 0)[..2], [0.0, 1.0]);
    }

    #[test]
    fn ducking_lowers_the_original_only_under_loud_clipboard() {
        // 2 s of steady 0.5 at 1 kHz; the clipboard is silent for 1 s, then
        // 0.2 for 1 s.
        let rate = 1000;
        let mut d = Document::new(ramp(rate, 2000, 0.5), None);
        let mut c = vec![0.0f32; 1000];
        c.extend(std::iter::repeat_n(0.2f32, 1000));
        let clip = Audio::from_planar(rate, vec![c.clone(), c]);
        // Above -20 dB (0.1), duck by 12 dB (×0.25).
        let duck = Duck { threshold: 0.1, depth: 0.25 };
        let (_, mixed) = d.mix_result(&clip, MixOptions { duck: Some(duck), ..MixOptions::default() });
        // Quiet part: the original untouched.
        assert!((mixed.sample(0, 500) - 0.5).abs() < 1e-6);
        // Loud part, once settled: 0.5 × 0.25 + 0.2.
        assert!((mixed.sample(0, 1500) - (0.125 + 0.2)).abs() < 1e-3, "{}", mixed.sample(0, 1500));
        // It goes down smoothly, not in one step.
        let first = mixed.sample(0, 1000) - 0.2;
        assert!(first > 0.4, "{first}");
        // Without ducking nothing changes under the loud part.
        let (_, plain) = d.mix_result(&clip, MixOptions::default());
        assert!((plain.sample(0, 1500) - 0.7).abs() < 1e-6);
        // Only selected channels duck.
        d.set_channel_mask(ChannelMask::only(1));
        let (_, one) = d.mix_result(&clip, MixOptions { duck: Some(duck), ..MixOptions::default() });
        assert!((one.sample(0, 1500) - 0.5).abs() < 1e-6, "left untouched");
        assert!((one.sample(1, 1500) - 0.325).abs() < 1e-3);
    }

    #[test]
    fn ducking_holds_through_short_gaps_then_recovers() {
        let rate = 1000;
        let d = Document::new(ramp(rate, 3000, 0.5), None);
        // Loud, a 50 ms gap, loud again, then 2 s quiet.
        let mut c = vec![0.3f32; 500];
        c.extend(std::iter::repeat_n(0.0f32, 50));
        c.extend(std::iter::repeat_n(0.3f32, 450));
        c.extend(std::iter::repeat_n(0.0f32, 2000));
        let clip = Audio::from_planar(rate, vec![c]);
        let opts = MixOptions { duck: Some(Duck { threshold: 0.1, depth: 0.25 }), ..MixOptions::default() };
        let (_, m) = d.mix_result(&clip, opts);
        // Still ducked inside the short gap.
        assert!(m.sample(0, 540) < 0.2, "{}", m.sample(0, 540));
        // Back up long after the clipboard stops.
        assert!((m.sample(0, 2900) - 0.5).abs() < 0.01, "{}", m.sample(0, 2900));
    }

    #[test]
    fn crossfade_overlaps_the_selection_and_the_clipboard() {
        // Selection: 10 frames of 1.0. Clipboard: 10 frames of 0.5.
        // 4-frame linear crossfade, clipboard after.
        let mut d = Document::new(Audio::from_planar(1000, vec![vec![1.0; 20], vec![1.0; 20]]), None);
        d.set_selection(0, 10);
        let clip = Audio::from_planar(1000, vec![vec![0.5; 10], vec![0.5; 10]]);
        let opts = CrossfadeOptions { frames: 4, clip_after: true, curve: FadeCurve::Linear };
        let (range, out, overlap) = d.crossfade_result(&clip, opts);
        assert_eq!(range, 0..10);
        assert_eq!(out.len(), 16);
        assert_eq!(overlap, 6..10);
        assert_eq!(out.sample(0, 5), 1.0, "before the overlap: the selection");
        assert_eq!(out.sample(0, 6), 1.0, "overlap starts all selection");
        assert!((out.sample(0, 9) - 0.5).abs() < 1e-6, "and ends all clipboard");
        assert_eq!(out.sample(0, 15), 0.5);
        // Applied: replaces the selection, the rest of the sound follows.
        d.crossfade(&clip, opts);
        assert_eq!(d.len(), 26);
        assert_eq!(d.selection().range(), 0..16);
        assert_eq!(d.audio().sample(1, 20), 1.0);
        d.undo();
        assert_eq!(d.len(), 20);
    }

    #[test]
    fn resample_and_playback_rate_keep_times_or_samples() {
        let mut d = counting_stereo(1000).with_loop_points(LoopPoints::new(100, 500));
        d.set_selection(200, 400);
        d.set_cursor(200);
        // Resampled to double the rate: same times, twice the frames.
        let doubled = Audio::from_planar(2000, vec![vec![0.0; 2000], vec![0.0; 2000]]);
        d.resampled(doubled);
        assert_eq!((d.rate(), d.len()), (2000, 2000));
        assert_eq!(d.selection().range(), 400..800);
        assert_eq!(d.cursor(), 400);
        assert_eq!(d.loop_points(), LoopPoints::new(200, 1000));
        d.undo();
        assert_eq!((d.rate(), d.len(), d.selection().range()), (1000, 1000, 200..400));
        // Playback rate: same samples, new rate.
        assert!(d.set_playback_rate(500));
        assert_eq!((d.rate(), d.len()), (500, 1000));
        assert!(!d.set_playback_rate(500), "no change");
        d.undo();
        assert_eq!(d.rate(), 1000);
    }

    /// The edits that build their result a chunk at a time give exactly
    /// what the whole-buffer formulas do, across many chunk and block
    /// boundaries.
    #[test]
    fn chunked_edits_match_whole_buffer_maths() {
        let n = crate::audio::BLOCK_FRAMES + 150_001;
        let wave = |k: f32, len: usize| -> Vec<f32> { (0..len).map(|i| ((i as f32) * k).sin() * 0.5).collect() };
        let (l, r) = (wave(0.011, n), wave(0.017, n));
        let doc = || Document::new(Audio::from_planar(44100, vec![l.clone(), r.clone()]), None);
        let (cl, cr) = (wave(0.023, 200_003), wave(0.029, 200_003));
        let clip = Audio::from_planar(44100, vec![cl.clone(), cr.clone()]);
        let all = |a: &Audio, c: usize| {
            let mut v = vec![0.0; a.len()];
            a.read_channel(c, 0, &mut v);
            v
        };

        // Crossfade, clipboard after, overlap across chunks.
        let mut d = doc();
        d.set_selection(10_000, 300_000);
        let opts = CrossfadeOptions { frames: 140_000, clip_after: true, curve: FadeCurve::EqualPower };
        let (_, out, ov) = d.crossfade_result(&clip, opts);
        let (sel, ovl) = (&l[10_000..300_000], 140_000);
        let mut want: Vec<f32> = sel[..sel.len() - ovl].to_vec();
        for i in 0..ovl {
            let t = i as f32 / (ovl - 1) as f32;
            want.push(sel[sel.len() - ovl + i] * opts.curve.gain_in(1.0 - t) + cl[i] * opts.curve.gain_in(t));
        }
        want.extend_from_slice(&cl[ovl..]);
        assert_eq!(ov, sel.len() - ovl..sel.len());
        assert!(all(&out, 0) == want, "crossfade");

        // Mix with original volume and ducking, running past the end.
        let mut d = doc();
        let duck = Duck { threshold: 0.3, depth: 0.2 };
        let o = MixOptions { at: n - 70_000, gain: -0.8, original_gain: 0.7, duck: Some(duck), fit_len: None };
        let (range, mixed) = d.mix_result(&clip, o);
        assert_eq!(range, n - 70_000..n - 70_000 + 200_003);
        let g = duck_gains(&clip, o.gain, duck, 44100);
        let want: Vec<f32> = (0..200_003)
            .map(|i| {
                let orig = if n - 70_000 + i < n { r[n - 70_000 + i] * (o.original_gain * g[i]) } else { 0.0 };
                orig + cr[i] * o.gain
            })
            .collect();
        assert!(all(&mixed, 1) == want, "mix");

        // Looped to fit.
        let looped = fit_length(&clip.slice(0..70_001), 300_000);
        let want: Vec<f32> = (0..300_000).map(|i| cl[i % 70_001]).collect();
        assert!(all(&looped, 0) == want, "fit");

        // Delete in the right channel only: it closes up and is padded at
        // the end; the left is untouched.
        d = doc();
        d.set_channel_mask(ChannelMask::only(1));
        d.set_selection(5_000, 205_000);
        d.delete();
        assert_eq!(d.len(), n);
        assert!(all(d.audio(), 0) == l, "untouched channel");
        let mut want = r[..5_000].to_vec();
        want.extend_from_slice(&r[205_000..]);
        want.resize(n, 0.0);
        assert!(all(d.audio(), 1) == want, "delete in one channel");
        // Copy of that channel, and pasting it back into the left.
        d.set_selection(100, 180_100);
        let c = d.copy().unwrap();
        assert_eq!(c.channels(), 1);
        assert!(all(&c, 0) == want[100..180_100], "copy one channel");
        d.set_channel_mask(ChannelMask::only(0));
        let conformed = d.conform(&c);
        assert_eq!(conformed.channels(), 2);
        assert!(all(&conformed, 0) == want[100..180_100] && all(&conformed, 1).iter().all(|&x| x == 0.0));
    }

    #[test]
    fn crossfade_before_and_curves() {
        let d = Document::new(Audio::from_planar(1000, vec![vec![1.0; 10]]), None);
        let clip = Audio::from_planar(1000, vec![vec![0.0; 10]]);
        // Clipboard first: it fades out while the sound fades in.
        let opts = CrossfadeOptions { frames: 10, clip_after: false, curve: FadeCurve::EqualPower };
        let (_, out, overlap) = d.crossfade_result(&clip, opts);
        assert_eq!((out.len(), overlap), (10, 0..10));
        assert!(out.sample(0, 0).abs() < 1e-6 && (out.sample(0, 9) - 1.0).abs() < 1e-6);
        // Equal power keeps the level up in the middle.
        assert!((FadeCurve::EqualPower.gain_in(0.5) - 0.7071).abs() < 1e-3);
        assert_eq!(FadeCurve::None.gain_in(0.0), 1.0);
        assert_eq!(FadeCurve::Logarithmic.gain_in(0.0), 0.0);
        // A crossfade longer than either part is shortened to fit.
        let long = CrossfadeOptions { frames: 1000, clip_after: true, curve: FadeCurve::Linear };
        assert_eq!(d.crossfade_result(&clip, long).1.len(), 10);
    }

    #[test]
    fn applying_to_a_selection_puts_the_cursor_at_its_start() {
        let mut d = counting_stereo(100);
        d.set_cursor(90);
        d.set_selection(20, 40);
        // An effect that makes it longer: the selection follows the result
        // and the cursor goes to its start.
        let fx = Audio::from_planar(1000, vec![vec![0.0; 30], vec![0.0; 30]]);
        d.replace_range("Effect", 20..40, &fx);
        assert_eq!(d.selection().range(), 20..50);
        assert_eq!(d.cursor(), 20);
    }

    #[test]
    fn loop_points_follow_edits_and_undo() {
        let lp = |s, e| LoopPoints::new(s, e);
        let mut d = counting_stereo(100).with_loop_points(lp(40, 60));
        assert_eq!(d.loop_points(), lp(40, 60));
        // Deleting before the loop moves it back.
        d.set_selection(10, 20);
        d.delete();
        assert_eq!(d.loop_points(), lp(30, 50));
        // Pasting before it moves it on.
        let clip = Audio::from_planar(1000, vec![vec![0.0; 5], vec![0.0; 5]]);
        d.set_cursor(0);
        d.paste(&clip);
        assert_eq!(d.loop_points(), lp(35, 55));
        // Deleting into the loop's start pulls the start in.
        d.set_selection(30, 40);
        d.delete();
        assert_eq!(d.loop_points(), lp(30, 45));
        // Undo puts each step back.
        d.undo();
        assert_eq!(d.loop_points(), lp(35, 55));
        // Trimming to a selection inside it keeps the part that's left.
        d.set_selection(45, 80);
        d.trim();
        assert_eq!(d.loop_points(), lp(0, 10));
        // Setting and removing are undoable edits.
        assert!(d.set_loop_points("Set loop", lp(2, 8)));
        assert!(d.set_loop_points("Remove loop", None));
        assert_eq!(d.loop_points(), None);
        d.undo();
        assert_eq!(d.loop_points(), lp(2, 8));
        // A loop past the end is refused.
        assert!(!d.set_loop_points("Set loop", lp(0, 10_000)));
    }

    #[test]
    fn all_channels_behave_as_before() {
        let mut d = counting_stereo(10);
        d.cycle_channels(true);
        d.cycle_channels(true);
        d.cycle_channels(true);
        assert!(d.all_channels());
        d.set_selection(2, 5);
        d.delete();
        assert_eq!(d.len(), 7);
        d.set_selection(0, 2);
        assert_eq!(d.copy().unwrap().channels(), 2);
    }
}
