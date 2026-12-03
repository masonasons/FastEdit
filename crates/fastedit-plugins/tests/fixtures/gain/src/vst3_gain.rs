//! The VST3 side, after vst3-rs's `examples/gain.rs`: a component and a
//! separate controller, one parameter (id 0, normalised 0–1 = gain 0–2),
//! component state (the value as f64), and a factory that also lists an
//! instrument for scans to leave out.

#![allow(non_snake_case)]

use std::cell::Cell;
use std::ffi::{CString, c_char, c_void};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{ptr, slice};

use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{Class, ComRef, ComWrapper, uid};

fn copy_cstring(src: &str, dst: &mut [c_char]) {
    let c = CString::new(src).unwrap_or_default();
    let bytes = c.as_bytes_with_nul();
    for (s, d) in bytes.iter().zip(dst.iter_mut()) {
        *d = *s as c_char;
    }
    if bytes.len() > dst.len()
        && let Some(last) = dst.last_mut()
    {
        *last = 0;
    }
}

fn copy_wstring(src: &str, dst: &mut [TChar]) {
    let mut n = 0;
    for (s, d) in src.encode_utf16().zip(dst.iter_mut()) {
        *d = s as TChar;
        n += 1;
    }
    let end = n.min(dst.len() - 1);
    dst[end] = 0;
}

unsafe fn read_wstring(s: *const TChar) -> String {
    let mut n = 0;
    unsafe {
        while *s.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(slice::from_raw_parts(s as *const u16, n))
    }
}

unsafe fn read_f64(stream: *mut IBStream) -> Option<f64> {
    let s = unsafe { ComRef::from_raw(stream) }?;
    let mut buf = [0u8; 8];
    let mut n = 0;
    (unsafe { s.read(buf.as_mut_ptr() as *mut c_void, 8, &mut n) } == kResultOk && n == 8)
        .then(|| f64::from_le_bytes(buf))
}

unsafe fn write_bytes(stream: *mut IBStream, bytes: &[u8]) -> tresult {
    let Some(s) = (unsafe { ComRef::from_raw(stream) }) else { return kInvalidArgument };
    let mut b = bytes.to_vec();
    let mut n = 0;
    unsafe { s.write(b.as_mut_ptr() as *mut c_void, b.len() as i32, &mut n) }
}

const NAME: &str = "Test Gain";
/// A read-only meter parameter: each block's output peak.
const PEAK: u32 = 1;

struct GainProcessor {
    /// Normalised.
    gain: AtomicU64,
}

impl Class for GainProcessor {
    type Interfaces = (IComponent, IAudioProcessor, IProcessContextRequirements);
}

impl GainProcessor {
    const CID: TUID = uid(0x2B6D1C44, 0x8E0F4F5A, 0x9C3B7D21, 0x6A5E4F10);
}

impl IPluginBaseTrait for GainProcessor {
    unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
        kResultOk
    }
    unsafe fn terminate(&self) -> tresult {
        kResultOk
    }
}

impl IComponentTrait for GainProcessor {
    unsafe fn getControllerClassId(&self, class_id: *mut TUID) -> tresult {
        unsafe { *class_id = GainController::CID };
        kResultOk
    }
    unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
        kResultOk
    }
    unsafe fn getBusCount(&self, media: MediaType, _dir: BusDirection) -> i32 {
        if media == MediaTypes_::kAudio as MediaType { 1 } else { 0 }
    }
    unsafe fn getBusInfo(&self, media: MediaType, dir: BusDirection, index: i32, bus: *mut BusInfo) -> tresult {
        if media != MediaTypes_::kAudio as MediaType || index != 0 {
            return kInvalidArgument;
        }
        let bus = unsafe { &mut *bus };
        bus.mediaType = media;
        bus.direction = dir;
        bus.channelCount = 2;
        copy_wstring(if dir == BusDirections_::kInput as BusDirection { "Input" } else { "Output" }, &mut bus.name);
        bus.busType = BusTypes_::kMain as BusType;
        bus.flags = BusInfo_::BusFlags_::kDefaultActive as u32;
        kResultOk
    }
    unsafe fn getRoutingInfo(&self, _in_info: *mut RoutingInfo, _out_info: *mut RoutingInfo) -> tresult {
        kNotImplemented
    }
    unsafe fn activateBus(&self, _media: MediaType, _dir: BusDirection, _index: i32, _state: TBool) -> tresult {
        kResultOk
    }
    unsafe fn setActive(&self, _state: TBool) -> tresult {
        kResultOk
    }
    unsafe fn setState(&self, state: *mut IBStream) -> tresult {
        match unsafe { read_f64(state) } {
            Some(v) => {
                self.gain.store(v.to_bits(), Ordering::Relaxed);
                kResultOk
            }
            None => kResultFalse,
        }
    }
    unsafe fn getState(&self, state: *mut IBStream) -> tresult {
        unsafe { write_bytes(state, &f64::from_bits(self.gain.load(Ordering::Relaxed)).to_le_bytes()) }
    }
}

