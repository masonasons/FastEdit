//! The disk cache (`storage`): blocks written to cache files and read back
//! through memory maps must behave exactly like blocks in RAM, take no heap,
//! and leave nothing behind.
//!
//! The cache setting is process-wide, so these tests live in their own test
//! binary and take turns (`serial`).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use fastedit_core::audio::BLOCK_FRAMES;
use fastedit_core::io::{self, SaveFormat, WavFormat};
use fastedit_core::storage::{self, MIN_DISK_BYTES};
use fastedit_core::{Audio, AudioBuilder, ChannelMask, CrossfadeOptions, Document, Duck, FadeCurve, MixOptions};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn test_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("fastedit-disk-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Stereo noise with a tone, different per channel: `frames` long.
fn sound(frames: usize) -> Audio {
    let mut s = 0x2545_F491u32;
    let mut chan = |f: f32| -> Vec<f32> {
        (0..frames)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                0.4 * (i as f32 * f).sin() + 0.1 * ((s >> 8) as f32 / (1u32 << 24) as f32 - 0.5)
            })
            .collect()
    };
    Audio::from_planar(44100, vec![chan(0.03), chan(0.05)])
}

/// Every sample, channel by channel.
fn samples(a: &Audio) -> Vec<Vec<f32>> {
    (0..a.channels())
        .map(|c| {
            let mut v = vec![0.0; a.len()];
            a.read_channel(c, 0, &mut v);
            v
        })
        .collect()
}

fn files_named(dir: &Path, ext: &str) -> usize {
    std::fs::read_dir(dir)
        .map(|r| r.flatten().filter(|e| e.path().extension().is_some_and(|x| x == ext)).count())
        .unwrap_or(0)
}

/// `f` run with sounds kept in RAM, then with the disk cache in `dir`.
fn both<T>(dir: &Path, f: impl Fn() -> T) -> (T, T) {
    storage::set_disk_cache(None).unwrap();
    let ram = f();
    storage::set_disk_cache(Some(dir)).unwrap();
    let disk = f();
    storage::set_disk_cache(None).unwrap();
    (ram, disk)
}

