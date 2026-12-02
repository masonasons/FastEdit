//! The open sounds, in Window-menu order. Pure logic (no wx), so it's unit
//! tested here.
//!
//! The current sound is lent out to the app while it's current (`App.doc`
//! and its selection memories), so the many existing uses of `App.doc` keep
//! working; its slot here stays empty until another sound is switched to.
//! Every operation that changes the current sound takes the app's slot
//! (`cur`) and parks or unparks sounds through it.

use std::collections::HashMap;

/// What the list needs to name a sound.
pub trait Titled {
    fn title(&self) -> String;
    fn modified(&self) -> bool;
}

/// Most sounds the Window menu lists (its reserved id range).
pub const MENU_MAX: usize = 100;

#[derive(Debug)]
pub struct DocList<T> {
    /// Every open sound; the current one's slot is `None` (it's lent out).
    slots: Vec<Option<T>>,
    current: Option<usize>,
}

impl<T> Default for DocList<T> {
    fn default() -> Self {
        Self { slots: Vec::new(), current: None }
    }
}

impl<T> DocList<T> {
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Index of the current sound, if any is open.
    pub fn current(&self) -> Option<usize> {
        self.current
    }

    /// Put the current sound (held in `cur`) back into its slot.
    fn park(&mut self, cur: &mut Option<T>) {
        if let Some(i) = self.current {
            self.slots[i] = cur.take();
        }
    }

    /// Add `doc` after the open sounds and make it current.
    pub fn add(&mut self, cur: &mut Option<T>, doc: T) {
        self.park(cur);
        self.slots.push(None);
        self.current = Some(self.slots.len() - 1);
        *cur = Some(doc);
    }

    /// Make sound `i` current. False if there's no such sound.
    pub fn switch_to(&mut self, cur: &mut Option<T>, i: usize) -> bool {
        if i >= self.slots.len() {
            return false;
        }
        if self.current != Some(i) {
            self.park(cur);
            *cur = self.slots[i].take();
            self.current = Some(i);
        }
        true
    }

    /// The sound after (or before) the current one, wrapping around.
    pub fn step(&self, forward: bool) -> Option<usize> {
        let (c, n) = (self.current?, self.slots.len());
        Some(if forward { (c + 1) % n } else { (c + n - 1) % n })
    }

    /// Close the current sound and return it. The one after it becomes
    /// current (or the one before, if it was last); none when it was the
    /// only one.
    pub fn close_current(&mut self, cur: &mut Option<T>) -> Option<T> {
        let i = self.current?;
        self.slots.remove(i);
        let closed = cur.take();
        if self.slots.is_empty() {
            self.current = None;
        } else {
            let j = i.min(self.slots.len() - 1);
            *cur = self.slots[j].take();
            self.current = Some(j);
        }
        closed
    }

    /// The sounds that aren't current.
    pub fn parked_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.slots.iter_mut().flatten()
    }
}

impl<T: Titled> DocList<T> {
    /// (title, modified) for every sound in order; `current` describes the
    /// lent-out current sound.
    pub fn entries(&self, current: Option<(String, bool)>) -> Vec<(String, bool)> {
        self.slots
            .iter()
            .map(|s| match s {
                Some(d) => (d.title(), d.modified()),
                None => current.clone().unwrap_or_else(|| ("Untitled".into(), false)),
            })
            .collect()
    }
}

/// Names that tell sounds apart: the second "take.wav" open is
/// "take.wav (2)", the third "take.wav (3)", and so on, in list order.
pub fn display_names(titles: &[String]) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    titles
        .iter()
        .map(|t| {
            let n = seen.entry(t.to_lowercase()).or_insert(0);
            *n += 1;
            if *n == 1 { t.clone() } else { format!("{t} ({n})") }
        })
        .collect()
}

/// The Window menu's item for sound `i` (0-based): "&1 tone.wav", with " *"
/// when modified. Sounds past the ninth have no mnemonic (the tenth uses 0).
pub fn menu_label(i: usize, name: &str, modified: bool) -> String {
    let n = i + 1;
    let number = match n {
        1..=9 => format!("&{n}"),
        10 => "1&0".to_string(),
        _ => n.to_string(),
    };
    let name = name.replace('&', "&&");
    format!("{number} {name}{}", if modified { " *" } else { "" })
}

