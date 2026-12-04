//! Time formatting and parsing, tuned for speech output.

/// How positions are spoken/displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimeFormat {
    /// `1:23.456` (hours shown only when needed).
    #[default]
    Clock,
    /// `83.456 s`
    Seconds,
    /// Raw sample frame index.
    Samples,
    /// Samples while the zoom step is in samples, otherwise `Clock`
    /// (resolve with [`TimeFormat::for_step`] before formatting).
    FollowZoom,
}

impl TimeFormat {
    /// The format to use while moving by `step`: `FollowZoom` becomes
    /// samples for sample steps and clock time otherwise.
    pub fn for_step(self, step: Step) -> TimeFormat {
        match (self, step) {
            (TimeFormat::FollowZoom, Step::Samples(_)) => TimeFormat::Samples,
            (TimeFormat::FollowZoom, Step::Millis(_)) => TimeFormat::Clock,
            (f, _) => f,
        }
    }
}

/// Format a frame position.
pub fn format_frames(frames: usize, rate: u32, fmt: TimeFormat) -> String {
    match fmt {
        TimeFormat::Samples => format!("{frames} samples"),
        TimeFormat::Seconds => format!("{:.3} s", frames as f64 / rate as f64),
        TimeFormat::Clock | TimeFormat::FollowZoom => format_clock(frames as f64 / rate as f64),
    }
}

#[cfg(test)]
mod follow_zoom_tests {
    use super::*;

    #[test]
    fn follow_zoom_speaks_samples_only_at_sample_steps() {
        let f = TimeFormat::FollowZoom;
        assert_eq!(f.for_step(Step::Samples(10)), TimeFormat::Samples);
        assert_eq!(f.for_step(Step::Millis(100)), TimeFormat::Clock);
        assert_eq!(TimeFormat::Seconds.for_step(Step::Samples(1)), TimeFormat::Seconds);
        assert_eq!(format_frames(441, 44100, f.for_step(Step::Samples(10))), "441 samples");
    }
}

