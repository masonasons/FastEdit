//! The small objects a VST3 host hands back to the plugin: its host context
//! (with messages and attribute lists, which plugins whose two halves talk
//! to each other need), somewhere to report parameter edits, somewhere to
//! resize an editor, a byte stream for state, and the parameter change
//! lists for processing.
//!
//! Anything beyond what a well-behaved effect needs is answered with
//! `kNotImplemented`, which is a legitimate answer and is what plugins test
//! for.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::{Arc, Mutex};

use vst3::Steinberg::Vst::{
    IAttributeList, IAttributeListTrait, IComponentHandler, IComponentHandlerTrait, IHostApplication,
    IHostApplicationTrait, IMessage, IMessageTrait, IParamValueQueue, IParamValueQueueTrait, IParameterChanges,
    IParameterChangesTrait, ParamID, ParamValue, String128, TChar,
};
use vst3::Steinberg::{
    FIDString, FUnknown, IBStream, IBStreamTrait, IPlugFrame, IPlugFrameTrait, IPlugView, IPlugViewTrait, TUID,
    ViewRect, int32, int64, kInvalidArgument, kNotImplemented, kResultFalse, kResultOk, tresult, uint32,
};
use vst3::{Class, ComRef, ComWrapper, Interface};

use crate::io::ParamChange;

/// UTF-16 into a fixed VST3 string.
pub(crate) fn put_wide(s: &str, dst: &mut [TChar]) {
    let mut n = 0;
    for (d, c) in dst.iter_mut().zip(s.encode_utf16()) {
        *d = c as TChar;
        n += 1;
    }
    let end = n.min(dst.len().saturating_sub(1));
    if let Some(d) = dst.get_mut(end) {
        *d = 0;
    }
}

/// A fixed VST3 string as text.
pub(crate) fn wide(s: &[TChar]) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    let units: Vec<u16> = s[..end].iter().map(|&c| c as u16).collect();
    String::from_utf16_lossy(&units).trim().to_string()
}

fn same_iid(a: *const TUID, iid: &[u8; 16]) -> bool {
    // SAFETY: TUIDs are 16 bytes.
    !a.is_null() && unsafe { std::slice::from_raw_parts(a as *const u8, 16) } == iid
}

/// Hand an object to the plugin as interface `iid` (one reference, theirs).
unsafe fn give(unknown: Option<vst3::ComPtr<FUnknown>>, iid: *const TUID, out: *mut *mut c_void) -> tresult {
    let Some(unknown) = unknown else { return kNotImplemented };
    let p = unknown.as_ptr();
    // SAFETY: a live object's vtable.
    unsafe { ((*(*p).vtbl).queryInterface)(p, iid, out) }
}

// --- host context -----------------------------------------------------------

pub(crate) struct HostApplication;

impl Class for HostApplication {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostApplication {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        if name.is_null() {
            return kInvalidArgument;
        }
        put_wide("FastEdit", unsafe { &mut *name });
        kResultOk
    }

    unsafe fn createInstance(&self, cid: *mut TUID, iid: *mut TUID, obj: *mut *mut c_void) -> tresult {
        if obj.is_null() {
            return kInvalidArgument;
        }
        unsafe { *obj = std::ptr::null_mut() };
        if same_iid(cid, &IMessage::IID) {
            return unsafe { give(ComWrapper::new(Message::default()).to_com_ptr(), iid, obj) };
        }
        if same_iid(cid, &IAttributeList::IID) {
            return unsafe { give(ComWrapper::new(AttributeList::default()).to_com_ptr(), iid, obj) };
        }
        kResultFalse
    }
}

enum Attr {
    Int(i64),
    Float(f64),
    Text(Vec<TChar>),
    Bytes(Vec<u8>),
}

/// A real attribute list (FastRoute's dropped everything): plugins that send
/// messages between their halves read back what they wrote.
#[derive(Default)]
pub(crate) struct AttributeList(Mutex<HashMap<CString, Attr>>);

impl Class for AttributeList {
    type Interfaces = (IAttributeList,);
}

fn key(id: *const c_char) -> Option<CString> {
    // SAFETY: attribute ids are C strings.
    (!id.is_null()).then(|| unsafe { CStr::from_ptr(id) }.to_owned())
}

