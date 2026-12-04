//! Windows: WASAPI, ported from FastRoute's `capture.cpp` / `devices.cpp`.
//!
//! - Input devices: a shared-mode capture client asking Windows' own
//!   converter for our exact format (`AUTOCONVERTPCM`), event driven.
//! - System audio: process loopback in *exclude* mode around FastEdit's own
//!   process (everything playing except FastEdit, so previews and playback
//!   aren't recorded; Windows 10 2004 and later), or failing that the
//!   default output's endpoint loopback (which does include FastEdit).
//! - Applications: process loopback in *include-tree* mode on the
//!   program's root process. Programs made of many processes (every
//!   Chromium app: Chrome, Edge, Discord, Teams...) play from a helper, so
//!   the capture targets the topmost process of that name and takes its
//!   whole tree (FastRoute's `SelectAppCaptureTarget`).
//!
//! Every capture runs on its own thread in the multithreaded apartment,
//! waiting on the client's event and draining packets into its sink.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, STGM_READ,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, SetEvent, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, PCWSTR, PWSTR, implement};

use crate::{Capture, Error, SinkMaker, SourceId, SourceInfo, SourceKind, Support, failed, fallback_name};

const NEED_2004: &str = "Recording single applications needs Windows 10 version 2004 or later.";

/// COM for this thread, in the multithreaded apartment, for as long as it
/// lives. (A thread already in another apartment, like the UI thread, just
/// keeps it: enumeration runs on a thread of its own for that reason.)
struct Com(bool);

impl Com {
    fn init() -> Com {
        // SAFETY: plain COM initialisation for this thread.
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }
}

fn wide_to_string(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated string from COM, freed by the caller.
    unsafe { p.to_string().unwrap_or_default() }
}

