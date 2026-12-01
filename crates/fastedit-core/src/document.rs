//! An open sound: audio, markers, cursor, undo history.

use std::ops::Range;
use std::path::PathBuf;

use crate::audio::Audio;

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
        }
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
        Snapshot { label: label.into(), audio: self.audio.clone(), sel: self.sel, cursor: self.cursor }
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
        self.modified = true;
    }

    // ---- edits ------------------------------------------------------------

    /// Replace the whole audio (e.g. after a format conversion).
    pub fn replace_audio(&mut self, label: &str, audio: Audio) {
        self.checkpoint(label);
        self.audio = audio;
        self.select_all();
        self.cursor = self.cursor.min(self.len());
    }

    /// Replace `range` with processed audio of possibly different length.
    /// The selection is set to the new material.
    pub fn replace_range(&mut self, label: &str, range: Range<usize>, with: &Audio) {
        self.checkpoint(label);
        self.audio.splice(range.clone(), with);
        self.sel = Selection { start: range.start, end: range.start + with.len() };
        self.cursor = self.cursor.min(self.len());
    }

    pub fn copy(&self) -> Option<Audio> {
        (!self.sel.is_empty()).then(|| self.audio.slice(self.sel.range()))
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
        self.audio.delete(self.sel.range());
        self.sel = Selection { start, end: start };
        self.cursor = start;
        true
    }

    /// Keep only the selection.
    pub fn trim(&mut self) -> bool {
        if self.sel.is_empty() {
            return false;
        }
        self.checkpoint("Trim");
        self.audio.crop(self.sel.range());
        self.select_all();
        self.cursor = 0;
        true
    }

    /// Insert at the cursor, converting rate and channel layout as needed.
    /// The pasted material becomes the selection.
    pub fn paste(&mut self, clip: &Audio) {
        let clip = self.conform(clip);
        self.checkpoint("Paste");
        let at = self.cursor;
        self.audio.insert(at, &clip);
        self.sel = Selection { start: at, end: at + clip.len() };
    }

    /// Insert the clipboard at `at` (GoldWave's Paste at Beginning / End /
    /// Finish); the pasted audio becomes the selection.
    pub fn paste_at(&mut self, label: &str, at: usize, clip: &Audio) {
        let clip = self.conform(clip);
        let at = at.min(self.len());
        self.checkpoint(label);
        self.audio.insert(at, &clip);
        self.sel = Selection { start: at, end: at + clip.len() };
    }

    /// Overwrite audio from `at` with the clipboard (same length as the
    /// clipboard; the sound grows if it runs past the end).
    pub fn overwrite(&mut self, at: usize, clip: &Audio) {
        let clip = self.conform(clip);
        let at = at.min(self.len());
        let end = (at + clip.len()).min(self.len());
        self.checkpoint("Overwrite");
        self.audio.splice(at..end, &clip);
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
        self.audio.splice(self.sel.range(), &clip);
        self.sel = Selection { start, end: start + clip.len() };
        true
    }

    /// Mix into the existing audio starting at the cursor, at full volume.
    pub fn mix_paste(&mut self, clip: &Audio, gain: f32) {
        let at = self.cursor;
        self.mix("Mix", clip, MixOptions { at, gain, fit_len: None });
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
        let inside = end.min(self.len());
        let mut mixed: Vec<Vec<f32>> = vec![Vec::with_capacity(clip.len()); self.channels()];
        self.audio.for_each_chunk(at..inside, |_, c| {
            for (dst, src) in mixed.iter_mut().zip(c) {
                dst.extend_from_slice(src);
            }
        });
        // Past the end of the sound the mix lands on silence.
        for m in mixed.iter_mut() {
            m.resize(clip.len(), 0.0);
        }
        clip.for_each_chunk(0..clip.len(), |off, c| {
            for (dst, src) in mixed.iter_mut().zip(c) {
                for (d, s) in dst[off..off + src.len()].iter_mut().zip(src.iter()) {
                    *d += s * opts.gain;
                }
            }
        });
        (at..end, Audio::from_planar(self.rate(), mixed))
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
        self.audio.insert(at, &s);
        self.sel = Selection { start: at, end: at + frames };
    }

    /// `clip` converted to this document's channel count and sample rate.
    pub fn conform(&self, clip: &Audio) -> Audio {
        let mut c = clip.with_channels(self.channels());
        if c.rate() != self.rate() {
            c = c.resampled(self.rate());
        }
        c
    }
}

/// How to mix the clipboard in (Edit > Mix).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MixOptions {
    /// Frame where the mix begins.
    pub at: usize,
    /// Linear gain for the clipboard; negative inverts it.
    pub gain: f32,
    /// Trim or loop the clipboard to exactly this many frames.
    pub fit_len: Option<usize>,
}

/// `clip` trimmed, or looped end to end, to exactly `n` frames.
fn fit_length(clip: &Audio, n: usize) -> Audio {
    if clip.is_empty() || n == 0 {
        return Audio::silence(clip.rate(), clip.channels(), n);
    }
    if clip.len() >= n {
        return clip.slice(0..n);
    }
    let mut chans: Vec<Vec<f32>> = vec![Vec::with_capacity(n); clip.channels()];
    while chans[0].len() < n {
        let take = (n - chans[0].len()).min(clip.len());
        clip.for_each_chunk(0..take, |_, c| {
            for (dst, src) in chans.iter_mut().zip(c) {
                dst.extend_from_slice(src);
            }
        });
    }
    Audio::from_planar(clip.rate(), chans)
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
        d.mix("Mix", &clip, MixOptions { at: 80, gain: 0.5, fit_len: None });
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
        d.mix("Mix", &ramp(1000, 100, 0.3), MixOptions { at: 0, gain: -1.0, fit_len: None });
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
        d.mix("Mix", &ramp(1000, 10, 0.1), MixOptions { at: 20, gain: 1.0, fit_len: Some(50) });
        assert_eq!(d.len(), 100);
        assert_eq!(d.selection().range(), 20..70);
        assert!((d.audio().sample(0, 65) - 0.1).abs() < 1e-6);
        assert!(d.audio().sample(0, 75).abs() < 1e-6);
    }

    #[test]
    fn mix_conforms_rate_and_channels() {
        let mut d = Document::new(ramp(2000, 100, 0.0), None);
        let mono_half_rate = Audio::from_planar(1000, vec![vec![0.5; 10]]);
        d.mix("Mix", &mono_half_rate, MixOptions { at: 0, gain: 1.0, fit_len: None });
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
}
