//! macOS: input devices through Core Audio; system audio and applications
//! through Core Audio process taps (macOS 14.2 and later).
//!
//! **Devices** (`device:<device UID>`): an IOProc straight on the device
//! (`AudioDeviceCreateIOProcID` + `AudioDeviceStart`). Its buffers are the
//! device's virtual format (32-bit float, one interleaved buffer per
//! stream) at the device's nominal rate, which nothing converts on input,
//! so `logic::Converter` takes the first two channels, maps them to the
//! recording's channels and resamples (windowed sinc, realtime-safe) in
//! the IOProc itself.
//!
//! **System audio** (`system`) and **apps** (`app:<bundle id>`): a
//! `CATapDescription` (a stereo global tap leaving out FastEdit's own
//! process object, so FastEdit's playback isn't recorded; or a stereo
//! mixdown of the app's process objects), `AudioHardwareCreateProcessTap`,
//! then a private aggregate device holding only that tap (tap auto-start)
//! with an IOProc on it, converted the same way. Torn down in reverse:
//! stop, destroy the IOProc, destroy the aggregate, destroy the tap. An app
//! is all the processes `logic::owner_key` gives its bundle id (helpers
//! inside its bundle, XPC services it's responsible for); a monitor thread
//! re-checks them every second and updates the tap
//! (`kAudioTapPropertyDescription`, or a fresh tap if that's refused) when
//! a new helper starts playing or the app is restarted. An app that's
//! running but hasn't opened audio yet is waited for.
//!
//! The 14.2-only calls are looked up with `dlsym` (and `CATapDescription`
//! with `objc_getClass`), so FastEdit still launches on older macOS, where
//! `support()` says why system and app recording aren't there.
//!
//! **Permissions:** the microphone (`NSMicrophoneUsageDescription`, the
//! `com.apple.security.device.audio-input` entitlement) is checked with
//! `AVCaptureDevice authorizationStatusForMediaType:`; the system prompts
//! on first use. Taps need "System Audio Recording"
//! (`NSAudioCaptureUsageDescription`), which has no public status call: the
//! private `TCCAccessPreflight` is used when it's there, as AudioCap does.
//! Denied either way, the system just delivers silence, so the monitor
//! re-checks every two seconds and fails the source with a sentence saying
//! where to allow it.
//!
//! Written on Windows and only type-checked for macOS: see CLAUDE.md
//! ("Recording: macOS") for what's verified.

mod ffi;
mod logic;

use std::collections::HashMap;
use std::ffi::{CStr, c_int, c_void};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::{Capture, Error, Sink, SinkMaker, SourceId, SourceInfo, SourceKind, Support, failed, fallback_name};
use ffi::*;

const MIC_DENIED: &str = "FastEdit isn't allowed to use the microphone. Allow it in System Settings, under Privacy & Security, Microphone, then try again.";
const AUDIO_DENIED: &str = "FastEdit isn't allowed to record the sound of other apps. Allow it in System Settings, under Privacy & Security, Screen & System Audio Recording, then try again.";

/// Clock the tap's aggregate device from the default output device (as
/// Apple's AudioCap-style samples do) instead of the tap alone. Off: an
/// output device with inputs (AirPods, a USB interface) would then start
/// its microphone too. If a Mac shows the tap-only device never calls its
/// IOProc, turn this on.
const CLOCK_FROM_OUTPUT: bool = false;

/// How often the monitor threads look at their source.
const TICK: Duration = Duration::from_millis(250);

// ------------------------------------------------------------------ support

pub(crate) fn support() -> Support {
    let taps = taps().map(|_| ());
    Support { devices: Ok(()), system: taps.clone(), apps: taps }
}

/// The process-tap calls, or why there are none.
fn taps() -> Result<Taps, String> {
    let new_enough = os_version().is_some_and(logic::taps_supported);
    match Taps::get() {
        Some(t) if new_enough && !class(c"CATapDescription").is_null() => Ok(t),
        _ => Err(logic::TAPS_NEED.to_string()),
    }
}

/// `kern.osproductversion`, "14.2.1".
fn os_version() -> Option<(u32, u32, u32)> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: a NUL-terminated name, a buffer and its length.
    let r = unsafe {
        sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr() as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return None;
    }
    let s = CStr::from_bytes_until_nul(&buf[..len.min(buf.len())]).ok()?.to_str().ok()?;
    logic::parse_version(s)
}

// ----------------------------------------------------------- property access

fn addr(selector: u32, scope: u32) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress { mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain }
}

/// A fixed-size property (`T` plain data), with an optional qualifier.
fn get<T: Copy>(obj: AudioObjectID, selector: u32, scope: u32, qualifier: Option<&[u8]>) -> Result<T, OSStatus> {
    let a = addr(selector, scope);
    let mut v = std::mem::MaybeUninit::<T>::zeroed();
    let mut size = std::mem::size_of::<T>() as u32;
    let (qs, qp) = qualifier.map_or((0, std::ptr::null()), |q| (q.len() as u32, q.as_ptr() as *const c_void));
    // SAFETY: room for one `T`; the HAL writes at most `size` bytes.
    let st = unsafe { AudioObjectGetPropertyData(obj, &a, qs, qp, &mut size, v.as_mut_ptr() as *mut c_void) };
    if st != noErr {
        return Err(st);
    }
    if size as usize != std::mem::size_of::<T>() {
        return Err(-1);
    }
    // SAFETY: zeroed, then fully written by the HAL (size checked).
    Ok(unsafe { v.assume_init() })
}

