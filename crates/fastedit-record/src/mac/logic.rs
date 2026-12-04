//! The macOS backend's plain logic: OS version checks, which application a
//! process belongs to, names, Core Audio status codes, channel mapping and
//! a realtime-safe resampler.
//!
//! Nothing here touches macOS: `tests/mac_logic.rs` includes this file, so
//! its tests run on every OS (the backend itself only builds on macOS).

// ---------------------------------------------------------------- OS version

/// "14.2.1" (`kern.osproductversion`) as (14, 2, 1); missing parts are 0.
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    let mut next = || parts.next().map_or(Some(0), |p| p.parse().ok());
    let minor = next()?;
    let patch = next()?;
    Some((major, minor, patch))
}

/// Core Audio process taps (`AudioHardwareCreateProcessTap`,
/// `CATapDescription`) arrived in macOS 14.2.
pub fn taps_supported(version: (u32, u32, u32)) -> bool {
    version >= (14, 2, 0)
}

pub const TAPS_NEED: &str = "Recording system audio or applications needs macOS 14.2 or later.";

// ------------------------------------------------------------ status codes

/// An `OSStatus` for a message: its four-character code when it is one
/// ('who?', '!dev'), else the number.
pub fn status_text(status: i32) -> String {
    let b = status.to_be_bytes();
    if b.iter().all(|c| (0x20..0x7f).contains(c)) && b.iter().any(|c| c.is_ascii_alphabetic()) {
        format!("'{}'", b.iter().map(|&c| c as char).collect::<String>())
    } else {
        status.to_string()
    }
}

// ----------------------------------------------------- processes and apps
//
// An application is recorded with all of its processes, found the way
// FastRoute takes a whole process tree on Windows. Each process Core Audio
// knows gets an owner key (the bundle id of the app it belongs to), by the
// first of these that applies:
//
// 1. it is itself an ordinary app (activation policy Regular, so it has a
//    Dock icon): its own bundle id, even when it lives inside another app
//    (Instruments inside Xcode) or was started from Terminal;
// 2. its executable lies inside an app bundle: the outermost `.app` in its
//    path. This catches helpers: Chrome's "Google Chrome Helper.app" deep in
//    "Google Chrome.app", Firefox's plugin-container, Electron helpers;
// 3. the system's "responsible process" (a private call, used only if it's
//    there) is another process with a bundle id: that one. This catches XPC
//    services outside any app, such as the WebKit process that plays
//    Safari's (or Mail's) web audio, and command-line players started from
//    Terminal (recorded as part of Terminal);
// 4. its own bundle id, or failing that its executable's name.
//
// On top of that, a process whose own bundle id extends the app's
// ("com.google.Chrome.helper" for "com.google.Chrome") belongs to it.

/// What's known about one process, for [`owner_key`].
#[derive(Debug, Clone, Default)]
pub struct ProcFacts<'a> {
    /// `kAudioProcessPropertyBundleID` (may be empty).
    pub bundle_id: &'a str,
    /// The executable's path (`proc_pidpath`; may be empty).
    pub exe_path: &'a str,
    /// An ordinary app with a Dock icon (`NSApplicationActivationPolicyRegular`).
    pub regular_app: bool,
    /// The bundle id of the outermost `.app` in `exe_path`.
    pub outer_app_bundle: Option<&'a str>,
    /// The bundle id of the process responsible for this one, when that's
    /// a different process.
    pub responsible_bundle: Option<&'a str>,
}

/// The app a process belongs to: the key of its `app:` source id.
pub fn owner_key(f: &ProcFacts) -> String {
    let some = |s: Option<&str>| s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    if f.regular_app && !f.bundle_id.trim().is_empty() {
        return f.bundle_id.trim().to_string();
    }
    if let Some(b) = some(f.outer_app_bundle) {
        return b;
    }
    if let Some(b) = some(f.responsible_bundle) {
        return b;
    }
    if !f.bundle_id.trim().is_empty() {
        return f.bundle_id.trim().to_string();
    }
    exe_name(f.exe_path).to_string()
}

/// Whether a process (its owner key and own bundle id) belongs to the app
/// `key`. Bundle ids compare without regard to case.
pub fn belongs(key: &str, owner: &str, bundle_id: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    if owner.eq_ignore_ascii_case(key) || bundle_id.eq_ignore_ascii_case(key) {
        return true;
    }
    bundle_id.len() > key.len()
        && bundle_id.as_bytes()[key.len()] == b'.'
        && bundle_id.is_char_boundary(key.len())
        && bundle_id[..key.len()].eq_ignore_ascii_case(key)
}