#[test]
fn blocks_go_to_disk_take_no_heap_and_read_back_the_same() {
    let _g = serial();
    let dir = test_dir("blocks");
    let n = BLOCK_FRAMES * 5 / 2 + 17;
    storage::set_disk_cache(None).unwrap();
    let ram = sound(n);
    assert!(!ram.on_disk());

    storage::set_disk_cache(Some(&dir)).unwrap();
    let before = storage::stats();
    // Three ways of making audio: from whole channels, built up in pieces,
    // and from interleaved data (as loading does).
    let a = sound(n);
    let mut b = AudioBuilder::new(44100, 2);
    let mut inter = AudioBuilder::new(44100, 2);
    let chans = samples(&ram);
    for start in (0..n).step_by(10_007) {
        let end = (start + 10_007).min(n);
        b.push(&[&chans[0][start..end], &chans[1][start..end]]);
        let frames: Vec<f32> = (start..end).flat_map(|i| [chans[0][i], chans[1][i]]).collect();
        inter.push_interleaved(&frames);
    }
    let (b, inter) = (b.finish(), inter.finish());
    let after = storage::stats();
    for x in [&a, &b, &inter] {
        assert!(x.on_disk());
        assert_eq!(samples(x), chans);
        assert_eq!(x.sample(1, n - 1), ram.sample(1, n - 1));
    }
    // All three sounds are on disk; the heap only holds the short ends
    // (under the size worth a file) of the built ones.
    let bytes = (n * 2 * 4) as u64;
    assert!(after.disk_bytes - before.disk_bytes >= 3 * bytes - 2 * MIN_DISK_BYTES as u64, "{before:?} -> {after:?}");
    assert!(after.heap_bytes - before.heap_bytes < 2 * MIN_DISK_BYTES as u64, "{before:?} -> {after:?}");

    // Reads that cross blocks and run past the end; prefetch anywhere.
    let mut l = vec![9.0; 1000];
    let mut r = vec![9.0; 1000];
    assert_eq!(a.read(BLOCK_FRAMES - 500, &mut [&mut l, &mut r]), 1000);
    assert_eq!(l[..], chans[0][BLOCK_FRAMES - 500..BLOCK_FRAMES + 500]);
    assert_eq!(a.read(n - 10, &mut [&mut l, &mut r]), 10);
    assert!(l[10..].iter().all(|&x| x == 0.0));
    a.prefetch(0..n);
    a.prefetch(n - 5..n + 100_000);
    a.prefetch(n + 1..n + 2);

    drop((a, b, inter));
    let end = storage::stats();
    assert_eq!(end.disk_bytes, before.disk_bytes);
    storage::set_disk_cache(None).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_and_load_round_trip_through_the_cache() {
    let _g = serial();
    let dir = test_dir("io");
    let files = test_dir("io-files");
    let n = BLOCK_FRAMES * 2 + 1234;
    for fmt in [SaveFormat::Wav(WavFormat::Float32), SaveFormat::Wav(WavFormat::Pcm16), SaveFormat::Flac { bits: 24 }] {
        let (ram, disk) = both(&dir, || {
            let a = sound(n);
            let p = files.join(format!("t-{}.{}", storage::disk_cache_on(), fmt.extension()));
            io::save(&p, &a, fmt).unwrap();
            let b = io::load(&p).unwrap();
            assert_eq!(b.on_disk(), storage::disk_cache_on(), "{fmt:?}");
            (std::fs::read(&p).unwrap(), samples(&b))
        });
        assert!(ram.0 == disk.0, "{fmt:?}: saved files differ");
        assert!(ram.1 == disk.1, "{fmt:?}: loaded samples differ");
    }
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&files);
}