fn get_u32(obj: AudioObjectID, selector: u32, scope: u32) -> Option<u32> {
    get::<u32>(obj, selector, scope, None).ok()
}

fn get_f64(obj: AudioObjectID, selector: u32, scope: u32) -> Option<f64> {
    get::<f64>(obj, selector, scope, None).ok()
}

/// A CFString property (returned retained: ours to release).
fn get_string(obj: AudioObjectID, selector: u32, scope: u32) -> Option<String> {
    let s = Cf(get::<CFStringRef>(obj, selector, scope, None).ok()?);
    // SAFETY: null or a live CFString we now own.
    let text = unsafe { string_of(s.0) };
    Some(text)
}

/// The size in bytes of a variable-size property.
fn data_size(obj: AudioObjectID, selector: u32, scope: u32) -> Result<u32, OSStatus> {
    let a = addr(selector, scope);
    let mut size = 0u32;
    // SAFETY: plain out parameter.
    let st = unsafe { AudioObjectGetPropertyDataSize(obj, &a, 0, std::ptr::null(), &mut size) };
    if st != noErr { Err(st) } else { Ok(size) }
}

/// An array-of-`AudioObjectID` property (device list, stream list, process
/// objects).
fn get_ids(obj: AudioObjectID, selector: u32, scope: u32) -> Result<Vec<AudioObjectID>, OSStatus> {
    let size = data_size(obj, selector, scope)?;
    let mut v = vec![0 as AudioObjectID; size as usize / std::mem::size_of::<AudioObjectID>()];
    if v.is_empty() {
        return Ok(v);
    }
    let a = addr(selector, scope);
    let mut size = (v.len() * std::mem::size_of::<AudioObjectID>()) as u32;
    // SAFETY: room for `size` bytes.
    let st =
        unsafe { AudioObjectGetPropertyData(obj, &a, 0, std::ptr::null(), &mut size, v.as_mut_ptr() as *mut c_void) };
    if st != noErr {
        return Err(st);
    }
    v.truncate(size as usize / std::mem::size_of::<AudioObjectID>());
    Ok(v)
}

/// Whether a stream format is one the IOProc can read (32-bit float PCM).
fn readable(f: &AudioStreamBasicDescription) -> bool {
    f.mFormatID == kAudioFormatLinearPCM && f.mFormatFlags & kAudioFormatFlagIsFloat != 0 && f.mBitsPerChannel == 32
}

// ------------------------------------------------------------------ devices

struct Device {
    id: AudioObjectID,
    uid: String,
    name: String,
}

/// Devices with input streams (not our own tap devices).
fn input_devices() -> Result<Vec<Device>, Error> {
    let ids = get_ids(kAudioObjectSystemObject, kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal)
        .map_err(|st| failed(format!("The list of audio devices could not be read (Core Audio error {}).", logic::status_text(st))))?;
    let mut out = Vec::new();
    for id in ids {
        let streams = get_ids(id, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput).unwrap_or_default();
        if streams.is_empty() {
            continue;
        }
        let Some(uid) = get_string(id, kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal) else { continue };
        if uid.is_empty() || logic::is_own_aggregate(&uid) {
            continue;
        }
        let name = get_string(id, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal)
            .and_then(|n| logic::clean_name(&n))
            .unwrap_or_else(|| uid.clone());
        out.push(Device { id, uid, name });
    }
    Ok(out)
}

// --------------------------------------------------------- processes / apps

/// What `NSRunningApplication` says about a process.
struct AppInfo {
    regular: bool,
    bundle: String,
    name: String,
}

fn running_app(pid: i32) -> Option<AppInfo> {
    if pid <= 0 {
        return None;
    }
    with_pool(|| {
        let cls = class(c"NSRunningApplication");
        if cls.is_null() {
            return None;
        }
        // SAFETY: NSRunningApplication's class method and properties; the
        // returned objects are autoreleased into this pool.
        unsafe {
            let app = send_i32(cls, c"runningApplicationWithProcessIdentifier:", pid);
            if app.is_null() {
                return None;
            }
            Some(AppInfo {
                regular: send0_int(app, c"activationPolicy") == NSApplicationActivationPolicyRegular,
                bundle: string_of(send0(app, c"bundleIdentifier")),
                name: string_of(send0(app, c"localizedName")),
            })
        }
    })
}

/// The name of a running app with this bundle id, and whether one runs.
fn running_bundle(bundle: &str) -> (bool, Option<String>) {
    if bundle.is_empty() {
        return (false, None);
    }
    with_pool(|| {
        let cls = class(c"NSRunningApplication");
        if cls.is_null() {
            return (false, None);
        }
        let b = cf_string(bundle);
        // SAFETY: NSRunningApplication's class method returns an
        // (autoreleased) NSArray; `count` and `firstObject` are NSArray's.
        unsafe {
            let arr = send1(cls, c"runningApplicationsWithBundleIdentifier:", b.0);
            if arr.is_null() || send0_int(arr, c"count") <= 0 {
                return (false, None);
            }
            let first = send0(arr, c"firstObject");
            let name = if first.is_null() { None } else { logic::clean_name(&string_of(send0(first, c"localizedName"))) };
            (true, name)
        }
    })
}