/// The outermost app bundle in an executable's path:
/// "/Applications/Google Chrome.app/Contents/Frameworks/.../Google Chrome
/// Helper.app/Contents/MacOS/Google Chrome Helper" gives
/// "/Applications/Google Chrome.app".
pub fn outermost_app(path: &str) -> Option<&str> {
    let mut end = 0;
    for comp in path.split('/') {
        let start = end;
        end = start + comp.len() + 1;
        if comp.len() > 4 && comp.to_ascii_lowercase().ends_with(".app") {
            return Some(&path[..start + comp.len()]);
        }
    }
    None
}

/// The last part of a path.
pub fn exe_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// A name as shown and spoken: trimmed, without a ".app" ending; `None`
/// when nothing is left.
pub fn clean_name(s: &str) -> Option<String> {
    let s = s.trim();
    let s = if s.len() > 4 && s[s.len() - 4..].eq_ignore_ascii_case(".app") { s[..s.len() - 4].trim_end() } else { s };
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    (!s.is_empty()).then_some(s)
}

/// Our own aggregate devices (one per tap) start their UID with this, so
/// they're never listed as input devices.
pub const AGGREGATE_PREFIX: &str = "org.fastedit.record.";

pub fn aggregate_uid(pid: u32, n: u64) -> String {
    format!("{AGGREGATE_PREFIX}{pid}.{n}")
}

pub fn is_own_aggregate(uid: &str) -> bool {
    uid.starts_with(AGGREGATE_PREFIX)
}

// --------------------------------------------------------- channel mapping

/// Frames in a callback's buffers (each `(interleaved samples, channels)`),
/// counting only the buffers that hold the first two channels, which are
/// all that's recorded.
pub fn frames_in(bufs: &[(&[f32], usize)]) -> usize {
    let mut have = 0;
    let mut frames = usize::MAX;
    for (data, ch) in bufs {
        if *ch == 0 {
            continue;
        }
        frames = frames.min(data.len() / ch);
        have += ch;
        if have >= 2 {
            break;
        }
    }
    if have == 0 { 0 } else { frames }
}

/// The first two channels of frame `f` across the buffers, and how many
/// there are (0, 1 or 2).
pub fn first_pair(bufs: &[(&[f32], usize)], f: usize) -> ([f32; 2], usize) {
    let mut out = [0.0; 2];
    let mut n = 0;
    for (data, ch) in bufs {
        for c in 0..*ch {
            if n == 2 {
                return (out, n);
            }
            out[n] = data.get(f * ch + c).copied().unwrap_or(0.0);
            n += 1;
        }
    }
    (out, n)
}

/// Into `out` (1 or 2 channels) the way `Sink::write_mapped` maps:
/// mono goes to both sides, a pair to mono averages.
pub fn map_pair(pair: [f32; 2], have: usize, out: &mut [f32]) {
    match (have, out.len()) {
        (0, _) => out.fill(0.0),
        (1, _) => out.fill(pair[0]),
        (_, 1) => out[0] = (pair[0] + pair[1]) * 0.5,
        _ => {
            out[0] = pair[0];
            out[1] = pair[1];
        }
    }
}

// --------------------------------------------------------------- resampler

/// Half the filter's length, in input frames.
const HALF: usize = 32;
const TAPS: usize = 2 * HALF;
/// Filter phases between input frames (linearly interpolated between).
const PHASES: usize = 256;
/// Kaiser window shape (about 90 dB stop band).
const BETA: f64 = 9.0;
/// Pass band, as a fraction of the lower of the two Nyquist frequencies.
const CUTOFF: f64 = 0.92;
/// Input frames held at once.
const CAP: usize = 4096;

/// A streaming windowed-sinc resampler for interleaved frames. Everything
/// is allocated in [`new`](Self::new): [`push`](Self::push),
/// [`pull`](Self::pull) and [`set_rates`](Self::set_rates) never allocate,
/// so it can run in a Core Audio IOProc. Equal rates pass the audio
/// through untouched.
pub struct Resampler {
    ch: usize,
    /// Input frames per output frame.
    step: f64,
    pass: bool,
    /// (PHASES + 1) rows of TAPS coefficients.
    table: Vec<f32>,
    /// Interleaved input not yet used (CAP frames of room).
    buf: Vec<f32>,
    len: usize,
    /// Input position of the next output frame, in frames from `buf[0]`
    /// (always at least HALF - 1), and its fraction. Kept apart so that
    /// dropping used input changes no rounding: the output doesn't depend
    /// on how the input was cut up.
    at: usize,
    frac: f64,
}