impl AttributeList {
    fn set(&self, id: *const c_char, a: Attr) -> tresult {
        let Some(k) = key(id) else { return kInvalidArgument };
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert(k, a);
        kResultOk
    }
}

impl IAttributeListTrait for AttributeList {
    unsafe fn setInt(&self, id: *const c_char, value: int64) -> tresult {
        self.set(id, Attr::Int(value))
    }
    unsafe fn getInt(&self, id: *const c_char, value: *mut int64) -> tresult {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match key(id).and_then(|k| map.get(&k)) {
            Some(Attr::Int(v)) if !value.is_null() => {
                unsafe { *value = *v };
                kResultOk
            }
            _ => kResultFalse,
        }
    }
    unsafe fn setFloat(&self, id: *const c_char, value: f64) -> tresult {
        self.set(id, Attr::Float(value))
    }
    unsafe fn getFloat(&self, id: *const c_char, value: *mut f64) -> tresult {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match key(id).and_then(|k| map.get(&k)) {
            Some(Attr::Float(v)) if !value.is_null() => {
                unsafe { *value = *v };
                kResultOk
            }
            _ => kResultFalse,
        }
    }
    unsafe fn setString(&self, id: *const c_char, string: *const TChar) -> tresult {
        if string.is_null() {
            return kInvalidArgument;
        }
        let mut v = Vec::new();
        let mut p = string;
        // SAFETY: a NUL-terminated UTF-16 string from the plugin.
        unsafe {
            while *p != 0 {
                v.push(*p);
                p = p.add(1);
            }
        }
        v.push(0);
        self.set(id, Attr::Text(v))
    }
    unsafe fn getString(&self, id: *const c_char, string: *mut TChar, size_in_bytes: uint32) -> tresult {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match key(id).and_then(|k| map.get(&k)) {
            Some(Attr::Text(v)) if !string.is_null() && size_in_bytes >= 2 => {
                let room = size_in_bytes as usize / 2;
                let n = v.len().min(room);
                unsafe {
                    std::ptr::copy_nonoverlapping(v.as_ptr(), string, n);
                    *string.add(n - 1) = 0;
                }
                kResultOk
            }
            _ => kResultFalse,
        }
    }
    unsafe fn setBinary(&self, id: *const c_char, data: *const c_void, size_in_bytes: uint32) -> tresult {
        let bytes = if data.is_null() || size_in_bytes == 0 {
            Vec::new()
        } else {
            // SAFETY: the plugin's buffer of that size.
            unsafe { std::slice::from_raw_parts(data as *const u8, size_in_bytes as usize) }.to_vec()
        };
        self.set(id, Attr::Bytes(bytes))
    }
    unsafe fn getBinary(&self, id: *const c_char, data: *mut *const c_void, size_in_bytes: *mut uint32) -> tresult {
        let map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match key(id).and_then(|k| map.get(&k)) {
            Some(Attr::Bytes(v)) if !data.is_null() && !size_in_bytes.is_null() => {
                // Valid as long as the list and the entry are: the VST3 rule.
                unsafe {
                    *data = v.as_ptr() as *const c_void;
                    *size_in_bytes = v.len() as uint32;
                }
                kResultOk
            }
            _ => kResultFalse,
        }
    }
}

pub(crate) struct Message {
    id: Mutex<Option<CString>>,
    attrs: ComWrapper<AttributeList>,
}

impl Default for Message {
    fn default() -> Self {
        Message { id: Mutex::new(None), attrs: ComWrapper::new(AttributeList::default()) }
    }
}

impl Class for Message {
    type Interfaces = (IMessage,);
}

impl IMessageTrait for Message {
    unsafe fn getMessageID(&self) -> FIDString {
        // The CString lives in the message, so the pointer stays valid
        // until the id is changed (as with the SDK's own host message).
        match &*self.id.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(s) => s.as_ptr(),
            None => c"".as_ptr(),
        }
    }
    unsafe fn setMessageID(&self, id: FIDString) {
        *self.id.lock().unwrap_or_else(|e| e.into_inner()) = key(id);
    }
    unsafe fn getAttributes(&self) -> *mut IAttributeList {
        // Not add-ref'd, as in the SDK.
        self.attrs.as_com_ref::<IAttributeList>().map_or(std::ptr::null_mut(), |r| r.as_ptr())
    }
}