/// FastEdit's own bundle id ("" when not run from its app bundle).
fn own_bundle() -> String {
    with_pool(|| {
        let cls = class(c"NSRunningApplication");
        if cls.is_null() {
            return String::new();
        }
        // SAFETY: NSRunningApplication's class method and property.
        unsafe {
            let me = send0(cls, c"currentApplication");
            if me.is_null() { String::new() } else { string_of(send0(me, c"bundleIdentifier")) }
        }
    })
}

/// A process's executable path ("" if it can't be read).
fn pid_path(pid: i32) -> String {
    let mut buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
    // SAFETY: a buffer and its size.
    let n = unsafe { proc_pidpath(pid as c_int, buf.as_mut_ptr() as *mut c_void, buf.len() as u32) };
    if n <= 0 {
        return String::new();
    }
    buf.truncate(n as usize);
    String::from_utf8_lossy(&buf).into_owned()
}

/// The bundle id of the bundle at `path`.
fn bundle_id_at(path: &str) -> Option<String> {
    // SAFETY: CF Create-rule objects, released by `Cf`; the identifier is
    // Get-rule (owned by the bundle) and copied out before the bundle goes.
    unsafe {
        let url = Cf(CFURLCreateFromFileSystemRepresentation(std::ptr::null(), path.as_ptr(), path.len() as CFIndex, 1));
        if url.is_null() {
            return None;
        }
        let bundle = Cf(CFBundleCreate(std::ptr::null(), url.0));
        if bundle.is_null() {
            return None;
        }
        let id = string_of(CFBundleGetIdentifier(bundle.0));
        (!id.is_empty()).then_some(id)
    }
}

/// The process the system holds responsible for `pid` (a private call in
/// libSystem; `None` where it isn't, or when that's the process itself).
fn responsible_pid(pid: i32) -> Option<i32> {
    type F = unsafe extern "C" fn(c_int) -> c_int;
    static FUNC: OnceLock<Option<F>> = OnceLock::new();
    let f = (*FUNC.get_or_init(|| {
        // SAFETY: a lookup by name; when found it is `pid_t f(pid_t)`.
        let p = unsafe { dlsym(RTLD_DEFAULT, c"responsibility_get_pid_responsible_for_pid".as_ptr()) };
        // SAFETY: as above.
        (!p.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, F>(p) })
    }))?;
    // SAFETY: takes and returns a pid.
    let r = unsafe { f(pid) };
    (r > 0 && r != pid).then_some(r)
}

/// The owner key (`logic::owner_key`) of a process.
fn owner_of(pid: i32, bundle: &str) -> String {
    let path = pid_path(pid);
    let me = running_app(pid);
    let regular = me.as_ref().is_some_and(|a| a.regular);
    let own_bundle = if bundle.is_empty() { me.map(|a| a.bundle).unwrap_or_default() } else { bundle.to_string() };
    let outer = logic::outermost_app(&path).and_then(bundle_id_at);
    let responsible = if outer.is_none() && !regular {
        responsible_pid(pid).and_then(|r| {
            running_app(r)
                .map(|a| a.bundle)
                .filter(|b| !b.is_empty())
                .or_else(|| logic::outermost_app(&pid_path(r)).and_then(bundle_id_at))
        })
    } else {
        None
    };
    logic::owner_key(&logic::ProcFacts {
        bundle_id: &own_bundle,
        exe_path: &path,
        regular_app: regular,
        outer_app_bundle: outer.as_deref(),
        responsible_bundle: responsible.as_deref(),
    })
}

/// A process Core Audio knows about.
struct Proc {
    obj: AudioObjectID,
    pid: i32,
    bundle: String,
    owner: String,
    playing: bool,
}

/// Every process object, with owners (cached by object and pid: working
/// them out takes a few calls each).
fn processes(cache: &mut HashMap<(AudioObjectID, i32), String>) -> Vec<Proc> {
    let objs = get_ids(kAudioObjectSystemObject, kAudioHardwarePropertyProcessObjectList, kAudioObjectPropertyScopeGlobal)
        .unwrap_or_default();
    let mut out = Vec::with_capacity(objs.len());
    for obj in objs {
        let Some(pid) = get_u32(obj, kAudioProcessPropertyPID, kAudioObjectPropertyScopeGlobal) else { continue };
        let pid = pid as i32;
        let bundle = get_string(obj, kAudioProcessPropertyBundleID, kAudioObjectPropertyScopeGlobal).unwrap_or_default();
        let playing = get_u32(obj, kAudioProcessPropertyIsRunningOutput, kAudioObjectPropertyScopeGlobal).unwrap_or(0) != 0;
        let owner = cache.entry((obj, pid)).or_insert_with(|| owner_of(pid, &bundle)).clone();
        out.push(Proc { obj, pid, bundle, owner, playing });
    }
    cache.retain(|k, _| out.iter().any(|p| (p.obj, p.pid) == *k));
    out
}

/// An app's name as shown and spoken.
fn app_name(key: &str, pid: Option<i32>) -> String {
    running_bundle(key)
        .1
        .or_else(|| pid.and_then(running_app).and_then(|a| logic::clean_name(&a.name)))
        .unwrap_or_else(|| fallback_name(&SourceId::app(key)))
}

/// FastEdit's own process object (`kAudioObjectUnknown` before it has
/// touched audio).
fn own_process_object() -> AudioObjectID {
    let pid = std::process::id() as i32;
    get::<AudioObjectID>(
        kAudioObjectSystemObject,
        kAudioHardwarePropertyTranslatePIDToProcessObject,
        kAudioObjectPropertyScopeGlobal,
        Some(&pid.to_ne_bytes()),
    )
    .unwrap_or(kAudioObjectUnknown)
}