impl Resampler {
    pub fn new(in_rate: f64, out_rate: f64, ch: usize) -> Self {
        let ch = ch.max(1);
        let mut r = Resampler {
            ch,
            step: 1.0,
            pass: true,
            table: vec![0.0; (PHASES + 1) * TAPS],
            buf: vec![0.0; CAP * ch],
            len: 0,
            at: 0,
            frac: 0.0,
        };
        r.set_rates(in_rate, out_rate);
        r
    }

    /// Change the rates (the device's rate changed). Doesn't allocate;
    /// rebuilding the filter takes about a millisecond.
    pub fn set_rates(&mut self, in_rate: f64, out_rate: f64) {
        let ok = in_rate.is_finite() && out_rate.is_finite() && in_rate > 0.0 && out_rate > 0.0;
        let step = if ok { (in_rate / out_rate).clamp(1.0 / 64.0, 64.0) } else { 1.0 };
        let pass = (step - 1.0).abs() < 1e-9;
        if pass {
            if !self.pass {
                // What's held is a filter's worth: let it go.
                self.len = 0;
                self.at = 0;
                self.frac = 0.0;
            }
            self.pass = true;
            self.step = 1.0;
            return;
        }
        if self.pass {
            // Start the filter with silence behind the first frame, so
            // output frame 0 lines up with input frame 0.
            let keep = self.len.min(CAP - (HALF - 1));
            self.buf.copy_within(0..keep * self.ch, (HALF - 1) * self.ch);
            self.buf[..(HALF - 1) * self.ch].fill(0.0);
            self.len = keep + HALF - 1;
            self.at = HALF - 1;
            self.frac = 0.0;
        } else if step == self.step {
            return;
        }
        self.pass = false;
        self.step = step;
        let fc = CUTOFF * (1.0 / step).min(1.0);
        let i0_beta = bessel_i0(BETA);
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row = &mut self.table[p * TAPS..(p + 1) * TAPS];
            let mut sum = 0.0;
            for (k, v) in row.iter_mut().enumerate() {
                let d = frac + (HALF - 1) as f64 - k as f64;
                let x = d / HALF as f64;
                let w = if x.abs() >= 1.0 { 0.0 } else { bessel_i0(BETA * (1.0 - x * x).sqrt()) / i0_beta };
                let a = std::f64::consts::PI * fc * d;
                let s = if a.abs() < 1e-12 { 1.0 } else { a.sin() / a };
                let h = fc * s * w;
                *v = h as f32;
                sum += h;
            }
            // Unity gain at DC for every phase.
            if sum.abs() > 1e-12 {
                for v in row.iter_mut() {
                    *v = (*v as f64 / sum) as f32;
                }
            }
        }
    }

    /// Take interleaved input; returns the frames taken (fewer than given
    /// when full: [`pull`](Self::pull) and offer the rest again).
    pub fn push(&mut self, input: &[f32]) -> usize {
        let ch = self.ch;
        let n = (input.len() / ch).min(CAP - self.len);
        self.buf[self.len * ch..(self.len + n) * ch].copy_from_slice(&input[..n * ch]);
        self.len += n;
        n
    }

    /// Write as many output frames as the input allows into `out`
    /// (interleaved); returns the frames written.
    pub fn pull(&mut self, out: &mut [f32]) -> usize {
        let ch = self.ch;
        let max = out.len() / ch;
        if self.pass {
            let n = self.len.min(max);
            out[..n * ch].copy_from_slice(&self.buf[..n * ch]);
            self.buf.copy_within(n * ch..self.len * ch, 0);
            self.len -= n;
            return n;
        }
        let mut made = 0;
        while made < max {
            let i0 = self.at + 1 - HALF;
            if i0 + TAPS > self.len {
                break;
            }
            let ph = self.frac * PHASES as f64;
            let pi = (ph as usize).min(PHASES - 1);
            let t = (ph - pi as f64) as f32;
            let a = &self.table[pi * TAPS..(pi + 1) * TAPS];
            let b = &self.table[(pi + 1) * TAPS..(pi + 2) * TAPS];
            let src = &self.buf[i0 * ch..(i0 + TAPS) * ch];
            let o = &mut out[made * ch..(made + 1) * ch];
            o.fill(0.0);
            for k in 0..TAPS {
                let coef = a[k] + (b[k] - a[k]) * t;
                for (c, v) in o.iter_mut().enumerate() {
                    *v += coef * src[k * ch + c];
                }
            }
            made += 1;
            self.frac += self.step;
            let whole = self.frac.floor();
            self.frac -= whole;
            self.at += whole as usize;
        }
        // Forget input no later output needs.
        let keep_from = (self.at + 1 - HALF).min(self.len);
        if keep_from > 0 {
            self.buf.copy_within(keep_from * ch..self.len * ch, 0);
            self.len -= keep_from;
            self.at -= keep_from;
        }
        made
    }
}