// --- parameter edits and restarts from the plugin --------------------------

/// What the plugin's controller tells the host, shared with the plugin's
/// UI-side owner (and, through `to_proc`, the live processor).
#[derive(Default)]
pub(crate) struct Link {
    /// The live processor's queue, while there is one.
    pub to_proc: Option<rtrb::Producer<ParamChange>>,
    /// Edits the plugin made itself (its editor), for `poll`.
    pub edits: Vec<ParamChange>,
    /// `restartComponent` flags since the last `poll`.
    pub restart: i32,
    /// An editor resize request.
    pub resize: Option<(u32, u32)>,
}

pub(crate) type SharedLink = Arc<Mutex<Link>>;

pub(crate) fn lock(l: &SharedLink) -> std::sync::MutexGuard<'_, Link> {
    l.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) struct ComponentHandler(pub SharedLink);

impl Class for ComponentHandler {
    type Interfaces = (IComponentHandler,);
}

impl IComponentHandlerTrait for ComponentHandler {
    unsafe fn beginEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }
    unsafe fn performEdit(&self, id: ParamID, value: ParamValue) -> tresult {
        // The controller already holds the value; the processor is told
        // through its queue, or the next one through `edits`.
        let mut l = lock(&self.0);
        let c = ParamChange { id, value };
        if let Some(q) = l.to_proc.as_mut() {
            let _ = q.push(c);
        }
        l.edits.push(c);
        kResultOk
    }
    unsafe fn endEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }
    unsafe fn restartComponent(&self, flags: int32) -> tresult {
        lock(&self.0).restart |= flags;
        kResultOk
    }
}

/// The plugin's editor asking to be resized: noted for `poll`, and the view
/// told its new size (the app resizes the window).
pub(crate) struct PlugFrame(pub SharedLink);

impl Class for PlugFrame {
    type Interfaces = (IPlugFrame,);
}

impl IPlugFrameTrait for PlugFrame {
    unsafe fn resizeView(&self, view: *mut IPlugView, rect: *mut ViewRect) -> tresult {
        if view.is_null() || rect.is_null() {
            return kInvalidArgument;
        }
        let r = unsafe { &*rect };
        let (w, h) = ((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32);
        lock(&self.0).resize = Some((w, h));
        if let Some(v) = unsafe { ComRef::from_raw(view) } {
            unsafe { v.onSize(rect) };
        }
        kResultOk
    }
}

// --- state ------------------------------------------------------------------

/// An in-memory `IBStream`.
#[derive(Default)]
pub(crate) struct BStream(Mutex<(Vec<u8>, usize)>);

impl Class for BStream {
    type Interfaces = (IBStream,);
}

impl BStream {
    pub fn with(data: &[u8]) -> Self {
        BStream(Mutex::new((data.to_vec(), 0)))
    }
    pub fn rewind(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).1 = 0;
    }
    pub fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).0.clone()
    }
}

impl IBStreamTrait for BStream {
    unsafe fn read(&self, buffer: *mut c_void, num_bytes: int32, num_read: *mut int32) -> tresult {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (data, pos) = &mut *s;
        let n = (num_bytes.max(0) as usize).min(data.len().saturating_sub(*pos));
        if n > 0 && !buffer.is_null() {
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr().add(*pos), buffer as *mut u8, n) };
        }
        *pos += n;
        if !num_read.is_null() {
            unsafe { *num_read = n as int32 };
        }
        kResultOk
    }
    unsafe fn write(&self, buffer: *mut c_void, num_bytes: int32, num_written: *mut int32) -> tresult {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (data, pos) = &mut *s;
        let n = num_bytes.max(0) as usize;
        if n > 0 && buffer.is_null() {
            return kInvalidArgument;
        }
        if data.len() < *pos + n {
            data.resize(*pos + n, 0);
        }
        if n > 0 {
            unsafe { std::ptr::copy_nonoverlapping(buffer as *const u8, data.as_mut_ptr().add(*pos), n) };
        }
        *pos += n;
        if !num_written.is_null() {
            unsafe { *num_written = n as int32 };
        }
        kResultOk
    }
    unsafe fn seek(&self, pos: int64, mode: int32, result: *mut int64) -> tresult {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let base = match mode {
            0 => 0,
            1 => s.1 as i64,
            2 => s.0.len() as i64,
            _ => return kInvalidArgument,
        };
        let to = base + pos;
        if to < 0 {
            return kResultFalse;
        }
        s.1 = to as usize;
        if !result.is_null() {
            unsafe { *result = to };
        }
        kResultOk
    }
    unsafe fn tell(&self, pos: *mut int64) -> tresult {
        if pos.is_null() {
            return kInvalidArgument;
        }
        unsafe { *pos = self.0.lock().unwrap_or_else(|e| e.into_inner()).1 as int64 };
        kResultOk
    }
}