// ------------------------------------------------------------------ sources

pub(crate) fn sources() -> Result<Vec<SourceInfo>, Error> {
    let default_in =
        get_u32(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultInputDevice, kAudioObjectPropertyScopeGlobal)
            .unwrap_or(kAudioObjectUnknown);
    let mut v: Vec<SourceInfo> = input_devices()?
        .into_iter()
        .map(|d| SourceInfo { id: SourceId::device(&d.uid), name: d.name, kind: SourceKind::Device, default: d.id == default_in })
        .collect();
    if taps().is_ok() {
        v.push(SourceInfo { id: SourceId::system(), name: "System audio".into(), kind: SourceKind::System, default: false });
        let me = std::process::id() as i32;
        let mine = own_bundle();
        let mut seen: Vec<String> = Vec::new();
        for p in processes(&mut HashMap::new()) {
            if !p.playing || p.pid == me || p.owner.is_empty() {
                continue;
            }
            if !mine.is_empty() && p.owner.eq_ignore_ascii_case(&mine) {
                continue;
            }
            if seen.iter().any(|s| s.eq_ignore_ascii_case(&p.owner)) {
                continue;
            }
            seen.push(p.owner.clone());
            let name = app_name(&p.owner, Some(p.pid));
            v.push(SourceInfo { id: SourceId::app(&p.owner), name, kind: SourceKind::App, default: false });
        }
    }
    Ok(v)
}

// ------------------------------------------------------------------ capture

/// What the IOProc owns: the sink and the converter. Lives in a `Box` whose
/// pointer is the IOProc's client data; taken back after the IOProc is
/// destroyed (and reused if a tap is rebuilt).
struct Ctx {
    sink: Sink,
    conv: logic::Converter,
    /// The input rate the monitor last saw (f64 bits).
    rate: Arc<AtomicU64>,
    applied: u64,
    /// Leading buffers to skip (the clock device's own inputs, see
    /// `CLOCK_FROM_OUTPUT`).
    skip: usize,
}

impl Ctx {
    fn new(maker: &SinkMaker, rate: &Arc<AtomicU64>) -> Box<Ctx> {
        let r = f64::from_bits(rate.load(Ordering::Relaxed));
        Box::new(Ctx {
            sink: maker.sink(),
            conv: logic::Converter::new(r, maker.rate() as f64, maker.channels()),
            rate: rate.clone(),
            applied: rate.load(Ordering::Relaxed),
            skip: 0,
        })
    }

    /// Set the input rate before starting (not on the audio thread).
    fn prepare(&mut self, rate: f64, skip: usize) {
        self.rate.store(rate.to_bits(), Ordering::Relaxed);
        self.applied = rate.to_bits();
        self.conv.set_in_rate(rate);
        self.skip = skip;
    }

    /// One IOProc call. No locks, no allocation.
    ///
    /// # Safety
    /// `input` is the HAL's live buffer list.
    unsafe fn run(&mut self, input: *const AudioBufferList) {
        let want = self.rate.load(Ordering::Relaxed);
        if want != self.applied {
            self.applied = want;
            self.conv.set_in_rate(f64::from_bits(want));
        }
        // SAFETY: the HAL's list, `mNumberBuffers` long; the pointer to
        // the array comes from the raw list pointer, not a reference to the
        // one-element declaration.
        let (n, first) = unsafe { ((*input).mNumberBuffers as usize, std::ptr::addr_of!((*input).mBuffers) as *const AudioBuffer) };
        let mut bufs: [(&[f32], usize); 2] = [(&[], 0), (&[], 0)];
        let mut used = 0;
        let mut have = 0;
        for i in self.skip.min(n)..n {
            if used == bufs.len() || have >= 2 {
                break;
            }
            // SAFETY: `i < n`.
            let b = unsafe { &*first.add(i) };
            let ch = b.mNumberChannels as usize;
            if b.mData.is_null() || ch == 0 {
                continue;
            }
            // SAFETY: the HAL's buffer of `mDataByteSize` bytes of f32
            // samples (the format was checked to be 32-bit float).
            let data = unsafe { std::slice::from_raw_parts(b.mData as *const f32, b.mDataByteSize as usize / 4) };
            bufs[used] = (data, ch);
            used += 1;
            have += ch;
        }
        let sink = &mut self.sink;
        self.conv.process(&bufs[..used], &mut |d| sink.write(d));
    }
}

unsafe extern "C" fn io_proc(
    _device: AudioObjectID,
    _now: *const AudioTimeStamp,
    input: *const AudioBufferList,
    _input_time: *const AudioTimeStamp,
    _output: *mut AudioBufferList,
    _output_time: *const AudioTimeStamp,
    client: *mut c_void,
) -> OSStatus {
    if client.is_null() || input.is_null() {
        return noErr;
    }
    // SAFETY: `client` is the `Ctx` handed to `AudioDeviceCreateIOProcID`,
    // alive until the IOProc is destroyed, and only this thread touches it.
    let ctx = unsafe { &mut *(client as *mut Ctx) };
    // A panic must not unwind into Core Audio (it would abort); there is
    // none to expect, but keep the device thread alive regardless.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { ctx.run(input) }));
    noErr
}

/// An IOProc running on a device.
struct Io {
    dev: AudioObjectID,
    proc_id: AudioDeviceIOProcID,
    ctx: *mut Ctx,
}

