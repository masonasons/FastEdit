//! Where does memory go? Loads, holds, edits and undoes a long sound and
//! prints the process's memory after (and at its peak during) each step.
//!
//! `cargo run --release -p fastedit-dsp --example memtest -- [minutes] [--disk]`
//!
//! "private" is memory only this process can use (the heap: what can't be
//! paged out without the page file); "resident" is the working set, which
//! also counts pages of memory-mapped cache files while they're in RAM (the
//! OS can drop those at any time). Peaks are sampled every millisecond.
//! Test files are written once to the temp folder and reused.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use fastedit_core::io::{self, SaveFormat, WavFormat};
use fastedit_core::{Audio, AudioBuilder, ChannelMask, CrossfadeOptions, Document, FadeCurve, MixOptions};

const MB: f64 = 1024.0 * 1024.0;

#[derive(Clone, Copy, Default)]
struct Mem {
    private: usize,
    resident: usize,
}

#[cfg(windows)]
fn mem() -> Mem {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: a valid pseudo-handle and a correctly sized struct.
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    Mem { private: c.PagefileUsage, resident: c.WorkingSetSize }
}

/// Ask the OS to take every page it can out of the working set, as it
/// would under memory pressure. (Windows only.)
#[cfg(windows)]
fn trim() {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    // SAFETY: (-1, -1) means "trim as much as possible".
    unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) };
}

#[cfg(not(windows))]
fn trim() {}

#[cfg(not(windows))]
fn mem() -> Mem {
    // Linux: RssAnon is private, VmRSS everything resident. (macOS: n/a.)
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let kb = |key: &str| {
        s.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
            * 1024
    };
    Mem { private: kb("RssAnon:"), resident: kb("VmRSS:") }
}

struct Meter {
    peak_private: AtomicUsize,
    peak_resident: AtomicUsize,
}