// --- parameter changes for process() ---------------------------------------

/// One parameter's changes for one block: FastEdit only ever sets a value
/// outright, so a queue holds a single point at sample 0. Used for output
/// too, where the last point the plugin adds wins.
#[derive(Default)]
pub(crate) struct ParamQueue {
    id: Cell<ParamID>,
    value: Cell<f64>,
    offset: Cell<i32>,
    points: Cell<i32>,
}

impl Class for ParamQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for ParamQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.id.get()
    }
    unsafe fn getPointCount(&self) -> int32 {
        self.points.get()
    }
    unsafe fn getPoint(&self, index: int32, sample_offset: *mut int32, value: *mut ParamValue) -> tresult {
        if index < 0 || index >= self.points.get() || sample_offset.is_null() || value.is_null() {
            return kResultFalse;
        }
        unsafe {
            *sample_offset = self.offset.get();
            *value = self.value.get();
        }
        kResultOk
    }
    unsafe fn addPoint(&self, sample_offset: int32, value: ParamValue, index: *mut int32) -> tresult {
        self.offset.set(sample_offset);
        self.value.set(value);
        self.points.set(1);
        if !index.is_null() {
            unsafe { *index = 0 };
        }
        kResultOk
    }
}

/// A fixed pool of queues, allocated up front so processing never
/// allocates. A block takes as many distinct parameters as there are
/// queues; the rest wait for the next block.
pub(crate) struct ParamChanges {
    queues: Vec<ComWrapper<ParamQueue>>,
    ptrs: Vec<*mut IParamValueQueue>,
    used: Cell<usize>,
}

impl Class for ParamChanges {
    type Interfaces = (IParameterChanges,);
}

impl ParamChanges {
    pub fn new(n: usize) -> Self {
        let queues: Vec<ComWrapper<ParamQueue>> = (0..n.max(1)).map(|_| ComWrapper::new(ParamQueue::default())).collect();
        let ptrs = queues
            .iter()
            .map(|q| q.as_com_ref::<IParamValueQueue>().map_or(std::ptr::null_mut(), |r| r.as_ptr()))
            .collect();
        ParamChanges { queues, ptrs, used: Cell::new(0) }
    }

    pub fn clear(&self) {
        self.used.set(0);
    }

    /// The queue for `id`, taking a fresh one if needed; `None` when full.
    fn slot(&self, id: ParamID) -> Option<usize> {
        let used = self.used.get();
        if let Some(i) = self.queues[..used].iter().position(|q| q.id.get() == id) {
            return Some(i);
        }
        if used == self.queues.len() {
            return None;
        }
        let q = &self.queues[used];
        q.id.set(id);
        q.points.set(0);
        self.used.set(used + 1);
        Some(used)
    }

    /// Set `id` to `value` at sample 0 (the latest value wins). False if
    /// the pool is full.
    pub fn add(&self, c: ParamChange) -> bool {
        match self.slot(c.id) {
            Some(i) => {
                let q = &self.queues[i];
                q.offset.set(0);
                q.value.set(c.value);
                q.points.set(1);
                true
            }
            None => false,
        }
    }