/// The modified Bessel function of the first kind, order 0 (for the
/// Kaiser window).
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..200 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < sum * 1e-14 {
            break;
        }
    }
    sum
}

/// Frames converted per step (bounds the scratch buffers).
const CHUNK: usize = 512;

/// From a capture callback's buffers (any channels, the device's rate) to
/// the recording's channels and rate. Realtime-safe like [`Resampler`].
pub struct Converter {
    ch: usize,
    mapped: Vec<f32>,
    out: Vec<f32>,
    rs: Resampler,
    out_rate: f64,
}

impl Converter {
    /// `out_ch` is 1 or 2.
    pub fn new(in_rate: f64, out_rate: f64, out_ch: usize) -> Self {
        let ch = out_ch.clamp(1, 2);
        Converter {
            ch,
            mapped: vec![0.0; CHUNK * ch],
            out: vec![0.0; CHUNK * ch],
            rs: Resampler::new(in_rate, out_rate, ch),
            out_rate,
        }
    }

    /// The source's rate changed.
    pub fn set_in_rate(&mut self, in_rate: f64) {
        self.rs.set_rates(in_rate, self.out_rate);
    }

    /// Convert one callback's buffers (`(interleaved samples, channels)`
    /// each), handing the result to `emit` in pieces.
    pub fn process<F: FnMut(&[f32])>(&mut self, bufs: &[(&[f32], usize)], emit: &mut F) {
        let ch = self.ch;
        let frames = frames_in(bufs);
        let mut f = 0;
        while f < frames {
            let n = (frames - f).min(CHUNK);
            for i in 0..n {
                let (pair, have) = first_pair(bufs, f + i);
                map_pair(pair, have, &mut self.mapped[i * ch..(i + 1) * ch]);
            }
            let mut fed = 0;
            while fed < n {
                let took = self.rs.push(&self.mapped[fed * ch..n * ch]);
                fed += took;
                let mut made_any = false;
                loop {
                    let m = self.rs.pull(&mut self.out);
                    if m == 0 {
                        break;
                    }
                    made_any = true;
                    emit(&self.out[..m * ch]);
                }
                if took == 0 && !made_any {
                    // Can't happen (a full buffer always makes output), but
                    // never spin in an audio callback.
                    break;
                }
            }
            f += n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("14.2.1"), Some((14, 2, 1)));
        assert_eq!(parse_version("15.0"), Some((15, 0, 0)));
        assert_eq!(parse_version("26\n"), Some((26, 0, 0)));
        assert_eq!(parse_version("x"), None);
        assert!(taps_supported((14, 2, 0)));
        assert!(taps_supported((15, 0, 0)));
        assert!(!taps_supported((14, 1, 2)));
        assert!(!taps_supported((10, 16, 0)));
    }

    #[test]
    fn statuses() {
        assert_eq!(status_text(i32::from_be_bytes(*b"who?")), "'who?'");
        assert_eq!(status_text(i32::from_be_bytes(*b"!dev")), "'!dev'");
        assert_eq!(status_text(-50), "-50");
        assert_eq!(status_text(0), "0");
    }

    #[test]
    fn outermost_apps() {
        let chrome = "/Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Framework.framework/Versions/131/Helpers/Google Chrome Helper.app/Contents/MacOS/Google Chrome Helper";
        assert_eq!(outermost_app(chrome), Some("/Applications/Google Chrome.app"));
        assert_eq!(outermost_app("/Applications/Firefox.app/Contents/MacOS/firefox"), Some("/Applications/Firefox.app"));
        assert_eq!(outermost_app("/usr/bin/afplay"), None);
        assert_eq!(outermost_app("/Users/me/.app/x"), None);
        assert_eq!(exe_name("/usr/bin/afplay"), "afplay");
    }