impl Meter {
    fn start() -> Arc<Meter> {
        let m = Arc::new(Meter { peak_private: AtomicUsize::new(0), peak_resident: AtomicUsize::new(0) });
        let m2 = m.clone();
        std::thread::spawn(move || {
            loop {
                let now = mem();
                m2.peak_private.fetch_max(now.private, Ordering::Relaxed);
                m2.peak_resident.fetch_max(now.resident, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        m
    }

    fn phase<R>(&self, name: &str, f: impl FnOnce() -> R) -> R {
        let before = mem();
        self.peak_private.store(before.private, Ordering::Relaxed);
        self.peak_resident.store(before.resident, Ordering::Relaxed);
        let t = Instant::now();
        let r = f();
        let took = t.elapsed();
        std::thread::sleep(Duration::from_millis(5));
        let after = mem();
        let pp = self.peak_private.load(Ordering::Relaxed).max(after.private);
        let pr = self.peak_resident.load(Ordering::Relaxed).max(after.resident);
        println!(
            "{name:<46} private {:>7.0} MB (peak {:>7.0})   resident {:>7.0} MB (peak {:>7.0})   {:>6.2} s",
            after.private as f64 / MB,
            pp as f64 / MB,
            after.resident as f64 / MB,
            pr as f64 / MB,
            took.as_secs_f64()
        );
        r
    }
}

/// `minutes` of stereo 44.1 kHz: a chord plus noise, different per channel.
fn make_sound(minutes: f64) -> Audio {
    let rate = 44100u32;
    let n = (minutes * 60.0 * rate as f64) as usize;
    let mut b = AudioBuilder::new(rate, 2);
    let mut seed = 0x2545_F491u32;
    let (mut l, mut r) = (vec![0.0f32; 65536], vec![0.0f32; 65536]);
    let mut at = 0;
    while at < n {
        let k = (n - at).min(l.len());
        for i in 0..k {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let noise = (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
            let t = (at + i) as f32 / rate as f32;
            l[i] = 0.3 * (std::f32::consts::TAU * 220.0 * t).sin() + 0.1 * noise;
            r[i] = 0.3 * (std::f32::consts::TAU * 330.0 * t).sin() - 0.1 * noise;
        }
        b.push(&[&l[..k], &r[..k]]);
        at += k;
    }
    b.finish()
}

fn test_files(minutes: f64) -> Vec<(PathBuf, &'static str)> {
    let dir = std::env::temp_dir().join("fastedit-memtest");
    std::fs::create_dir_all(&dir).unwrap();
    let files = [
        (format!("{minutes}min.wav"), SaveFormat::Wav(WavFormat::Pcm16), "WAV 16-bit"),
        (format!("{minutes}min.flac"), SaveFormat::Flac { bits: 16 }, "FLAC 16-bit"),
        (format!("{minutes}min.mp3"), SaveFormat::Mp3 { kbps: 192 }, "MP3 192k"),
    ];
    let mut sound = None;
    files
        .into_iter()
        .map(|(name, fmt, label)| {
            let p = dir.join(name);
            if !p.exists() {
                let a = sound.get_or_insert_with(|| make_sound(minutes));
                eprintln!("writing {}", p.display());
                io::save(&p, a, fmt).unwrap();
            }
            (p, label)
        })
        .collect()
}

fn effect(id: &str) -> &'static dyn fastedit_dsp::Effect {
    *fastedit_dsp::registry().iter().find(|e| e.id() == id).unwrap_or_else(|| panic!("no effect {id}"))
}

fn apply(doc: &mut Document, id: &str, range: std::ops::Range<usize>) {
    let e = effect(id);
    let r = fastedit_dsp::apply(e, &e.defaults(), doc.audio(), range);
    doc.replace_range(e.id(), r.replace, &r.audio);
}

fn apply_all(doc: &mut Document, id: &str) {
    let len = doc.len();
    apply(doc, id, 0..len);
}

fn load(path: &Path) -> Audio {
    io::load(path).unwrap()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let minutes: f64 = args.iter().find_map(|a| a.parse().ok()).unwrap_or(30.0);
    let disk = args.iter().any(|a| a == "--disk");
    if disk {
        let dir = std::env::temp_dir().join("fastedit-memtest-cache");
        fastedit_core::storage::set_disk_cache(Some(&dir)).unwrap();
        println!("storage: disk cache in {}", dir.display());
    } else {
        println!("storage: RAM");
    }
    let files = test_files(minutes);
    let bytes = minutes * 60.0 * 44100.0 * 2.0 * 4.0;
    println!("{minutes} min stereo 44.1 kHz = {:.0} MB as f32\n", bytes / MB);

    let m = Meter::start();
    m.phase("baseline", || ());
    for (p, label) in &files {
        let a = m.phase(&format!("load {label}"), || load(p));
        m.phase(&format!("  drop it ({} frames)", a.len()), move || drop(a));
    }

    let a = m.phase("load WAV to edit", || load(&files[0].0));
    let len = a.len();
    let mut doc = m.phase("hold it in a Document", || Document::new(a, None));
    m.phase("engine snapshot Arc::new(audio.clone())", || {
        let snap = Arc::new(doc.audio().clone());
        std::mem::forget(snap.clone());
        snap
    });

    m.phase("Change Volume, whole sound", || apply(&mut doc, "volume", 0..len));
    m.phase("Change Volume again", || apply(&mut doc, "volume", 0..len));
    m.phase("Echo, whole sound", || apply_all(&mut doc, "echo"));
    m.phase("Reverse (offline), whole sound", || apply_all(&mut doc, "reverse"));
    m.phase("undo x4", || {
        for _ in 0..4 {
            doc.undo();
        }
    });
    m.phase("redo x4", || {
        for _ in 0..4 {
            doc.redo();
        }
    });
    m.phase("new edit (drops redo), Volume 1 min", || apply(&mut doc, "volume", 0..44100 * 60));

    doc.set_channel_mask(ChannelMask::only(0));
    m.phase("left only: Volume, whole sound (same length)", || apply_all(&mut doc, "volume"));
    doc.set_selection(0, 44100);
    m.phase("left only: delete first second", || doc.delete());
    doc.set_channel_mask(ChannelMask::ALL);

    doc.set_selection(0, 44100 * 60 * 5);
    let clip = m.phase("copy 5 min to clipboard", || doc.copy().unwrap());
    m.phase("Mix 5 min clip at start", || doc.mix("Mix", &clip, MixOptions::default()));
    doc.set_selection(0, doc.len());
    let opts = CrossfadeOptions { frames: 44100 * 5, clip_after: true, curve: FadeCurve::Linear };
    m.phase("Crossfade whole sound with clip", || doc.crossfade(&clip, opts));

    m.phase("drop the clip", move || drop(clip));
    if disk {
        // (Not in RAM mode: it would push the heap out to the page file.)
        m.phase("OS trims the working set (as when RAM is short)", trim);
        m.phase("play through 1 min (read it all back)", || {
            let mut l = vec![0.0f32; 512];
            let mut r = vec![0.0f32; 512];
            let mut at = 0;
            while at < 44100 * 60 {
                doc.audio().read(at, &mut [&mut l, &mut r]);
                at += 512;
            }
        });
    }
    println!(
        "storage stats: {:.0} MB in RAM, {:.0} MB in the disk cache",
        fastedit_core::storage::stats().heap_bytes as f64 / MB,
        fastedit_core::storage::stats().disk_bytes as f64 / MB
    );
    m.phase("drop the Document (and undo)", move || drop(doc));
}