// SAFETY: the raw pointers are the HAL's IOProc id and our boxed `Ctx`,
// which only the IOProc uses while running; `Io` is moved to the monitor
// thread once, which stops it.
unsafe impl Send for Io {}

impl Io {
    fn start(dev: AudioObjectID, ctx: Box<Ctx>) -> Result<Io, (OSStatus, Box<Ctx>)> {
        let raw = Box::into_raw(ctx);
        let mut proc_id: AudioDeviceIOProcID = std::ptr::null_mut();
        // SAFETY: a live device, our callback and its context.
        let st = unsafe { AudioDeviceCreateIOProcID(dev, io_proc, raw as *mut c_void, &mut proc_id) };
        if st != noErr || proc_id.is_null() {
            // SAFETY: never handed out.
            return Err((if st == noErr { -1 } else { st }, unsafe { Box::from_raw(raw) }));
        }
        // SAFETY: the IOProc just created.
        let st = unsafe { AudioDeviceStart(dev, proc_id) };
        if st != noErr {
            // SAFETY: not started, so not running; destroy, then the
            // context is ours again.
            unsafe { AudioDeviceDestroyIOProcID(dev, proc_id) };
            return Err((st, unsafe { Box::from_raw(raw) }));
        }
        Ok(Io { dev, proc_id, ctx: raw })
    }

    /// Stop and destroy the IOProc; the context comes back.
    fn stop(self) -> Box<Ctx> {
        let me = std::mem::ManuallyDrop::new(self);
        // SAFETY: called once (`me` is never dropped); see `halt`.
        unsafe { me.halt() }
    }

    /// # Safety
    /// Only once. Called on our own thread (not the IOProc's), so Stop
    /// waits for a running call to finish; once DestroyIOProcID returns the
    /// HAL won't call it again and the context is ours.
    unsafe fn halt(&self) -> Box<Ctx> {
        unsafe {
            AudioDeviceStop(self.dev, self.proc_id);
            AudioDeviceDestroyIOProcID(self.dev, self.proc_id);
            Box::from_raw(self.ctx)
        }
    }
}

impl Drop for Io {
    fn drop(&mut self) {
        // SAFETY: `stop` (the other caller) never lets an `Io` drop.
        drop(unsafe { self.halt() });
    }
}

/// Stop signal for a monitor thread.
struct Stop {
    stopped: Mutex<bool>,
    cv: Condvar,
}

impl Stop {
    fn new() -> Arc<Stop> {
        Arc::new(Stop { stopped: Mutex::new(false), cv: Condvar::new() })
    }

    /// Wait up to `d`; true once stopped.
    fn wait(&self, d: Duration) -> bool {
        let Ok(g) = self.stopped.lock() else { return true };
        if *g {
            return true;
        }
        match self.cv.wait_timeout(g, d) {
            Ok((g, _)) => *g,
            Err(_) => true,
        }
    }

    fn stop(&self) {
        if let Ok(mut g) = self.stopped.lock() {
            *g = true;
        }
        self.cv.notify_all();
    }
}

/// A running capture: its monitor thread owns the Core Audio objects and
/// tears them down when told to stop.
struct MacCapture {
    stop: Arc<Stop>,
    thread: Option<JoinHandle<()>>,
}

impl Capture for MacCapture {}