impl IAudioProcessorTrait for GainProcessor {
    unsafe fn setBusArrangements(
        &self,
        inputs: *mut SpeakerArrangement,
        num_ins: i32,
        outputs: *mut SpeakerArrangement,
        num_outs: i32,
    ) -> tresult {
        // Stereo only, as in the vst3-rs example.
        if num_ins != 1 || num_outs != 1 {
            return kResultFalse;
        }
        if unsafe { *inputs != SpeakerArr::kStereo || *outputs != SpeakerArr::kStereo } {
            return kResultFalse;
        }
        kResultTrue
    }
    unsafe fn getBusArrangement(&self, _dir: BusDirection, index: i32, arr: *mut SpeakerArrangement) -> tresult {
        if index != 0 {
            return kInvalidArgument;
        }
        unsafe { *arr = SpeakerArr::kStereo };
        kResultOk
    }
    unsafe fn canProcessSampleSize(&self, size: i32) -> tresult {
        if size == SymbolicSampleSizes_::kSample32 as i32 { kResultOk } else { kNotImplemented }
    }
    unsafe fn getLatencySamples(&self) -> u32 {
        0
    }
    unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
        kResultOk
    }
    unsafe fn setProcessing(&self, _state: TBool) -> tresult {
        kResultOk
    }
    unsafe fn process(&self, data: *mut ProcessData) -> tresult {
        let data = unsafe { &*data };
        if let Some(changes) = unsafe { ComRef::from_raw(data.inputParameterChanges) } {
            for i in 0..unsafe { changes.getParameterCount() } {
                let Some(q) = (unsafe { ComRef::from_raw(changes.getParameterData(i)) }) else { continue };
                if unsafe { q.getParameterId() } != 0 {
                    continue;
                }
                let (mut off, mut v) = (0, 0.0);
                let n = unsafe { q.getPointCount() };
                if n > 0 && unsafe { q.getPoint(n - 1, &mut off, &mut v) } == kResultOk {
                    self.gain.store(v.to_bits(), Ordering::Relaxed);
                }
            }
        }
        if data.numInputs != 1 || data.numOutputs != 1 {
            return kResultOk;
        }
        let g = (2.0 * f64::from_bits(self.gain.load(Ordering::Relaxed))) as f32;
        let n = data.numSamples as usize;
        let mut peak = 0.0f32;
        unsafe {
            let inb = &*data.inputs;
            let outb = &*data.outputs;
            let chans = inb.numChannels.min(outb.numChannels) as usize;
            let ins = slice::from_raw_parts(inb.__field0.channelBuffers32, chans);
            let outs = slice::from_raw_parts(outb.__field0.channelBuffers32, chans);
            for c in 0..chans {
                let i = slice::from_raw_parts(ins[c], n);
                let o = slice::from_raw_parts_mut(outs[c], n);
                for k in 0..n {
                    o[k] = g * i[k];
                    peak = peak.max(o[k].abs());
                }
            }
            // The meter (parameter 1), reported back to the host.
            if let Some(out) = ComRef::from_raw(data.outputParameterChanges) {
                let mut index = 0;
                if let Some(q) = ComRef::from_raw(out.addParameterData(&PEAK, &mut index)) {
                    q.addPoint(0, peak as f64, &mut index);
                }
            }
        }
        kResultOk
    }
    unsafe fn getTailSamples(&self) -> u32 {
        0
    }
}