    #[test]
    fn owners() {
        // An ordinary app is itself, even inside another one.
        let f = ProcFacts {
            bundle_id: "com.apple.dt.Instruments",
            exe_path: "/Applications/Xcode.app/Contents/Applications/Instruments.app/Contents/MacOS/Instruments",
            regular_app: true,
            outer_app_bundle: Some("com.apple.dt.Xcode"),
            responsible_bundle: None,
        };
        assert_eq!(owner_key(&f), "com.apple.dt.Instruments");
        // A helper goes with the app it's inside.
        let f = ProcFacts {
            bundle_id: "org.mozilla.plugincontainer",
            exe_path: "/Applications/Firefox.app/Contents/MacOS/plugin-container.app/Contents/MacOS/plugin-container",
            outer_app_bundle: Some("org.mozilla.firefox"),
            ..Default::default()
        };
        assert_eq!(owner_key(&f), "org.mozilla.firefox");
        // An XPC service outside any app goes with whoever is responsible.
        let f = ProcFacts { bundle_id: "com.apple.WebKit.GPU", responsible_bundle: Some("com.apple.Safari"), ..Default::default() };
        assert_eq!(owner_key(&f), "com.apple.Safari");
        // Otherwise itself, or its executable.
        let f = ProcFacts { bundle_id: "com.example.daemon", ..Default::default() };
        assert_eq!(owner_key(&f), "com.example.daemon");
        let f = ProcFacts { exe_path: "/usr/local/bin/mpv", ..Default::default() };
        assert_eq!(owner_key(&f), "mpv");
    }

    #[test]
    fn membership() {
        assert!(belongs("com.google.Chrome", "com.google.Chrome", "com.google.Chrome"));
        assert!(belongs("com.google.Chrome", "com.google.chrome.helper", "com.google.Chrome.helper"));
        assert!(belongs("com.google.Chrome", "x", "com.google.Chrome.helper.Renderer"));
        assert!(belongs("org.mozilla.firefox", "org.mozilla.firefox", "org.mozilla.plugincontainer"));
        assert!(!belongs("org.mozilla.firefox", "org.mozilla.firefoxdeveloperedition", "org.mozilla.firefoxdeveloperedition"));
        assert!(!belongs("", "", ""));
    }

    #[test]
    fn names() {
        assert_eq!(clean_name("  Google Chrome.app "), Some("Google Chrome".into()));
        assert_eq!(clean_name("Music"), Some("Music".into()));
        assert_eq!(clean_name("Logic  Pro"), Some("Logic Pro".into()));
        assert_eq!(clean_name("   "), None);
        assert!(is_own_aggregate(&aggregate_uid(42, 3)));
        assert!(!is_own_aggregate("BuiltInMicrophoneDevice"));
    }

    #[test]
    fn channel_maps() {
        let l = [0.1f32, 0.2, 0.3];
        let r = [0.5f32, 0.6, 0.7];
        // Two mono streams make a pair.
        let bufs: [(&[f32], usize); 2] = [(&l, 1), (&r, 1)];
        assert_eq!(frames_in(&bufs), 3);
        assert_eq!(first_pair(&bufs, 1), ([0.2, 0.6], 2));
        // One six-channel stream: its first two.
        let six = [1.0f32, 2.0, 3.0, 4.0, 5.0, 6.0];
        let bufs: [(&[f32], usize); 1] = [(&six, 6)];
        assert_eq!(frames_in(&bufs), 1);
        assert_eq!(first_pair(&bufs, 0), ([1.0, 2.0], 2));
        let mut o = [0.0; 1];
        map_pair([1.0, 0.0], 2, &mut o);
        assert_eq!(o, [0.5]);
        let mut o = [0.0; 2];
        map_pair([0.3, 9.0], 1, &mut o);
        assert_eq!(o, [0.3, 0.3]);
        assert_eq!(frames_in(&[]), 0);
    }