/// Is process loopback available (Windows 10 build 19041, "2004", or later)?
fn process_loopback_available() -> bool {
    use windows::Wdk::System::SystemServices::RtlGetVersion;
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    let mut v = OSVERSIONINFOW { dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
    // SAFETY: a correctly sized OSVERSIONINFOW. RtlGetVersion isn't shimmed
    // the way GetVersionEx is, so it tells the truth.
    let ok = unsafe { RtlGetVersion(&mut v) }.is_ok();
    ok && (v.dwMajorVersion > 10 || (v.dwMajorVersion == 10 && v.dwBuildNumber >= 19041))
}

pub(crate) fn support() -> Support {
    let loopback = process_loopback_available();
    Support { devices: Ok(()), system: Ok(()), apps: if loopback { Ok(()) } else { Err(NEED_2004.into()) } }
}

fn enumerator() -> Result<IMMDeviceEnumerator, Error> {
    // SAFETY: creating the system's device enumerator.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|e| failed(format!("Windows audio isn't available ({e}).")))
}

fn device_name(dev: &IMMDevice) -> String {
    // SAFETY: reading one property of a live device.
    unsafe {
        let Ok(store) = dev.OpenPropertyStore(STGM_READ) else { return String::new() };
        let Ok(v) = store.GetValue(&PKEY_Device_FriendlyName) else { return String::new() };
        let Ok(p) = PropVariantToStringAlloc(&v) else { return String::new() };
        let s = wide_to_string(p);
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn device_id(dev: &IMMDevice) -> String {
    // SAFETY: a live device; the id string is ours to free.
    unsafe {
        let Ok(p) = dev.GetId() else { return String::new() };
        let s = wide_to_string(p);
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// One process in a snapshot of all of them.
#[derive(Debug, Clone)]
pub(crate) struct Proc {
    pid: u32,
    parent: u32,
    exe: String,
}

fn process_tree() -> Vec<Proc> {
    let mut out = Vec::new();
    // SAFETY: a process snapshot, walked with a correctly sized entry and
    // closed afterwards.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                out.push(Proc { pid: e.th32ProcessID, parent: e.th32ParentProcessID, exe: String::from_utf16_lossy(&e.szExeFile[..len]) });
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// The full path of a process's program ("" if it can't be read).
fn image_path(pid: u32) -> String {
    // SAFETY: querying a process's image name with a buffer of the size given.
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(h);
        if ok { String::from_utf16_lossy(&buf[..n as usize]) } else { String::new() }
    }
}

fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

/// A program's own description (its version resource's FileDescription,
/// what Task Manager shows: "NVDA", "Mozilla Firefox"), if it has one.
fn file_description(path: &str) -> Option<String> {
    use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
    let wpath: Vec<u16> = path.encode_utf16().chain([0]).collect();
    // SAFETY: the version resource read into a buffer of the size asked
    // for, and queried with NUL-terminated keys; the pointers VerQueryValue
    // returns point into that buffer, which outlives their use.
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(wpath.as_ptr()), None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(PCWSTR(wpath.as_ptr()), None, size, data.as_mut_ptr() as *mut _).ok()?;
        let query = |key: &str| -> Option<(*const u8, u32)> {
            let k: Vec<u16> = key.encode_utf16().chain([0]).collect();
            let mut p: *mut core::ffi::c_void = std::ptr::null_mut();
            let mut len = 0u32;
            VerQueryValueW(data.as_ptr() as *const _, PCWSTR(k.as_ptr()), &mut p, &mut len).as_bool().then_some((p as *const u8, len))
        };
        // The first language/code page the resource lists, then US English.
        let mut langs = Vec::new();
        if let Some((p, len)) = query("\\VarFileInfo\\Translation")
            && len >= 4
        {
            let w = std::slice::from_raw_parts(p as *const u16, 2);
            langs.push(format!("{:04x}{:04x}", w[0], w[1]));
        }
        langs.extend(["040904b0".to_string(), "040904e4".to_string()]);
        for l in langs {
            if let Some((p, len)) = query(&format!("\\StringFileInfo\\{l}\\FileDescription"))
                && len > 1
            {
                let s = std::slice::from_raw_parts(p as *const u16, len as usize);
                let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
                let d = String::from_utf16_lossy(&s[..end]).trim().to_string();
                if !d.is_empty() {
                    return Some(d);
                }
            }
        }
        None
    }
}

/// A process with an audio session: its program's file name and path, and
/// its session's display name.
struct AudioProc {
    pid: u32,
    exe: String,
    path: String,
    display: String,
}

/// Every process with an audio session on any output device (not system
/// sounds, not expired sessions).
fn audio_processes(en: &IMMDeviceEnumerator) -> Vec<AudioProc> {
    let mut out: Vec<AudioProc> = Vec::new();
    // SAFETY: COM calls on live objects.
    unsafe {
        let Ok(coll) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
        let count = coll.GetCount().unwrap_or(0);
        for d in 0..count {
            let Ok(dev) = coll.Item(d) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(list) = mgr.GetSessionEnumerator() else { continue };
            for i in 0..list.GetCount().unwrap_or(0) {
                let Ok(ctl) = list.GetSession(i) else { continue };
                if ctl.GetState().is_ok_and(|s| s == AudioSessionStateExpired) {
                    continue;
                }
                let Ok(ctl2) = ctl.cast::<IAudioSessionControl2>() else { continue };
                if ctl2.IsSystemSoundsSession().0 == 0 {
                    continue; // S_OK: the system sounds session
                }
                let Ok(pid) = ctl2.GetProcessId() else { continue };
                if pid == 0 || out.iter().any(|p| p.pid == pid) {
                    continue;
                }
                let path = image_path(pid);
                let exe = file_name(&path);
                if exe.is_empty() {
                    continue;
                }
                let display = ctl2
                    .GetDisplayName()
                    .map(|p| {
                        let s = wide_to_string(p);
                        CoTaskMemFree(Some(p.0 as *const _));
                        s
                    })
                    .unwrap_or_default();
                out.push(AudioProc { pid, exe, path, display });
            }
        }
    }
    out
}

/// A display name for a program: its session's name when that's a real
/// name (not an "@%SystemRoot%..." resource reference), else its own
/// description, else the program's file name tidied up.
fn app_name(exe: &str, display: &str, description: Option<String>) -> String {
    let d = display.trim();
    if !d.is_empty() && !d.starts_with('@') {
        d.to_string()
    } else {
        description.map(|d| tidy_description(&d)).filter(|d| !d.is_empty()).unwrap_or_else(|| fallback_name(&SourceId::app(exe)))
    }
}

/// A program description without its tagline or bracketed notes:
/// "xplorer² - explorer replacement" → "xplorer²", "NVDA application (has
/// UIAccess)" → "NVDA application".
fn tidy_description(d: &str) -> String {
    let d = d.split(" - ").next().unwrap_or(d);
    let d = match d.find(" (") {
        Some(i) if d.trim_end().ends_with(')') => &d[..i],
        _ => d,
    };
    d.trim().to_string()
}

pub(crate) fn sources() -> Result<Vec<SourceInfo>, Error> {
    // On a thread of its own, so COM is in the apartment we want whatever
    // the caller's thread is in.
    std::thread::scope(|s| s.spawn(sources_here).join()).unwrap_or_else(|_| Err(failed("Listing sources failed.")))
}

fn sources_here() -> Result<Vec<SourceInfo>, Error> {
    let _com = Com::init();
    let en = enumerator()?;
    let mut out = Vec::new();
    // SAFETY: COM calls on live objects.
    unsafe {
        let default = en.GetDefaultAudioEndpoint(eCapture, eConsole).map(|d| device_id(&d)).unwrap_or_default();
        if let Ok(coll) = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) {
            for i in 0..coll.GetCount().unwrap_or(0) {
                let Ok(dev) = coll.Item(i) else { continue };
                let id = device_id(&dev);
                if id.is_empty() {
                    continue;
                }
                let name = device_name(&dev);
                out.push(SourceInfo {
                    default: id == default,
                    name: if name.is_empty() { "Input device".into() } else { name },
                    id: SourceId::device(&id),
                    kind: SourceKind::Device,
                });
            }
        }
    }
    out.push(SourceInfo { id: SourceId::system(), name: "System audio".into(), kind: SourceKind::System, default: false });
    if process_loopback_available() {
        let me = unsafe { GetCurrentProcessId() };
        let mut seen: Vec<String> = Vec::new();
        for p in audio_processes(&en) {
            let key = p.exe.to_lowercase();
            if p.pid == me || seen.contains(&key) {
                continue;
            }
            seen.push(key.clone());
            out.push(SourceInfo { id: SourceId::app(&key), name: app_name(&p.exe, &p.display, file_description(&p.path)), kind: SourceKind::App, default: false });
        }
    }
    Ok(out)
}

// ------------------------------------------------------------ app targeting

/// Is any process above `pid` called `exe`? (Then `pid` is a helper inside
/// somebody else's instance of the program.)
fn has_ancestor_named(all: &[Proc], pid: u32, exe: &str) -> bool {
    let mut cur = pid;
    // A bounded walk: a snapshot taken while processes come and go can
    // describe a loop that never existed.
    for _ in 0..64 {
        let Some(parent) = all.iter().find(|p| p.pid == cur).map(|p| p.parent) else { return false };
        if parent == 0 {
            return false;
        }
        if all.iter().any(|p| p.pid == parent && p.exe.eq_ignore_ascii_case(exe)) {
            return true;
        }
        cur = parent;
    }
    false
}

/// Is `pid` `root` or somewhere below it?
fn in_tree_of(all: &[Proc], root: u32, pid: u32) -> bool {
    let mut cur = pid;
    for _ in 0..64 {
        if cur == root {
            return true;
        }
        let Some(parent) = all.iter().find(|p| p.pid == cur).map(|p| p.parent) else { return false };
        if parent == 0 {
            return false;
        }
        cur = parent;
    }
    false
}

/// The process a capture of program `exe` should target: the root of its
/// process tree (the processes of that name with no ancestor of the same
/// name); of several roots, the one with audio anywhere in its tree; else
/// the lowest id. FastRoute's `SelectAppCaptureTarget`, Discord being the
/// case that broke both obvious answers.
pub(crate) fn capture_target(all: &[Proc], audio: &[u32], exe: &str) -> Option<u32> {
    let mine: Vec<u32> = all.iter().filter(|p| p.exe.eq_ignore_ascii_case(exe)).map(|p| p.pid).collect();
    if mine.is_empty() {
        return None;
    }
    let mut roots: Vec<u32> = mine.iter().copied().filter(|&p| !has_ancestor_named(all, p, exe)).collect();
    if roots.is_empty() {
        roots = mine;
    }
    if roots.len() == 1 {
        return Some(roots[0]);
    }
    for &a in audio {
        if let Some(&r) = roots.iter().find(|&&r| in_tree_of(all, r, a)) {
            return Some(r);
        }
    }
    roots.into_iter().min()
}

// ------------------------------------------------------------------ capture

/// A running capture thread.
struct WinCapture {
    stop: Arc<AtomicBool>,
    /// The capture's wake-up event (a HANDLE, kept as an integer to be Send).
    event: isize,
    thread: Option<JoinHandle<()>>,
}

impl Capture for WinCapture {}

impl Drop for WinCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // SAFETY: the event lives until the thread has been joined.
        unsafe {
            let _ = SetEvent(HANDLE(self.event as *mut _));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // SAFETY: nothing uses the event any more.
        unsafe {
            let _ = CloseHandle(HANDLE(self.event as *mut _));
        }
    }
}

/// What to open.
#[derive(Clone)]
enum Target {
    Device(String),
    /// Process loopback: the pid, and include its tree (true) or capture
    /// everything except it (false).
    Process(u32, bool),
    /// The default output's endpoint loopback.
    Endpoint,
}

fn float_format(rate: u32, ch: usize) -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: ch as u16,
        nSamplesPerSec: rate,
        wBitsPerSample: 32,
        nBlockAlign: (ch * 4) as u16,
        nAvgBytesPerSec: rate * (ch as u32) * 4,
        cbSize: 0,
    }
}

