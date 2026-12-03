//! Where sample blocks live: in RAM (the default), or in a disk cache.
//!
//! With the disk cache on, each new [`Block`](crate::audio::Block) is
//! written once to its own file in this run's session folder under the
//! cache folder, and read back through a read-only memory mapping. Its pages
//! are then backed by that file rather than by the page file, so the OS can
//! drop them from RAM whenever it needs the memory and read them back when
//! they're used. Blocks never change once made, so a file is written once
//! and only read after that.
//!
//! A block's file goes when the block does. On Windows it's opened with
//! `FILE_FLAG_DELETE_ON_CLOSE`, so it's deleted when the mapping (which
//! holds the last handle) is dropped, or when the process ends, even by a
//! crash. On Unix it's unlinked as soon as it's mapped. The session folder
//! is removed when the last of its blocks has gone and the cache has been
//! switched off ([`set_disk_cache`]`(None)`, or [`shutdown`] at exit).
//! Session folders left behind by FastEdit runs that are no longer going
//! (each run holds a lock on its folder's `lock` file) are removed by
//! [`remove_stale`], which [`set_disk_cache`] calls.
//!
//! Small blocks (under [`MIN_DISK_BYTES`]) stay in RAM: a file each would
//! cost more than it saves. If writing a block fails (disk full, folder
//! gone), that block stays in RAM and [`take_error`] reports why.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use memmap2::Mmap;

/// Blocks smaller than this many bytes stay in RAM even with the disk cache
/// on (one file per small edit would cost more than it saves).
pub const MIN_DISK_BYTES: usize = 256 * 1024;

/// Name of the folder FastEdit uses inside the system's temporary folder.
pub const CACHE_FOLDER_NAME: &str = "FastEdit";

/// Session folders start with this.
const SESSION_PREFIX: &str = "session-";
const LOCK_FILE: &str = "lock";

static CACHE: Mutex<Option<Arc<Session>>> = Mutex::new(None);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);
static HEAP_BYTES: AtomicU64 = AtomicU64::new(0);
static DISK_BYTES: AtomicU64 = AtomicU64::new(0);

/// The cache folder used when none is chosen: `FastEdit` in the system's
/// temporary folder (Windows, macOS). On Linux it's `fastedit` in the
/// user's cache folder (`$XDG_CACHE_HOME`, or `~/.cache`) instead, because
/// `/tmp` is often a tmpfs held in RAM and swap, which would defeat the
/// point.
pub fn default_cache_dir() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        if let Some(base) = env("XDG_CACHE_HOME").or_else(|| env("HOME").map(|h| h.join(".cache"))) {
            return base.join("fastedit");
        }
    }
    std::env::temp_dir().join(CACHE_FOLDER_NAME)
}

/// Keep blocks made from now on in RAM (`None`) or in a disk cache under
/// `dir`. Blocks that already exist stay where they are. Turning the cache
/// on also removes session folders under `dir` left by FastEdit runs that
/// have ended. Fails (and leaves blocks going to RAM) if the folder can't
/// be created or written.
pub fn set_disk_cache(dir: Option<&Path>) -> io::Result<()> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    match dir {
        None => *cache = None,
        Some(dir) => {
            if cache.as_ref().is_some_and(|s| s.parent == dir) {
                return Ok(());
            }
            *cache = None;
            std::fs::create_dir_all(dir)?;
            // (Not `remove_stale`: it would take the lock we hold.)
            remove_stale_except(dir, None);
            *cache = Some(Arc::new(Session::create(dir)?));
        }
    }
    Ok(())
}

/// The cache folder in use, if the disk cache is on.
pub fn disk_cache_dir() -> Option<PathBuf> {
    current().map(|s| s.parent.clone())
}

/// This run's session folder, if the disk cache is on.
pub fn session_dir() -> Option<PathBuf> {
    current().map(|s| s.dir.clone())
}

/// Whether new blocks go to the disk cache.
pub fn disk_cache_on() -> bool {
    current().is_some()
}

/// Stop using the disk cache (at exit). The session folder is removed once
/// the last block in it has been dropped.
pub fn shutdown() {
    let _ = set_disk_cache(None);
}

/// Remove session folders under `dir` whose FastEdit run has ended (its
/// lock file is missing or no longer locked). Returns how many went. Our
/// own session and other running copies of FastEdit are left alone.
pub fn remove_stale(dir: &Path) -> usize {
    remove_stale_except(dir, session_dir().as_deref())
}