    /// The last value of each parameter the plugin reported.
    pub fn for_each(&self, mut f: impl FnMut(ParamChange)) {
        for q in &self.queues[..self.used.get()] {
            if q.points.get() > 0 {
                f(ParamChange { id: q.id.get(), value: q.value.get() });
            }
        }
    }
}

impl IParameterChangesTrait for ParamChanges {
    unsafe fn getParameterCount(&self) -> int32 {
        self.used.get() as int32
    }
    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        if index < 0 || index as usize >= self.used.get() {
            return std::ptr::null_mut();
        }
        self.ptrs[index as usize]
    }
    unsafe fn addParameterData(&self, id: *const ParamID, index: *mut int32) -> *mut IParamValueQueue {
        if id.is_null() {
            return std::ptr::null_mut();
        }
        match self.slot(unsafe { *id }) {
            Some(i) => {
                if !index.is_null() {
                    unsafe { *index = i as int32 };
                }
                self.ptrs[i]
            }
            None => std::ptr::null_mut(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vst3::ComPtr;

    #[test]
    fn stream_round_trip_and_seek() {
        let s = ComWrapper::new(BStream::default());
        let p: ComPtr<IBStream> = s.to_com_ptr().unwrap();
        let mut data = *b"hello world";
        let mut n = 0;
        unsafe {
            assert_eq!(p.write(data.as_mut_ptr() as *mut c_void, 11, &mut n), kResultOk);
            assert_eq!(n, 11);
            let mut at = -1;
            assert_eq!(p.seek(6, 0, &mut at), kResultOk);
            assert_eq!(at, 6);
            let mut buf = [0u8; 16];
            assert_eq!(p.read(buf.as_mut_ptr() as *mut c_void, 16, &mut n), kResultOk);
            assert_eq!(&buf[..n as usize], b"world");
        }
        assert_eq!(s.bytes(), b"hello world");
    }

    #[test]
    fn param_changes_coalesce_and_fill_up() {
        let c = ComWrapper::new(ParamChanges::new(2));
        assert!(c.add(ParamChange { id: 7, value: 0.1 }));
        assert!(c.add(ParamChange { id: 7, value: 0.2 }));
        assert!(c.add(ParamChange { id: 9, value: 0.3 }));
        assert!(!c.add(ParamChange { id: 10, value: 0.4 }));
        let p: ComPtr<IParameterChanges> = c.to_com_ptr().unwrap();
        unsafe {
            assert_eq!(p.getParameterCount(), 2);
            let q = ComRef::from_raw(p.getParameterData(0)).unwrap();
            assert_eq!(q.getParameterId(), 7);
            let (mut off, mut v) = (-1, 0.0);
            assert_eq!(q.getPoint(0, &mut off, &mut v), kResultOk);
            assert_eq!((off, v), (0, 0.2));
        }
        c.clear();
        assert!(c.add(ParamChange { id: 10, value: 0.4 }));
    }

    #[test]
    fn host_makes_messages_with_working_attributes() {
        let host = ComWrapper::new(HostApplication);
        let h: vst3::ComPtr<IHostApplication> = host.to_com_ptr().unwrap();
        let mut cid: TUID = [0; 16];
        let mut iid: TUID = [0; 16];
        for (d, s) in cid.iter_mut().zip(IMessage::IID) {
            *d = s as _;
        }
        iid.copy_from_slice(&cid);
        let mut obj = std::ptr::null_mut();
        unsafe {
            assert_eq!(h.createInstance(&mut cid, &mut iid, &mut obj), kResultOk);
            let m = vst3::ComPtr::<IMessage>::from_raw(obj as *mut IMessage).unwrap();
            m.setMessageID(c"hello".as_ptr());
            assert_eq!(CStr::from_ptr(m.getMessageID()), c"hello");
            let attrs = ComRef::from_raw(m.getAttributes()).unwrap();
            attrs.setFloat(c"gain".as_ptr(), 0.25);
            let mut v = 0.0;
            assert_eq!(attrs.getFloat(c"gain".as_ptr(), &mut v), kResultOk);
            assert_eq!(v, 0.25);
            let mut name: String128 = [0; 128];
            h.getName(&mut name);
            assert_eq!(wide(&name), "FastEdit");
        }
    }
}