#[test]
fn edits_and_undo_match_ram() {
    let _g = serial();
    let dir = test_dir("edits");
    let (ram, disk) = both(&dir, || {
        let n = BLOCK_FRAMES * 2 + 999;
        let mut d = Document::new(sound(n), None);
        let mut states = Vec::new();
        let mut keep = |d: &Document| states.push((d.len(), d.selection(), samples(d.audio())));

        d.set_selection(1000, 200_000);
        let clip = d.copy().unwrap();
        d.delete();
        keep(&d);
        d.set_cursor(BLOCK_FRAMES + 3);
        d.paste(&clip);
        keep(&d);
        // One channel: same length, then a different length.
        d.set_channel_mask(ChannelMask::only(1));
        let half: Audio = sound(150_000);
        d.replace_range("Effect", 10_000..160_000, &half);
        keep(&d);
        d.set_selection(5000, 90_000);
        d.delete();
        keep(&d);
        d.set_selection(1000, BLOCK_FRAMES + 1000);
        let left = d.copy().unwrap();
        assert_eq!(left.channels(), 1);
        d.set_channel_mask(ChannelMask::ALL);
        let duck = Some(Duck { threshold: 0.2, depth: 0.25 });
        d.mix("Mix", &clip, MixOptions { at: 50_000, gain: 0.7, original_gain: 0.9, duck, fit_len: Some(300_000) });
        keep(&d);
        d.set_selection(400_000, 500_000);
        d.crossfade(&clip, CrossfadeOptions { frames: 30_000, clip_after: true, curve: FadeCurve::EqualPower });
        keep(&d);
        d.insert_silence(400_000);
        keep(&d);
        d.set_selection(20_000, d.len() - 20_000);
        d.trim();
        keep(&d);
        for _ in 0..4 {
            d.undo();
            keep(&d);
        }
        d.redo();
        keep(&d);
        assert_eq!(d.audio().on_disk(), storage::disk_cache_on());
        (states, samples(&left))
    });
    assert_eq!(ram.0.len(), disk.0.len());
    for (i, (r, k)) in ram.0.iter().zip(&disk.0).enumerate() {
        assert!(r == k, "state {i} differs");
    }
    assert!(ram.1 == disk.1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cache_files_go_with_their_blocks() {
    let _g = serial();
    let dir = test_dir("cleanup");
    storage::set_disk_cache(Some(&dir)).unwrap();
    let session = storage::session_dir().unwrap();
    assert!(session.starts_with(&dir));
    let a = sound(BLOCK_FRAMES * 3);
    let b = a.slice(1000..BLOCK_FRAMES * 2);
    if cfg!(windows) {
        // Deleted on close: there until the block goes.
        assert_eq!(files_named(&session, "blk"), 3);
    } else {
        // Unlinked as soon as they're mapped.
        assert_eq!(files_named(&session, "blk"), 0);
    }
    drop(a);
    // `b` still holds two of the three blocks.
    assert_eq!(files_named(&session, "blk"), if cfg!(windows) { 2 } else { 0 });
    assert!(b.on_disk());
    // Switched off with a block still alive: the session stays until it goes.
    storage::set_disk_cache(None).unwrap();
    assert!(session.exists());
    assert_eq!(b.sample(0, 5), sound(BLOCK_FRAMES * 3).sample(0, 1005));
    drop(b);
    assert!(!session.exists(), "session folder left behind");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

    // Turned on and off with nothing made: nothing left either.
    storage::set_disk_cache(Some(&dir)).unwrap();
    let s2 = storage::session_dir().unwrap();
    assert_ne!(s2, session);
    storage::shutdown();
    assert!(!s2.exists());
    assert!(!storage::disk_cache_on());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stale_sessions_are_removed_live_ones_kept() {
    let _g = serial();
    let dir = test_dir("stale");
    let mk = |name: &str| {
        let d = dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("00000000.blk"), [0u8; 64]).unwrap();
        d
    };
    // A run that ended: its lock file is there but nobody holds it.
    let dead = mk("session-1-dead");
    std::fs::write(dead.join("lock"), b"").unwrap();
    // A run that died before making its lock file.
    let no_lock = mk("session-2-abc0");
    // A run still going (another FastEdit): its lock is held.
    let live = mk("session-3-1234");
    let held = std::fs::File::create(live.join("lock")).unwrap();
    held.try_lock().unwrap();
    // Not ours at all, though some look a bit like it: never touched.
    let other = mk("my-own-folder");
    let lookalike = mk("session-notes");
    let with_mine = mk("session-4-beef");
    std::fs::write(with_mine.join("my essay.txt"), b"keep me").unwrap();
    std::fs::write(dir.join("notes.txt"), b"keep me").unwrap();

    storage::set_disk_cache(Some(&dir)).unwrap();
    assert!(!dead.exists());
    assert!(!no_lock.exists());
    assert!(live.exists());
    assert!(other.exists() && lookalike.exists() && with_mine.join("my essay.txt").exists());
    assert!(dir.join("notes.txt").exists());
    // Our own session isn't stale, nor removed by asking again.
    let ours = storage::session_dir().unwrap();
    assert_eq!(storage::remove_stale(&dir), 0);
    assert!(ours.exists());

    // The other run ends.
    drop(held);
    assert_eq!(storage::remove_stale(&dir), 1);
    assert!(!live.exists());
    storage::set_disk_cache(None).unwrap();
    assert!(!ours.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_cache_folder_that_cannot_be_made_is_an_error_and_ram_is_used() {
    let _g = serial();
    let dir = test_dir("bad");
    // A file where the folder should be.
    let file = dir.join("not-a-folder");
    std::fs::write(&file, b"x").unwrap();
    assert!(storage::set_disk_cache(Some(&file)).is_err());
    assert!(!storage::disk_cache_on());
    let a = sound(BLOCK_FRAMES);
    assert!(!a.on_disk());
    let _ = std::fs::remove_dir_all(&dir);
}