fn remove_stale_except(dir: &Path, ours: Option<&Path>) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for e in entries.flatten() {
        let path = e.path();
        if !is_session(&path) || ours == Some(path.as_path()) {
            continue;
        }
        let stale = match OpenOptions::new().read(true).write(true).open(path.join(LOCK_FILE)) {
            Ok(f) => f.try_lock().is_ok(),
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        };
        if stale && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Whether `path` is one of our session folders: named
/// `session-<process id>-<hex>` and holding nothing but a lock file and
/// block files. Anything else (the cache folder may be one the user chose,
/// with their own things in it) is never touched.
fn is_session(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { return false };
    let Some((pid, stamp)) = name.strip_prefix(SESSION_PREFIX).and_then(|r| r.split_once('-')) else {
        return false;
    };
    let named = !pid.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && !stamp.is_empty()
        && stamp.bytes().all(|b| b.is_ascii_hexdigit());
    named
        && path.is_dir()
        && std::fs::read_dir(path).is_ok_and(|entries| {
            entries.flatten().all(|e| {
                let n = e.file_name();
                let n = n.to_string_lossy();
                e.file_type().is_ok_and(|t| t.is_file()) && (n == LOCK_FILE || n.ends_with(".blk"))
            })
        })
}

/// Why the last block that should have gone to the disk cache stayed in RAM
/// (cleared by reading it).
pub fn take_error() -> Option<String> {
    LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Bytes of sample data held right now, by where it lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// In RAM (heap).
    pub heap_bytes: u64,
    /// In disk cache files (resident only while the OS keeps them so).
    pub disk_bytes: u64,
}

pub fn stats() -> Stats {
    Stats { heap_bytes: HEAP_BYTES.load(Ordering::Relaxed), disk_bytes: DISK_BYTES.load(Ordering::Relaxed) }
}

pub(crate) fn count_heap(bytes: usize, add: bool) {
    if add {
        HEAP_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
    } else {
        HEAP_BYTES.fetch_sub(bytes as u64, Ordering::Relaxed);
    }
}

fn current() -> Option<Arc<Session>> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// One run's folder in the cache, locked while the run lasts.
struct Session {
    parent: PathBuf,
    dir: PathBuf,
    /// Held (and locked) for as long as the session exists, so other runs
    /// know the folder is in use.
    lock: Option<File>,
    next: AtomicU64,
}

impl Session {
    fn create(parent: &Path) -> io::Result<Session> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = parent.join(format!("{SESSION_PREFIX}{}-{nanos:x}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let lock = File::create(dir.join(LOCK_FILE)).and_then(|f| {
            f.try_lock().map_err(io::Error::other)?;
            Ok(f)
        });
        match lock {
            Ok(lock) => Ok(Session { parent: parent.to_path_buf(), dir, lock: Some(lock), next: AtomicU64::new(0) }),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(e)
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.lock.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A block's samples in a memory-mapped cache file: channel after channel,
/// `len` native-endian `f32`s each.
pub(crate) struct DiskBlock {
    // Declared first so it's dropped (unmapped, and on Windows the file
    // closed and so deleted) before the session can go.
    map: Mmap,
    _session: Arc<Session>,
}

impl std::fmt::Debug for DiskBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DiskBlock({} bytes)", self.map.len())
    }
}

impl DiskBlock {
    /// Write `chans` (equal lengths) to a new cache file and map it. `None`
    /// if the cache is off, the block is small, or writing failed (then
    /// [`take_error`] says why).
    pub(crate) fn write(chans: &[&[f32]]) -> Option<DiskBlock> {
        let len = chans.first().map_or(0, |c| c.len());
        let bytes = len * chans.len() * size_of::<f32>();
        if bytes < MIN_DISK_BYTES {
            return None;
        }
        let session = current()?;
        let n = session.next.fetch_add(1, Ordering::Relaxed);
        let path = session.dir.join(format!("{n:08x}.blk"));
        match write_and_map(&path, chans) {
            Ok(map) => {
                DISK_BYTES.fetch_add(map.len() as u64, Ordering::Relaxed);
                Some(DiskBlock { map, _session: session })
            }
            Err(e) => {
                *LAST_ERROR.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(format!("Could not write to the disk cache in {}: {e}", session.parent.display()));
                None
            }
        }
    }

    /// Channel `ch` of a block `len` frames long.
    #[inline]
    pub(crate) fn chan(&self, ch: usize, len: usize) -> &[f32] {
        let bytes = &self.map[ch * len * size_of::<f32>()..(ch + 1) * len * size_of::<f32>()];
        // SAFETY: the mapping starts page-aligned and each channel starts at
        // a multiple of 4 bytes, so the pointer is aligned for f32; every bit
        // pattern is a valid f32; the bytes are in bounds (sliced above) and
        // the read-only mapping lives as long as `self`. The file is private
        // to this process (Windows: opened by us with delete-on-close; Unix:
        // unlinked) and never written again.
        unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<f32>(), len) }
    }

    /// Read one value per memory page in channel `ch`'s `range`, so the OS
    /// brings those pages into RAM now (on this thread) rather than when the
    /// audio thread reads them.
    pub(crate) fn touch(&self, ch: usize, len: usize, range: std::ops::Range<usize>) {
        const PAGE_FLOATS: usize = 4096 / size_of::<f32>();
        let c = self.chan(ch, len);
        let mut i = range.start;
        while i < range.end.min(len) {
            std::hint::black_box(c[i]);
            i += PAGE_FLOATS;
        }
        if range.end > range.start && range.end <= len {
            std::hint::black_box(c[range.end - 1]);
        }
    }
}

impl Drop for DiskBlock {
    fn drop(&mut self) {
        DISK_BYTES.fetch_sub(self.map.len() as u64, Ordering::Relaxed);
    }
}

fn write_and_map(path: &Path, chans: &[&[f32]]) -> io::Result<Mmap> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;
        const FILE_SHARE_DELETE: u32 = 4;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        opts.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    }
    let mut file = opts.open(path)?;
    let result = (|| {
        for c in chans {
            // SAFETY: any f32 slice is a valid byte slice of 4× the length.
            let bytes = unsafe { std::slice::from_raw_parts(c.as_ptr().cast::<u8>(), std::mem::size_of_val(*c)) };
            file.write_all(bytes)?;
        }
        // SAFETY: the file was just created by us (create_new) and is never
        // written again; nobody else can open it in a way that would change
        // it (Windows: it's delete-on-close; Unix: unlinked just below).
        unsafe { Mmap::map(&file) }
    })();
    #[cfg(not(windows))]
    {
        // Mapped (or failed): either way the name can go now. The mapping
        // keeps the data until it's unmapped, and nothing is left on disk
        // if the process dies.
        let _ = std::fs::remove_file(path);
    }
    // On Windows, dropping `file` here leaves the mapping's own handle as
    // the last one, so the file is deleted when the mapping goes (or now,
    // if mapping failed).
    drop(file);
    result
}