/// Process loopback completes on another thread; this tells ours.
#[implement(IActivateAudioInterfaceCompletionHandler, windows::Win32::System::Com::IAgileObject)]
struct Activated {
    done: isize,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _op: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        // SAFETY: the event outlives the activation (we wait on it).
        unsafe { SetEvent(HANDLE(self.done as *mut _)) }
    }
}

impl windows::Win32::System::Com::IAgileObject_Impl for Activated_Impl {}

/// An audio client for process loopback on `pid`.
unsafe fn process_client(pid: u32, include: bool) -> windows::core::Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                // Include: this program and its helpers. Exclude: every
                // process except that tree (system audio without FastEdit).
                ProcessLoopbackMode: if include {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                },
            },
        },
    };
    // windows-rs clears a PROPVARIANT when it's dropped, which would hand
    // our stack `params` to CoTaskMemFree (heap corruption, C0000374): the
    // blob isn't ours to free, so it's never dropped.
    let mut pv = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    // SAFETY: filling the blob arm of the PROPVARIANT, pointing at `params`,
    // which outlives the call.
    unsafe {
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob.cbSize = std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
        inner.Anonymous.blob.pBlobData = &mut params as *mut _ as *mut u8;
    }
    // SAFETY: an unnamed manual-reset event, closed below.
    let done = unsafe { CreateEventW(None, true, false, PCWSTR::null())? };
    let handler: IActivateAudioInterfaceCompletionHandler = Activated { done: done.0 as isize }.into();
    let result = (|| {
        // SAFETY: the documented process-loopback activation.
        let op = unsafe {
            ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*pv), &handler)?
        };
        // SAFETY: waiting on our own event.
        if unsafe { WaitForSingleObject(done, 5000) } != WAIT_OBJECT_0 {
            return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL));
        }
        let mut hr = windows::core::HRESULT(0);
        let mut unk: Option<windows::core::IUnknown> = None;
        // SAFETY: the operation has completed.
        unsafe { op.GetActivateResult(&mut hr, &mut unk)? };
        hr.ok()?;
        unk.ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))?.cast::<IAudioClient>()
    })();
    // SAFETY: our event, no longer waited on.
    unsafe {
        let _ = CloseHandle(done);
    }
    result
}