    fn convert(input: &[f32], in_ch: usize, in_rate: f64, out_rate: f64, out_ch: usize, chunks: &[usize]) -> Vec<f32> {
        let mut c = Converter::new(in_rate, out_rate, out_ch);
        let mut out = Vec::new();
        let frames = input.len() / in_ch;
        let mut f = 0;
        let mut i = 0;
        while f < frames {
            let n = chunks[i % chunks.len()].min(frames - f);
            i += 1;
            let bufs: [(&[f32], usize); 1] = [(&input[f * in_ch..(f + n) * in_ch], in_ch)];
            c.process(&bufs, &mut |d| out.extend_from_slice(d));
            f += n;
        }
        out
    }

    fn sine(freq: f64, rate: f64, frames: usize) -> Vec<f32> {
        (0..frames).map(|i| (0.5 * (2.0 * std::f64::consts::PI * freq * i as f64 / rate).sin()) as f32).collect()
    }

    #[test]
    fn equal_rates_pass_through_bit_for_bit() {
        let input: Vec<f32> = (0..5000).map(|i| (i as f32 * 0.37).sin()).collect();
        let out = convert(&input, 1, 48000.0, 48000.0, 1, &[512, 7, 1000]);
        assert_eq!(out, input);
    }

    #[test]
    fn a_tone_keeps_its_pitch_and_level() {
        for (from, to) in [(48000.0, 44100.0), (44100.0, 48000.0), (8000.0, 48000.0), (96000.0, 44100.0), (44100.0, 22050.0)] {
            let secs = 1.0;
            let input = sine(440.0, from, (from * secs) as usize);
            let out = convert(&input, 1, from, to, 1, &[480, 512, 31, 4096, 1]);
            let expect = (to * secs) as usize;
            // Short by what the filter still holds (half its length).
            let held = (HALF as f64 * to / from).ceil() as isize + 2;
            assert!((out.len() as isize - expect as isize).abs() <= held, "{from}->{to}: {} frames", out.len());
            // Past the filter's start-up, it's the same tone at the new rate.
            let ideal = sine(440.0, to, out.len());
            let skip = (to / 100.0) as usize;
            let worst = out[skip..out.len() - skip]
                .iter()
                .zip(&ideal[skip..])
                .map(|(a, b)| (a - b).abs())
                .fold(0f32, f32::max);
            assert!(worst < 2e-3, "{from}->{to}: off by {worst}");
        }
    }

    #[test]
    fn what_would_alias_is_filtered_out() {
        // 30 kHz at 96 kHz can't exist at 44.1 kHz: it must not fold down.
        let input = sine(30000.0, 96000.0, 96000);
        let out = convert(&input, 1, 96000.0, 44100.0, 1, &[512]);
        let peak = out[1000..out.len() - 1000].iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak < 0.5 * 1e-3, "leaked {peak}");
    }

    #[test]
    fn chunking_does_not_change_the_result() {
        let input = sine(1000.0, 48000.0, 20000);
        let a = convert(&input, 1, 48000.0, 44100.0, 1, &[20000]);
        let b = convert(&input, 1, 48000.0, 44100.0, 1, &[1, 3, 64, 333, 1024]);
        assert_eq!(a, b);
    }

    #[test]
    fn stereo_and_mono_mapping_through_the_converter() {
        // Interleaved stereo, left 0.25 and right -0.25, to mono: silence;
        // to stereo at another rate: the two sides stay apart.
        let input: Vec<f32> = (0..9600).flat_map(|_| [0.25f32, -0.25]).collect();
        let mono = convert(&input, 2, 48000.0, 44100.0, 1, &[256]);
        assert!(mono.iter().all(|v| v.abs() < 1e-6));
        let st = convert(&input, 2, 48000.0, 44100.0, 2, &[256]);
        let mid = st.len() / 2 / 2 * 2;
        assert!((st[mid] - 0.25).abs() < 1e-4 && (st[mid + 1] + 0.25).abs() < 1e-4);
    }

    #[test]
    fn a_rate_change_midway_keeps_going() {
        let mut c = Converter::new(48000.0, 44100.0, 2);
        let block: Vec<f32> = vec![0.1; 512 * 2];
        let mut n = 0;
        for i in 0..200 {
            if i == 100 {
                c.set_in_rate(44100.0);
            }
            if i == 150 {
                c.set_in_rate(96000.0);
            }
            let bufs: [(&[f32], usize); 1] = [(&block, 2)];
            c.process(&bufs, &mut |d| {
                assert!(d.iter().all(|v| v.is_finite()));
                n += d.len() / 2;
            });
        }
        assert!(n > 60000, "{n}");
    }
}