/// `h:mm:ss.mmm` / `m:ss.mmm`.
pub fn format_clock(secs: f64) -> String {
    let total_ms = (secs * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let s = (total_ms / 1000) % 60;
    let m = (total_ms / 60_000) % 60;
    let h = total_ms / 3_600_000;
    if h > 0 { format!("{h}:{m:02}:{s:02}.{ms:03}") } else { format!("{m}:{s:02}.{ms:03}") }
}

/// Human description of a duration used as a seek step ("100 milliseconds").
pub fn describe_step(step: Step) -> String {
    match step {
        Step::Samples(1) => "1 sample".into(),
        Step::Samples(n) => format!("{n} samples"),
        Step::Millis(ms) if ms < 1000 => format!("{ms} milliseconds"),
        Step::Millis(ms) if ms % 60_000 == 0 => {
            let m = ms / 60_000;
            if m == 1 { "1 minute".into() } else { format!("{m} minutes") }
        }
        Step::Millis(ms) => {
            let s = ms as f64 / 1000.0;
            if s == 1.0 { "1 second".into() } else { format!("{} seconds", trim_float(s)) }
        }
    }
}

fn trim_float(v: f64) -> String {
    let s = format!("{v:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// A seek/zoom step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Samples(u32),
    Millis(u32),
}

impl Step {
    pub fn frames(self, rate: u32) -> usize {
        match self {
            Step::Samples(n) => n as usize,
            Step::Millis(ms) => ((ms as u64 * rate as u64) / 1000).max(1) as usize,
        }
    }
}

/// Zoom levels from finest to coarsest. Up arrow moves toward index 0.
pub const ZOOM_LEVELS: &[Step] = &[
    Step::Samples(1),
    Step::Samples(10),
    Step::Samples(100),
    Step::Millis(1),
    Step::Millis(5),
    Step::Millis(10),
    Step::Millis(50),
    Step::Millis(100),
    Step::Millis(250),
    Step::Millis(500),
    Step::Millis(1000),
    Step::Millis(2000),
    Step::Millis(5000),
    Step::Millis(10_000),
    Step::Millis(30_000),
    Step::Millis(60_000),
    Step::Millis(300_000),
    Step::Millis(600_000),
];

/// Index of the 1-second level, the default zoom.
pub const DEFAULT_ZOOM: usize = 10;

/// A short key for a zoom step, for command ids: "1smp", "100ms".
pub fn step_key(step: Step) -> String {
    match step {
        Step::Samples(n) => format!("{n}smp"),
        Step::Millis(ms) => format!("{ms}ms"),
    }
}

/// The zoom level next to `step` (which may be a custom step, not one of
/// the levels) at `rate`: the coarsest level finer than it, or the finest
/// level coarser than it. Stays at the end of the list.
pub fn level_beside(step: Step, rate: u32, finer: bool) -> usize {
    let size = |s: Step| match s {
        // Compare in fractions of a frame so sample and time steps line
        // up even where a time step rounds to the same frame count.
        Step::Samples(n) => n as f64,
        Step::Millis(ms) => ms as f64 * rate as f64 / 1000.0,
    };
    let at = size(step);
    if finer {
        ZOOM_LEVELS.iter().rposition(|l| size(*l) < at - 1e-9).unwrap_or(0)
    } else {
        ZOOM_LEVELS.iter().position(|l| size(*l) > at + 1e-9).unwrap_or(ZOOM_LEVELS.len() - 1)
    }
}

#[cfg(test)]
mod zoom_tests {
    use super::*;

    #[test]
    fn levels_beside_a_custom_step() {
        // 75 ms sits between 50 ms (index 6) and 100 ms (index 7).
        assert_eq!(level_beside(Step::Millis(75), 44100, true), 6);
        assert_eq!(level_beside(Step::Millis(75), 44100, false), 7);
        // A level itself: its neighbours.
        assert_eq!(level_beside(Step::Millis(100), 44100, true), 6);
        assert_eq!(level_beside(Step::Millis(100), 44100, false), 8);
        // 300 samples at 44.1 kHz (6.8 ms): between 5 ms and 10 ms.
        assert_eq!(level_beside(Step::Samples(300), 44100, true), 4);
        assert_eq!(level_beside(Step::Samples(300), 44100, false), 5);
        // Past the ends.
        assert_eq!(level_beside(Step::Samples(1), 44100, true), 0);
        assert_eq!(level_beside(Step::Millis(3_600_000), 44100, false), ZOOM_LEVELS.len() - 1);
        assert_eq!(step_key(Step::Millis(250)), "250ms");
        assert_eq!(step_key(Step::Samples(10)), "10smp");
    }
}

/// Parse a user-typed time. Accepts `h:mm:ss.fff`, `m:ss.fff`, `ss.fff`,
/// a number with an `s`/`ms` suffix, or a sample count with `smp` suffix.
pub fn parse_time(text: &str, rate: u32) -> Option<usize> {
    let t = text.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    let to_frames = |secs: f64| (secs >= 0.0).then(|| (secs * rate as f64).round() as usize);
    if let Some(n) = t.strip_suffix("smp").or_else(|| t.strip_suffix("samples")) {
        return n.trim().parse::<usize>().ok();
    }
    if let Some(n) = t.strip_suffix("ms") {
        return n.trim().parse::<f64>().ok().and_then(|ms| to_frames(ms / 1000.0));
    }
    if let Some(n) = t.strip_suffix('s') {
        return n.trim().parse::<f64>().ok().and_then(to_frames);
    }
    let parts: Vec<&str> = t.split(':').collect();
    if parts.len() > 3 {
        return None;
    }
    let mut secs = 0.0;
    for p in &parts {
        secs = secs * 60.0 + p.trim().parse::<f64>().ok()?;
    }
    to_frames(secs)
}

/// Convert a linear gain to dBFS text.
pub fn db_text(linear: f32) -> String {
    if linear <= 0.0 {
        "minus infinity dB".into()
    } else {
        format!("{:.1} dB", 20.0 * linear.log10())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock() {
        assert_eq!(format_clock(83.4567), "1:23.457");
        assert_eq!(format_clock(3725.0), "1:02:05.000");
        assert_eq!(format_clock(0.0), "0:00.000");
    }

    #[test]
    fn parsing() {
        assert_eq!(parse_time("1:00", 1000), Some(60_000));
        assert_eq!(parse_time("1.5", 1000), Some(1500));
        assert_eq!(parse_time("250ms", 1000), Some(250));
        assert_eq!(parse_time("2 s", 1000), Some(2000));
        assert_eq!(parse_time("1:02:03.5", 10), Some(37235));
        assert_eq!(parse_time("44smp", 10), Some(44));
        assert_eq!(parse_time("abc", 10), None);
        assert_eq!(parse_time("-1", 10), None);
    }

    #[test]
    fn steps() {
        assert_eq!(describe_step(Step::Millis(100)), "100 milliseconds");
        assert_eq!(describe_step(Step::Millis(1000)), "1 second");
        assert_eq!(describe_step(Step::Millis(2500)), "2.5 seconds");
        assert_eq!(describe_step(Step::Millis(300_000)), "5 minutes");
        assert_eq!(Step::Millis(10).frames(44100), 441);
    }
}