/// What switching speaks: "tone.wav, 2 of 3".
pub fn position_text(name: &str, i: usize, count: usize) -> String {
    format!("{name}, {} of {count}", i + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq)]
    struct S(&'static str, bool);
    impl Titled for S {
        fn title(&self) -> String {
            self.0.to_string()
        }
        fn modified(&self) -> bool {
            self.1
        }
    }

    /// A list of `names`, the last one current (as after opening them).
    fn list(names: &[&'static str]) -> (DocList<S>, Option<S>) {
        let (mut l, mut cur) = (DocList::default(), None);
        for n in names {
            l.add(&mut cur, S(n, false));
        }
        (l, cur)
    }

    fn titles(l: &DocList<S>, cur: &Option<S>) -> Vec<String> {
        l.entries(cur.as_ref().map(|c| (c.title(), c.modified()))).into_iter().map(|e| e.0).collect()
    }

    #[test]
    fn adding_makes_the_new_sound_current_and_keeps_the_others() {
        let (l, cur) = list(&["a", "b", "c"]);
        assert_eq!(l.len(), 3);
        assert_eq!(l.current(), Some(2));
        assert_eq!(cur, Some(S("c", false)));
        assert_eq!(titles(&l, &cur), ["a", "b", "c"]);
    }

    #[test]
    fn switching_keeps_order_and_each_sounds_state() {
        let (mut l, mut cur) = list(&["a", "b", "c"]);
        // Edit c, then switch away and back: the edit stays with c.
        cur.as_mut().unwrap().1 = true;
        assert!(l.switch_to(&mut cur, 0));
        assert_eq!(cur, Some(S("a", false)));
        assert_eq!(titles(&l, &cur), ["a", "b", "c"]);
        assert!(l.switch_to(&mut cur, 2));
        assert_eq!(cur, Some(S("c", true)));
        // Switching to the current one changes nothing.
        assert!(l.switch_to(&mut cur, 2));
        assert_eq!(cur, Some(S("c", true)));
        assert!(!l.switch_to(&mut cur, 3));
        assert_eq!(l.current(), Some(2));
    }

    #[test]
    fn next_and_previous_wrap_around() {
        let (mut l, mut cur) = list(&["a", "b", "c"]);
        assert_eq!(l.step(true), Some(0));
        assert_eq!(l.step(false), Some(1));
        l.switch_to(&mut cur, 0);
        assert_eq!(l.step(false), Some(2));
        assert_eq!(l.step(true), Some(1));
        let (one, _) = list(&["only"]);
        assert_eq!(one.step(true), Some(0));
        assert_eq!(one.step(false), Some(0));
        let empty: DocList<S> = DocList::default();
        assert_eq!(empty.step(true), None);
    }

    #[test]
    fn closing_the_first_middle_and_last() {
        // First: the next one takes its place.
        let (mut l, mut cur) = list(&["a", "b", "c"]);
        l.switch_to(&mut cur, 0);
        assert_eq!(l.close_current(&mut cur), Some(S("a", false)));
        assert_eq!((l.current(), cur.clone()), (Some(0), Some(S("b", false))));
        assert_eq!(titles(&l, &cur), ["b", "c"]);

        // Middle: the one after it.
        let (mut l, mut cur) = list(&["a", "b", "c"]);
        l.switch_to(&mut cur, 1);
        assert_eq!(l.close_current(&mut cur), Some(S("b", false)));
        assert_eq!((l.current(), cur.clone()), (Some(1), Some(S("c", false))));
        assert_eq!(titles(&l, &cur), ["a", "c"]);

        // Last: the one before it.
        let (mut l, mut cur) = list(&["a", "b", "c"]);
        assert_eq!(l.close_current(&mut cur), Some(S("c", false)));
        assert_eq!((l.current(), cur.clone()), (Some(1), Some(S("b", false))));
        assert_eq!(titles(&l, &cur), ["a", "b"]);
    }

    #[test]
    fn closing_the_only_sound_leaves_none() {
        let (mut l, mut cur) = list(&["a"]);
        assert_eq!(l.close_current(&mut cur), Some(S("a", false)));
        assert!(l.is_empty());
        assert_eq!((l.current(), cur.clone()), (None, None));
        assert_eq!(l.close_current(&mut cur), None);
        // And a new one can be added afterwards.
        l.add(&mut cur, S("b", false));
        assert_eq!((l.current(), cur), (Some(0), Some(S("b", false))));
    }

    #[test]
    fn closing_everything_one_by_one() {
        let (mut l, mut cur) = list(&["a", "b", "c", "d"]);
        let mut closed = Vec::new();
        while !l.is_empty() {
            l.switch_to(&mut cur, 0);
            closed.push(l.close_current(&mut cur).unwrap().0);
        }
        assert_eq!(closed, ["a", "b", "c", "d"]);
        assert_eq!(cur, None);
    }

    #[test]
    fn parked_sounds_can_be_reached() {
        let (mut l, _cur) = list(&["a", "b", "c"]);
        for s in l.parked_mut() {
            s.1 = true;
        }
        let modified: Vec<bool> = l.entries(Some(("c".into(), false))).into_iter().map(|e| e.1).collect();
        assert_eq!(modified, [true, true, false]);
    }

    #[test]
    fn duplicate_names_are_told_apart() {
        let t = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            display_names(&t(&["take.wav", "song.mp3", "take.wav", "Untitled", "take.wav", "Untitled"])),
            t(&["take.wav", "song.mp3", "take.wav (2)", "Untitled", "take.wav (3)", "Untitled (2)"])
        );
        // Windows file names don't care about case.
        assert_eq!(display_names(&t(&["Take.wav", "take.wav"])), t(&["Take.wav", "take.wav (2)"]));
        assert!(display_names(&[]).is_empty());
    }

    #[test]
    fn menu_labels_number_the_sounds_and_mark_changes() {
        assert_eq!(menu_label(0, "tone.wav", false), "&1 tone.wav");
        assert_eq!(menu_label(1, "song.mp3", true), "&2 song.mp3 *");
        assert_eq!(menu_label(8, "x.wav", false), "&9 x.wav");
        assert_eq!(menu_label(9, "x.wav", false), "1&0 x.wav");
        assert_eq!(menu_label(10, "x.wav", false), "11 x.wav");
        // An ampersand in a file name is shown, not taken as a mnemonic.
        assert_eq!(menu_label(0, "rock & roll.wav", false), "&1 rock && roll.wav");
    }

    #[test]
    fn position_is_spoken_one_based() {
        assert_eq!(position_text("tone.wav", 1, 3), "tone.wav, 2 of 3");
        assert_eq!(position_text("only.wav", 0, 1), "only.wav, 1 of 1");
    }
}
