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

    /// Mix into the existing audio starting at the cursor.
    pub fn mix_paste(&mut self, clip: &Audio, gain: f32) {
        let clip = self.conform(clip);
        let at = self.cursor;
        let end = at + clip.len();
        self.checkpoint("Mix");
        if end > self.len() {
            let pad = Audio::silence(self.rate(), self.channels(), end - self.len());
            let len = self.len();
            self.audio.insert(len, &pad);
        }
        let mut mixed: Vec<Vec<f32>> = vec![Vec::with_capacity(clip.len()); self.channels()];
        self.audio.for_each_chunk(at..end, |_, c| {
            for (dst, src) in mixed.iter_mut().zip(c) {
                dst.extend_from_slice(src);
            }
        });
        clip.for_each_chunk(0..clip.len(), |off, c| {
            for (dst, src) in mixed.iter_mut().zip(c) {
                for (d, s) in dst[off..off + src.len()].iter_mut().zip(src.iter()) {
                    *d += s * gain;
                }
            }
        });
        let mixed = Audio::from_planar(self.rate(), mixed);
        self.audio.splice(at..end, &mixed);
        self.sel = Selection { start: at, end };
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

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(n: usize) -> Document {
        Document::new(Audio::from_planar(1000, vec![(0..n).map(|i| i as f32).collect()]), None)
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