impl Drop for MacCapture {
    fn drop(&mut self) {
        self.stop.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn spawn(name: &str, f: impl FnOnce(Arc<Stop>) + Send + 'static) -> Result<Box<dyn Capture>, Error> {
    let stop = Stop::new();
    let s = stop.clone();
    let thread = std::thread::Builder::new()
        .name(format!("fastedit-record-{name}"))
        .spawn(move || f(s))
        .map_err(|e| failed(format!("The recording could not start: {e}.")))?;
    Ok(Box::new(MacCapture { stop, thread: Some(thread) }))
}

pub(crate) fn open(id: &SourceId, name: &str, maker: SinkMaker) -> Result<Box<dyn Capture>, Error> {
    match id.kind() {
        Some(SourceKind::Device) => open_device(id.key(), name, maker),
        Some(SourceKind::System) => open_tap(Target::System, name, maker),
        Some(SourceKind::App) => open_tap(Target::App(id.key().to_string()), name, maker),
        None => Err(failed("FastEdit doesn't know this kind of source.")),
    }
}

// ------------------------------------------------------------ device capture

/// `AVCaptureDevice`'s microphone permission (Authorized when it can't be
/// asked).
fn mic_status() -> isize {
    with_pool(|| {
        let cls = class(c"AVCaptureDevice");
        // SAFETY: AVCaptureDevice's class methods; `AVMediaTypeAudio` is
        // AVFoundation's constant NSString.
        unsafe {
            if cls.is_null() || !responds(cls, c"authorizationStatusForMediaType:") {
                return AVAuthorizationStatusAuthorized;
            }
            send1_int(cls, c"authorizationStatusForMediaType:", AVMediaTypeAudio)
        }
    })
}

fn mic_denied() -> bool {
    let s = mic_status();
    s == AVAuthorizationStatusDenied || s == AVAuthorizationStatusRestricted
}

fn open_device(uid: &str, name: &str, maker: SinkMaker) -> Result<Box<dyn Capture>, Error> {
    let dev = input_devices()?
        .into_iter()
        .find(|d| d.uid == uid)
        .ok_or_else(|| failed(format!("{name} isn't connected.")))?;
    if mic_denied() {
        return Err(failed(MIC_DENIED));
    }
    let streams = get_ids(dev.id, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput).unwrap_or_default();
    for s in &streams {
        match get::<AudioStreamBasicDescription>(*s, kAudioStreamPropertyVirtualFormat, kAudioObjectPropertyScopeGlobal, None) {
            Ok(f) if readable(&f) => {}
            Ok(_) => return Err(failed(format!("{name} gives audio in a form FastEdit can't read."))),
            Err(st) => {
                return Err(failed(format!("{name} could not be opened (Core Audio error {}).", logic::status_text(st))));
            }
        }
    }
    let rate = get_f64(dev.id, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal)
        .filter(|r| *r > 0.0)
        .ok_or_else(|| failed(format!("{name} could not be opened: its sample rate could not be read.")))?;
    let rate_cell = Arc::new(AtomicU64::new(rate.to_bits()));
    let mut ctx = Ctx::new(&maker, &rate_cell);
    ctx.prepare(rate, 0);
    let io = Io::start(dev.id, ctx)
        .map_err(|(st, _)| failed(format!("{name} could not start recording (Core Audio error {}).", logic::status_text(st))))?;
    let dev_id = dev.id;
    let name = name.to_string();
    spawn("device", move |stop| {
        let mut tick = 0u32;
        while !stop.wait(TICK) {
            tick = tick.wrapping_add(1);
            let alive = get_u32(dev_id, kAudioDevicePropertyDeviceIsAlive, kAudioObjectPropertyScopeGlobal);
            if alive == Some(0) {
                maker.fail(format!("{name} was disconnected."));
                break;
            }
            if let Some(r) = get_f64(dev_id, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal)
                && r > 0.0
            {
                rate_cell.store(r.to_bits(), Ordering::Relaxed);
            }
            if tick.is_multiple_of(8) && mic_denied() {
                maker.fail(MIC_DENIED);
                break;
            }
        }
        drop(io.stop());
    })
}

// --------------------------------------------------------------- tap capture

#[derive(Clone)]
enum Target {
    /// Everything but FastEdit.
    System,
    /// One app, by owner key (bundle id).
    App(String),
}

/// Whether "System Audio Recording" has been refused, as far as can be told
/// (the private `TCCAccessPreflight`; false when it isn't there).
fn audio_capture_denied() -> bool {
    type F = unsafe extern "C" fn(CFStringRef, CFDictionaryRef) -> c_int;
    static FUNC: OnceLock<Option<F>> = OnceLock::new();
    let Some(f) = *FUNC.get_or_init(|| {
        // SAFETY: loading a system framework and looking up a symbol; when
        // found it is `int TCCAccessPreflight(CFStringRef, CFDictionaryRef)`.
        unsafe {
            let h = dlopen(c"/System/Library/PrivateFrameworks/TCC.framework/Versions/A/TCC".as_ptr(), RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            let p = dlsym(h, c"TCCAccessPreflight".as_ptr());
            (!p.is_null()).then(|| std::mem::transmute::<*mut c_void, F>(p))
        }
    }) else {
        return false;
    };
    let service = cf_string("kTCCServiceAudioCapture");
    // SAFETY: a live CFString and no options. 0 = allowed, 1 = denied,
    // anything else = not decided yet.
    unsafe { f(service.0, std::ptr::null()) == 1 }
}

/// The process objects a target's tap should list (sorted): the app's, or
/// for system audio FastEdit's own (to leave out).
fn wanted(target: &Target, cache: &mut HashMap<(AudioObjectID, i32), String>) -> Vec<AudioObjectID> {
    let mut v: Vec<AudioObjectID> = match target {
        Target::System => {
            let me = own_process_object();
            if me == kAudioObjectUnknown { Vec::new() } else { vec![me] }
        }
        Target::App(key) => processes(cache)
            .into_iter()
            .filter(|p| logic::belongs(key, &p.owner, &p.bundle))
            .map(|p| p.obj)
            .collect(),
    };
    v.sort_unstable();
    v.dedup();
    v
}

/// A new `CATapDescription` (+1) for the target and process objects.
fn make_description(target: &Target, procs: &[AudioObjectID]) -> Option<Cf> {
    with_pool(|| {
        let cls = class(c"CATapDescription");
        if cls.is_null() {
            return None;
        }
        let nums: Vec<Cf> = procs.iter().map(|&p| cf_i32(p as i32)).collect();
        let arr = cf_array(&nums.iter().map(|n| n.0).collect::<Vec<_>>());
        let init: &CStr = match target {
            Target::System => c"initStereoGlobalTapButExcludeProcesses:",
            Target::App(_) => c"initStereoMixdownOfProcesses:",
        };
        // SAFETY: CATapDescription's initialisers take an NSArray of
        // NSNumbers (CFArray / CFNumber are toll-free bridged); alloc +
        // init gives us one reference. `name` and the private flag are
        // properties (the flag's setter is `setPrivateTap:` in the header
        // as we know it; `setPrivate:` is tried too, and neither is
        // required: the aggregate device is private either way).
        unsafe {
            let obj = send0(cls, c"alloc");
            if obj.is_null() {
                return None;
            }
            let desc = send1(obj, init, arr.0);
            if desc.is_null() {
                return None;
            }
            let name = cf_string("FastEdit recording");
            send1(desc, c"setName:", name.0);
            for setter in [c"setPrivateTap:", c"setPrivate:"] {
                if responds(desc, setter) {
                    send_bool(desc, setter, true);
                    break;
                }
            }
            Some(Cf(desc))
        }
    })
}

/// A tap, its private aggregate device and the IOProc on it.
struct TapSession {
    taps: Taps,
    tap: AudioObjectID,
    desc: Cf,
    agg: AudioObjectID,
    io: Option<Io>,
    /// The process objects in the description.
    procs: Vec<AudioObjectID>,
}

impl TapSession {
    fn create(
        taps: Taps,
        target: &Target,
        procs: Vec<AudioObjectID>,
        mut ctx: Box<Ctx>,
        name: &str,
    ) -> Result<TapSession, (Error, Box<Ctx>)> {
        let fail = |what: &str, st: OSStatus| {
            failed(format!(
                "{name} could not be recorded: {what} (Core Audio error {}). If FastEdit isn't allowed to record the sound of other apps, allow it in System Settings, under Privacy & Security, Screen & System Audio Recording.",
                logic::status_text(st)
            ))
        };
        let Some(desc) = make_description(target, &procs) else {
            return Err((failed(format!("{name} could not be recorded: the system refused the tap description.")), ctx));
        };
        let mut tap = kAudioObjectUnknown;
        // SAFETY: a live CATapDescription and an out parameter.
        let st = unsafe { (taps.create)(desc.0 as Id, &mut tap) };
        if st != noErr || tap == kAudioObjectUnknown {
            return Err((fail("the tap could not be made", st), ctx));
        }
        // From here on, `session` cleans up whatever has been made.
        let mut session = TapSession { taps, tap, desc, agg: kAudioObjectUnknown, io: None, procs };
        let tap_uid = get_string(tap, kAudioTapPropertyUID, kAudioObjectPropertyScopeGlobal).unwrap_or_else(|| {
            // SAFETY: CATapDescription's `UUID` (an NSUUID) and NSUUID's
            // `UUIDString`, autoreleased into the pool.
            with_pool(|| unsafe {
                let u = send0(session.desc.0 as Id, c"UUID");
                if u.is_null() { String::new() } else { string_of(send0(u, c"UUIDString")) }
            })
        });
        if tap_uid.is_empty() {
            session.teardown();
            return Err((fail("the tap has no identifier", -1), ctx));
        }
        let format =
            get::<AudioStreamBasicDescription>(tap, kAudioTapPropertyFormat, kAudioObjectPropertyScopeGlobal, None).ok();
        if format.as_ref().is_some_and(|f| !readable(f)) {
            session.teardown();
            return Err((failed(format!("{name} gives audio in a form FastEdit can't read.")), ctx));
        }

        // The private aggregate device that runs the tap.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let uid = cf_string(&logic::aggregate_uid(std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
        let dev_name = cf_string("FastEdit recording");
        let tap_uid_cf = cf_string(&tap_uid);
        // SAFETY: CF's constant boolean.
        let yes = unsafe { kCFBooleanTrue };
        let sub_tap = cf_dict(&[(kAudioSubTapUIDKey, tap_uid_cf.0), (kAudioSubTapDriftCompensationKey, yes)]);
        let tap_list = cf_array(&[sub_tap.0]);
        let one = cf_i32(1);
        let zero = cf_i32(0);
        let mut pairs: Vec<(&str, CFTypeRef)> = vec![
            (kAudioAggregateDeviceUIDKey, uid.0),
            (kAudioAggregateDeviceNameKey, dev_name.0),
            (kAudioAggregateDeviceIsPrivateKey, one.0),
            (kAudioAggregateDeviceIsStackedKey, zero.0),
            (kAudioAggregateDeviceTapAutoStartKey, yes),
            (kAudioAggregateDeviceTapListKey, tap_list.0),
        ];
        // Optionally clocked by the default output (see CLOCK_FROM_OUTPUT).
        let mut skip = 0;
        let out_dev = get_u32(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultSystemOutputDevice, kAudioObjectPropertyScopeGlobal);
        let out_uid = out_dev.and_then(|d| get_string(d, kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal));
        let (out_uid_cf, sub_dev, sub_list);
        if CLOCK_FROM_OUTPUT && let (Some(d), Some(u)) = (out_dev, out_uid.as_deref()) {
            out_uid_cf = cf_string(u);
            sub_dev = cf_dict(&[("uid", out_uid_cf.0)]);
            sub_list = cf_array(&[sub_dev.0]);
            pairs.push(("master", out_uid_cf.0));
            pairs.push(("subdevices", sub_list.0));
            // Its input streams come first in the IOProc's buffers.
            skip = get_ids(d, kAudioDevicePropertyStreams, kAudioObjectPropertyScopeInput).map_or(0, |s| s.len());
        }
        let dict = cf_dict(&pairs);
        let mut agg = kAudioObjectUnknown;
        // SAFETY: a live dictionary and an out parameter.
        let st = unsafe { AudioHardwareCreateAggregateDevice(dict.0, &mut agg) };
        if st != noErr || agg == kAudioObjectUnknown {
            session.teardown();
            return Err((fail("the recording device could not be made", st), ctx));
        }
        session.agg = agg;

        let rate = get_f64(agg, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal)
            .filter(|r| *r > 0.0)
            .or(format.map(|f| f.mSampleRate).filter(|r| *r > 0.0))
            .unwrap_or(48000.0);
        ctx.prepare(rate, skip);
        match Io::start(agg, ctx) {
            Ok(io) => {
                session.io = Some(io);
                Ok(session)
            }
            Err((st, ctx)) => {
                session.teardown();
                Err((fail("the recording could not start", st), ctx))
            }
        }
    }

    /// The input rate now (the aggregate's, which follows the tap).
    fn rate(&self) -> Option<f64> {
        get_f64(self.agg, kAudioDevicePropertyNominalSampleRate, kAudioObjectPropertyScopeGlobal)
            .filter(|r| *r > 0.0)
            .or_else(|| {
                get::<AudioStreamBasicDescription>(self.tap, kAudioTapPropertyFormat, kAudioObjectPropertyScopeGlobal, None)
                    .ok()
                    .map(|f| f.mSampleRate)
                    .filter(|r| *r > 0.0)
            })
    }

    /// Change which processes the tap takes, in place. False if refused.
    fn set_processes(&mut self, procs: &[AudioObjectID]) -> bool {
        let nums: Vec<Cf> = procs.iter().map(|&p| cf_i32(p as i32)).collect();
        let arr = cf_array(&nums.iter().map(|n| n.0).collect::<Vec<_>>());
        let a = addr(kAudioTapPropertyDescription, kAudioObjectPropertyScopeGlobal);
        let desc = self.desc.0;
        // SAFETY: CATapDescription's `processes` setter with an NSArray of
        // NSNumbers; then the tap's description property, whose data is
        // the description object pointer.
        let st = with_pool(|| unsafe {
            send1(desc as Id, c"setProcesses:", arr.0);
            AudioObjectSetPropertyData(
                self.tap,
                &a,
                0,
                std::ptr::null(),
                std::mem::size_of::<CFTypeRef>() as u32,
                &desc as *const CFTypeRef as *const c_void,
            )
        });
        if st == noErr {
            self.procs = procs.to_vec();
        }
        st == noErr
    }

    /// Stop and destroy everything, in reverse; the IOProc's context comes
    /// back. (`desc` is released as `self` drops.)
    fn teardown(mut self) -> Option<Box<Ctx>> {
        self.destroy()
    }

    fn destroy(&mut self) -> Option<Box<Ctx>> {
        let ctx = self.io.take().map(Io::stop);
        // SAFETY: our own aggregate device and tap, no longer running; each
        // destroyed once (the ids are cleared).
        unsafe {
            if self.agg != kAudioObjectUnknown {
                AudioHardwareDestroyAggregateDevice(self.agg);
                self.agg = kAudioObjectUnknown;
            }
            if self.tap != kAudioObjectUnknown {
                (self.taps.destroy)(self.tap);
                self.tap = kAudioObjectUnknown;
            }
        }
        ctx
    }
}

impl Drop for TapSession {
    fn drop(&mut self) {
        drop(self.destroy());
    }
}

// SAFETY: `desc` is only touched by whichever thread holds the session (the
// opener, then the monitor); `Io` is Send.
unsafe impl Send for TapSession {}

fn open_tap(target: Target, name: &str, maker: SinkMaker) -> Result<Box<dyn Capture>, Error> {
    let taps = taps().map_err(Error::NotSupported)?;
    if audio_capture_denied() {
        return Err(failed(AUDIO_DENIED));
    }
    let mut cache = HashMap::new();
    let procs = wanted(&target, &mut cache);
    if let Target::App(key) = &target
        && procs.is_empty()
        && !running_bundle(key).0
    {
        return Err(failed(format!("{name} isn't running.")));
    }
    let rate_cell = Arc::new(AtomicU64::new((maker.rate() as f64).to_bits()));
    let ctx = Ctx::new(&maker, &rate_cell);
    // An app that's running but hasn't opened audio yet: wait for it.
    let (mut session, mut spare) = if procs.is_empty() && matches!(target, Target::App(_)) {
        (None, Some(ctx))
    } else {
        match TapSession::create(taps, &target, procs, ctx, name) {
            Ok(s) => (Some(s), None),
            Err((e, _)) => return Err(e),
        }
    };
    let name = name.to_string();
    spawn("tap", move |stop| {
        let mut tick = 0u32;
        while !stop.wait(TICK) {
            tick = tick.wrapping_add(1);
            if tick.is_multiple_of(8) && audio_capture_denied() {
                maker.fail(AUDIO_DENIED);
                break;
            }
            if let Some(s) = &session
                && let Some(r) = s.rate()
            {
                rate_cell.store(r.to_bits(), Ordering::Relaxed);
            }
            if !tick.is_multiple_of(4) {
                continue;
            }
            // Once a second: has the set of processes changed (a helper
            // started playing, the app restarted, FastEdit opened audio)?
            let want = wanted(&target, &mut cache);
            if matches!(target, Target::App(_)) && want.is_empty() {
                // Gone or quiet: keep what there is (silence) and wait.
                continue;
            }
            let rebuild = match session.as_mut() {
                Some(s) => s.procs != want && !s.set_processes(&want),
                None => true,
            };
            if rebuild {
                // No session yet, or the tap refused the change: a new one.
                let ctx = match session.take() {
                    Some(s) => s.teardown(),
                    None => spare.take(),
                };
                let Some(ctx) = ctx else { break };
                match TapSession::create(taps, &target, want, ctx, &name) {
                    Ok(s) => session = Some(s),
                    Err((e, ctx)) => {
                        maker.fail(e.to_string());
                        drop(ctx);
                        break;
                    }
                }
            }
        }
        if let Some(s) = session.take() {
            drop(s.teardown());
        }
    })
}
