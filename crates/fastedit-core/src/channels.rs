//! Which channels edits, effects and (optionally) playback act on.
//!
//! Sound Forge's Tab / Shift+Tab steps the selection through the channels
//! (all, then each one alone, then all again); GoldWave's Channel Selector
//! picks any set. Unselected channels are left exactly as they were.

/// A set of channel indices (up to 64). Always read through
/// [`ChannelMask::normalized`] for a given channel count: bits past the
/// sound's channels are ignored, and an empty set means every channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelMask(pub u64);

impl Default for ChannelMask {
    fn default() -> Self {
        Self::ALL
    }
}

impl ChannelMask {
    pub const ALL: ChannelMask = ChannelMask(u64::MAX);

    fn full(n: usize) -> u64 {
        if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }
    }

    pub fn only(ch: usize) -> Self {
        ChannelMask(if ch < 64 { 1 << ch } else { 0 })
    }

    /// From a list of selected flags, one per channel.
    pub fn from_flags(flags: &[bool]) -> Self {
        ChannelMask(flags.iter().take(64).enumerate().filter(|(_, f)| **f).fold(0, |m, (i, _)| m | (1 << i)))
    }

    /// This mask for a sound with `n` channels.
    pub fn normalized(self, n: usize) -> Self {
        let m = self.0 & Self::full(n);
        if m == 0 { ChannelMask(Self::full(n)) } else { ChannelMask(m) }
    }

    pub fn contains(self, ch: usize) -> bool {
        ch < 64 && self.0 & (1 << ch) != 0
    }

    /// Every one of `n` channels is selected.
    pub fn is_all(self, n: usize) -> bool {
        self.normalized(n).0 == Self::full(n)
    }

    /// The selected channel indices, for a sound with `n` channels.
    pub fn indices(self, n: usize) -> Vec<usize> {
        let m = self.normalized(n);
        (0..n.min(64)).filter(|&c| m.contains(c)).collect()
    }

    /// Sound Forge's Tab: all → first → second → … → last → all.
    /// Shift+Tab goes the other way. From a set of several (but not all),
    /// it goes back to all.
    pub fn cycle(self, n: usize, forward: bool) -> Self {
        if n <= 1 {
            return ChannelMask(Self::full(n));
        }
        let m = self.normalized(n);
        let sel = m.indices(n);
        match (sel.len(), forward) {
            (k, true) if k == n => Self::only(0),
            (k, false) if k == n => Self::only(n - 1),
            (1, true) if sel[0] + 1 < n => Self::only(sel[0] + 1),
            (1, false) if sel[0] > 0 => Self::only(sel[0] - 1),
            _ => ChannelMask(Self::full(n)),
        }
    }

    /// Spoken name: "Left", "Right", "Both channels", "Channel 3",
    /// "Channels 1 and 3", "All channels".
    pub fn describe(self, n: usize) -> String {
        if n <= 1 {
            return "Mono".into();
        }
        let sel = self.indices(n);
        if sel.len() == n {
            return if n == 2 { "Both channels".into() } else { "All channels".into() };
        }
        if sel.len() == 1 {
            return channel_name(sel[0], n);
        }
        let names: Vec<String> = sel.iter().map(|c| (c + 1).to_string()).collect();
        let (last, rest) = names.split_last().unwrap();
        format!("Channels {} and {last}", rest.join(", "))
    }
}

/// "Left" / "Right" in a stereo sound, otherwise "Channel 3".
pub fn channel_name(ch: usize, n: usize) -> String {
    match (n, ch) {
        (2, 0) => "Left".into(),
        (2, 1) => "Right".into(),
        _ => format!("Channel {}", ch + 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_tab_cycles_both_left_right() {
        let m = ChannelMask::ALL;
        let l = m.cycle(2, true);
        assert_eq!(l.describe(2), "Left");
        let r = l.cycle(2, true);
        assert_eq!(r.describe(2), "Right");
        let b = r.cycle(2, true);
        assert_eq!(b.describe(2), "Both channels");
        assert!(b.is_all(2));
        // Shift+Tab: the other way.
        assert_eq!(m.cycle(2, false).describe(2), "Right");
        assert_eq!(r.cycle(2, false).describe(2), "Left");
        assert!(l.cycle(2, false).is_all(2));
    }

    #[test]
    fn multichannel_cycle_and_names() {
        let mut m = ChannelMask::ALL;
        let mut seen = Vec::new();
        for _ in 0..7 {
            m = m.cycle(6, true);
            seen.push(m.describe(6));
        }
        assert_eq!(seen, ["Channel 1", "Channel 2", "Channel 3", "Channel 4", "Channel 5", "Channel 6", "All channels"]);
        let some = ChannelMask::from_flags(&[true, false, true, true]);
        assert_eq!(some.describe(4), "Channels 1, 3 and 4");
        // Several (not all) → Tab goes back to all.
        assert!(some.cycle(4, true).is_all(4));
    }

    #[test]
    fn mono_and_normalizing() {
        assert_eq!(ChannelMask::ALL.cycle(1, true).describe(1), "Mono");
        // Bits past the channel count are ignored; nothing left means all.
        assert!(ChannelMask::only(5).normalized(2).is_all(2));
        assert_eq!(ChannelMask::only(1).indices(2), vec![1]);
        assert!(ChannelMask::from_flags(&[false, false]).is_all(2));
    }
}