/// Open and start `target`'s client; returns it with its capture service.
unsafe fn start_client(
    en: &IMMDeviceEnumerator,
    target: &Target,
    rate: u32,
    ch: usize,
    event: HANDLE,
) -> windows::core::Result<(IAudioClient, IAudioCaptureClient)> {
    let fmt = float_format(rate, ch);
    // 100 ms of headroom (not latency: every packet is drained as it comes).
    let buffer = 1_000_000i64;
    // SAFETY: COM calls on live objects with a valid format.
    unsafe {
        let client = match target {
            Target::Device(id) => {
                let wid: Vec<u16> = id.encode_utf16().chain([0]).collect();
                let dev = en.GetDevice(PCWSTR(wid.as_ptr()))?;
                let c = dev.Activate::<IAudioClient>(CLSCTX_ALL, None)?;
                c.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    buffer,
                    0,
                    &fmt,
                    None,
                )?;
                c
            }
            Target::Endpoint => {
                let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let c = dev.Activate::<IAudioClient>(CLSCTX_ALL, None)?;
                c.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    buffer,
                    0,
                    &fmt,
                    None,
                )?;
                c
            }
            Target::Process(pid, include) => {
                let c = process_client(*pid, *include)?;
                // Process loopback honours the format asked for directly.
                c.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK, buffer, 0, &fmt, None)?;
                c
            }
        };
        client.SetEventHandle(event)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        Ok((client, cap))
    }
}