impl IProcessContextRequirementsTrait for GainProcessor {
    unsafe fn getProcessContextRequirements(&self) -> u32 {
        0
    }
}

struct GainController {
    gain: Cell<f64>,
    peak: Cell<f64>,
}

impl Class for GainController {
    type Interfaces = (IEditController,);
}

impl GainController {
    const CID: TUID = uid(0x7C1F0E33, 0x51A94B6E, 0xB2D84C07, 0x3E9A6B52);
}

impl IPluginBaseTrait for GainController {
    unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
        kResultOk
    }
    unsafe fn terminate(&self) -> tresult {
        kResultOk
    }
}

impl IEditControllerTrait for GainController {
    unsafe fn setComponentState(&self, state: *mut IBStream) -> tresult {
        match unsafe { read_f64(state) } {
            Some(v) => {
                self.gain.set(v);
                kResultOk
            }
            None => kResultFalse,
        }
    }
    unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
        kResultOk
    }
    unsafe fn getState(&self, state: *mut IBStream) -> tresult {
        unsafe { write_bytes(state, b"CTRL") }
    }
    unsafe fn getParameterCount(&self) -> i32 {
        2
    }
    unsafe fn getParameterInfo(&self, index: i32, info: *mut ParameterInfo) -> tresult {
        let info = unsafe { &mut *info };
        if index == 1 {
            info.id = PEAK;
            copy_wstring("Peak", &mut info.title);
            copy_wstring("Peak", &mut info.shortTitle);
            copy_wstring("", &mut info.units);
            info.stepCount = 0;
            info.defaultNormalizedValue = 0.0;
            info.unitId = 0;
            info.flags = ParameterInfo_::ParameterFlags_::kIsReadOnly as i32;
            return kResultOk;
        }
        if index != 0 {
            return kInvalidArgument;
        }
        info.id = 0;
        copy_wstring("Gain", &mut info.title);
        copy_wstring("Gain", &mut info.shortTitle);
        copy_wstring("dB", &mut info.units);
        info.stepCount = 0;
        info.defaultNormalizedValue = 0.5;
        info.unitId = 0;
        info.flags = ParameterInfo_::ParameterFlags_::kCanAutomate as i32;
        kResultOk
    }
    unsafe fn getParamStringByValue(&self, id: u32, v: f64, string: *mut String128) -> tresult {
        if id != 0 {
            return kInvalidArgument;
        }
        copy_wstring(&crate::db_text(2.0 * v), unsafe { &mut *string });
        kResultOk
    }
    unsafe fn getParamValueByString(&self, id: u32, string: *mut TChar, v: *mut f64) -> tresult {
        if id != 0 {
            return kInvalidArgument;
        }
        match crate::parse_db(&unsafe { read_wstring(string) }) {
            Some(g) => {
                unsafe { *v = (g / 2.0).clamp(0.0, 1.0) };
                kResultOk
            }
            None => kResultFalse,
        }
    }
    unsafe fn normalizedParamToPlain(&self, _id: u32, v: f64) -> f64 {
        2.0 * v
    }
    unsafe fn plainParamToNormalized(&self, _id: u32, plain: f64) -> f64 {
        plain / 2.0
    }
    unsafe fn getParamNormalized(&self, id: u32) -> f64 {
        match id {
            0 => self.gain.get(),
            PEAK => self.peak.get(),
            _ => 0.0,
        }
    }
    unsafe fn setParamNormalized(&self, id: u32, v: f64) -> tresult {
        match id {
            0 => self.gain.set(v),
            PEAK => self.peak.set(v),
            _ => return kInvalidArgument,
        }
        kResultOk
    }
    unsafe fn setComponentHandler(&self, _handler: *mut IComponentHandler) -> tresult {
        kResultOk
    }
    unsafe fn createView(&self, _name: *const c_char) -> *mut IPlugView {
        ptr::null_mut()
    }
}