/// Start a capture thread for `target`; waits until it's running (or
/// failed to start).
fn spawn(target: Target, what: String, maker: SinkMaker) -> Result<Box<dyn Capture>, Error> {
    // SAFETY: an unnamed auto-reset event, owned by the WinCapture.
    let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
        .map_err(|e| failed(format!("{what} could not start ({e}).")))?;
    let event_id = event.0 as isize;
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let thread = {
        let stop = stop.clone();
        let what = what.clone();
        std::thread::Builder::new()
            .name("fastedit-record-capture".into())
            .spawn(move || capture_thread(target, what, maker, HANDLE(event_id as *mut _), stop, ready_tx))
            .map_err(|e| failed(format!("{e}")))?
    };
    let cap = WinCapture { stop, event: event_id, thread: Some(thread) };
    match ready_rx.recv_timeout(Duration::from_secs(8)) {
        Ok(Ok(())) => Ok(Box::new(cap)),
        Ok(Err(e)) => Err(failed(e)),
        Err(_) => Err(failed(format!("{what} didn't start in time."))),
    }
}

fn capture_thread(
    target: Target,
    what: String,
    maker: SinkMaker,
    event: HANDLE,
    stop: Arc<AtomicBool>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) {
    let _com = Com::init();
    let (rate, ch) = (maker.rate(), maker.channels());
    let started = enumerator().map_err(|e| e.to_string()).and_then(|en| {
        // SAFETY: see start_client.
        unsafe { start_client(&en, &target, rate, ch, event) }.map_err(|e| {
            if matches!(target, Target::Process(..)) && !process_loopback_available() {
                NEED_2004.to_string()
            } else {
                format!("{what} could not be opened ({}).", e.message().trim_end_matches(['.', '\r', '\n']))
            }
        })
    });
    let (client, cap) = match started {
        Ok(x) => {
            let _ = ready.send(Ok(()));
            x
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut sink = maker.sink();
    while !stop.load(Ordering::Acquire) {
        // SAFETY: waiting on the capture's own event. A timeout just means
        // the source is quiet (an idle loopback delivers nothing at all).
        let w = unsafe { WaitForSingleObject(event, 200) };
        if stop.load(Ordering::Acquire) {
            break;
        }
        if w != WAIT_OBJECT_0 {
            continue;
        }
        loop {
            // SAFETY: draining the capture client's packets, each released
            // after it's been copied.
            let r: windows::core::Result<bool> = unsafe {
                (|| {
                    let n = cap.GetNextPacketSize()?;
                    if n == 0 {
                        return Ok(false);
                    }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    if frames > 0 {
                        if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                            sink.write_silence(frames as usize);
                        } else {
                            let s = std::slice::from_raw_parts(data as *const f32, frames as usize * ch);
                            sink.write(s);
                        }
                    }
                    cap.ReleaseBuffer(frames)?;
                    Ok(true)
                })()
            };
            match r {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    let why = if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        "it was disconnected or turned off.".to_string()
                    } else {
                        format!("it stopped ({}).", e.message().trim_end_matches(['.', '\r', '\n']))
                    };
                    sink.fail(why);
                    // SAFETY: stopping our own client.
                    unsafe {
                        let _ = client.Stop();
                    }
                    return;
                }
            }
        }
    }
    // SAFETY: stopping our own client.
    unsafe {
        let _ = client.Stop();
    }
}

pub(crate) fn open(id: &SourceId, name: &str, maker: SinkMaker) -> Result<Box<dyn Capture>, Error> {
    // SAFETY: our own process id.
    let me = unsafe { GetCurrentProcessId() };
    match id.kind() {
        Some(SourceKind::Device) => spawn(Target::Device(id.key().to_string()), name.to_string(), maker),
        Some(SourceKind::System) => {
            // Everything except FastEdit where Windows can leave it out;
            // otherwise the whole output, FastEdit included.
            if process_loopback_available()
                && let Ok(c) = spawn(Target::Process(me, false), name.to_string(), maker.clone())
            {
                return Ok(c);
            }
            spawn(Target::Endpoint, name.to_string(), maker)
        }
        Some(SourceKind::App) => {
            if !process_loopback_available() {
                return Err(Error::NotSupported(NEED_2004.into()));
            }
            let exe = id.key();
            let all = process_tree();
            let audio: Vec<u32> = {
                let _com = Com::init();
                enumerator().map(|en| audio_processes(&en).into_iter().map(|p| p.pid).collect()).unwrap_or_default()
            };
            let Some(pid) = capture_target(&all, &audio, exe) else {
                return Err(failed(format!("{name} isn't running.")));
            };
            if pid == me || in_tree_of(&all, pid, me) {
                return Err(failed("FastEdit can't record itself."));
            }
            spawn(Target::Process(pid, true), name.to_string(), maker)
        }
        None => Err(failed(format!("{} isn't something FastEdit knows how to record.", id.0))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, parent: u32, exe: &str) -> Proc {
        Proc { pid, parent, exe: exe.into() }
    }

    #[test]
    fn chromium_apps_are_captured_from_their_root() {
        // Discord: the browser process on top (highest pid), helpers below,
        // audio from a helper.
        let all = vec![
            p(1, 0, "explorer.exe"),
            p(900, 1, "Discord.exe"),
            p(100, 900, "Discord.exe"),
            p(200, 900, "Discord.exe"),
            p(300, 200, "Discord.exe"),
        ];
        assert_eq!(capture_target(&all, &[300], "discord.exe"), Some(900));
        assert_eq!(capture_target(&all, &[], "DISCORD.EXE"), Some(900));
        assert_eq!(capture_target(&all, &[], "firefox.exe"), None);
    }

    #[test]
    fn of_two_running_copies_the_one_playing_wins() {
        let all = vec![p(1, 0, "explorer.exe"), p(10, 1, "app.exe"), p(20, 1, "app.exe"), p(21, 20, "helper.exe")];
        assert_eq!(capture_target(&all, &[21], "app.exe"), Some(20));
        assert_eq!(capture_target(&all, &[], "app.exe"), Some(10), "lowest id when none plays");
    }

    #[test]
    fn a_looping_snapshot_doesnt_hang() {
        let all = vec![p(5, 6, "a.exe"), p(6, 5, "b.exe")];
        assert!(!has_ancestor_named(&all, 5, "c.exe"));
        assert!(!in_tree_of(&all, 7, 5));
    }

    #[test]
    fn app_names() {
        assert_eq!(app_name("firefox.exe", "", None), "Firefox");
        assert_eq!(app_name("firefox.exe", "", Some("Firefox Browser".into())), "Firefox Browser");
        assert_eq!(app_name("spotify.exe", "@%SystemRoot%\\x.dll,-1", None), "Spotify");
        assert_eq!(app_name("x.exe", "Discord", Some("ignored".into())), "Discord");
        assert_eq!(app_name("nvda.exe", "", Some("NVDA application (has UIAccess)".into())), "NVDA application");
        assert_eq!(app_name("x.exe", "", Some("xplorer² - explorer replacement".into())), "xplorer²");
        assert_eq!(app_name("x.exe", "", Some(" - ".into())), "X");
    }
}