struct Factory;

const SYNTH_CID: TUID = uid(0x11223344, 0x55667788, 0x99AABBCC, 0xDDEEFF00);

impl Class for Factory {
    type Interfaces = (IPluginFactory2,);
}

/// (cid, category, name, subcategories)
const CLASSES: [(TUID, &str, &str, &str); 3] = [
    (GainProcessor::CID, "Audio Module Class", NAME, "Fx|Dynamics"),
    (GainController::CID, "Component Controller Class", NAME, ""),
    (SYNTH_CID, "Audio Module Class", "Test VST3 Synth", "Instrument|Synth"),
];

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
        let info = unsafe { &mut *info };
        copy_cstring("FastEdit Tests", &mut info.vendor);
        copy_cstring("https://example.com", &mut info.url);
        copy_cstring("tests@example.com", &mut info.email);
        info.flags = PFactoryInfo_::FactoryFlags_::kUnicode as int32;
        kResultOk
    }
    unsafe fn countClasses(&self) -> i32 {
        CLASSES.len() as i32
    }
    unsafe fn getClassInfo(&self, index: i32, info: *mut PClassInfo) -> tresult {
        let Some((cid, category, name, _)) = CLASSES.get(index as usize) else { return kInvalidArgument };
        let info = unsafe { &mut *info };
        info.cid = *cid;
        info.cardinality = PClassInfo_::ClassCardinality_::kManyInstances as int32;
        copy_cstring(category, &mut info.category);
        copy_cstring(name, &mut info.name);
        kResultOk
    }
    unsafe fn createInstance(&self, cid: FIDString, iid: FIDString, obj: *mut *mut c_void) -> tresult {
        let cid = unsafe { *(cid as *const TUID) };
        let instance = if cid == GainProcessor::CID {
            ComWrapper::new(GainProcessor { gain: AtomicU64::new(0.5f64.to_bits()) }).to_com_ptr::<FUnknown>()
        } else if cid == GainController::CID {
            ComWrapper::new(GainController { gain: Cell::new(0.5), peak: Cell::new(0.0) }).to_com_ptr::<FUnknown>()
        } else {
            None
        };
        match instance {
            Some(i) => {
                let p = i.as_ptr();
                unsafe { ((*(*p).vtbl).queryInterface)(p, iid as *mut TUID, obj) }
            }
            None => kInvalidArgument,
        }
    }
}

impl IPluginFactory2Trait for Factory {
    unsafe fn getClassInfo2(&self, index: i32, info: *mut PClassInfo2) -> tresult {
        let Some((cid, category, name, subs)) = CLASSES.get(index as usize) else { return kInvalidArgument };
        let info = unsafe { &mut *info };
        info.cid = *cid;
        info.cardinality = PClassInfo_::ClassCardinality_::kManyInstances as int32;
        copy_cstring(category, &mut info.category);
        copy_cstring(name, &mut info.name);
        copy_cstring(subs, &mut info.subCategories);
        copy_cstring("FastEdit Tests", &mut info.vendor);
        copy_cstring("1.2.3", &mut info.version);
        copy_cstring("VST 3.7", &mut info.sdkVersion);
        kResultOk
    }
}

#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn InitDll() -> bool {
    true
}

#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn ExitDll() -> bool {
    true
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "C" fn bundleEntry(_bundle: *mut c_void) -> bool {
    true
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "C" fn bundleExit() -> bool {
    true
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn ModuleEntry(_handle: *mut c_void) -> bool {
    true
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn ModuleExit() -> bool {
    true
}

#[unsafe(no_mangle)]
extern "system" fn GetPluginFactory() -> *mut IPluginFactory {
    ComWrapper::new(Factory).to_com_ptr::<IPluginFactory>().map_or(ptr::null_mut(), |p| p.into_raw())
}
