//! The Core Audio, CoreFoundation, Objective-C runtime and libSystem calls
//! the recorder needs, declared by hand from the macOS SDK headers
//! (CoreAudio/AudioHardware.h, AudioHardwareBase.h, CATapDescription.h,
//! CoreAudioTypes.h, CFDictionary.h, CFArray.h, CFNumber.h, CFBundle.h,
//! objc/message.h, dlfcn.h, libproc.h, sys/sysctl.h), in the style of
//! `fastedit-plugins/src/au/ffi.rs`. No crate that builds C, so this
//! type-checks from any OS.
//!
//! The process-tap calls (`AudioHardwareCreateProcessTap`,
//! `AudioHardwareDestroyProcessTap`, macOS 14.2) are *not* declared here:
//! a plain declaration would make the app fail to launch on older macOS, so
//! they're looked up with `dlsym` ([`Taps`]).

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code)]

use std::ffi::{CStr, c_char, c_int, c_void};

pub type OSStatus = i32;
pub type Boolean = u8;
pub type AudioObjectID = u32;
pub type AudioObjectPropertySelector = u32;
pub type AudioObjectPropertyScope = u32;
pub type AudioObjectPropertyElement = u32;
/// `AudioDeviceIOProcID` is a function pointer the HAL hands back; we only
/// pass it around.
pub type AudioDeviceIOProcID = *mut c_void;

pub type CFTypeRef = *const c_void;
pub type CFStringRef = *const c_void;
pub type CFArrayRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFNumberRef = *const c_void;
pub type CFBooleanRef = *const c_void;
pub type CFURLRef = *const c_void;
pub type CFBundleRef = *const c_void;
pub type CFAllocatorRef = *const c_void;
pub type CFIndex = isize;
pub type CFTypeID = usize;

/// An Objective-C object or class.
pub type Id = *mut c_void;
/// An Objective-C selector.
pub type Sel = *mut c_void;

pub const noErr: OSStatus = 0;

const fn fourcc(c: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*c)
}

pub const kAudioObjectSystemObject: AudioObjectID = 1;
pub const kAudioObjectUnknown: AudioObjectID = 0;

pub const kAudioObjectPropertyScopeGlobal: u32 = fourcc(b"glob");
pub const kAudioObjectPropertyScopeInput: u32 = fourcc(b"inpt");
pub const kAudioObjectPropertyScopeOutput: u32 = fourcc(b"outp");
/// `kAudioObjectPropertyElementMain` (was `...ElementMaster`).
pub const kAudioObjectPropertyElementMain: u32 = 0;

// Any object.
pub const kAudioObjectPropertyName: u32 = fourcc(b"lnam");

// The system object.
pub const kAudioHardwarePropertyDevices: u32 = fourcc(b"dev#");
pub const kAudioHardwarePropertyDefaultInputDevice: u32 = fourcc(b"dIn ");
pub const kAudioHardwarePropertyDefaultSystemOutputDevice: u32 = fourcc(b"sOut");
/// macOS 14.0: the process objects of every process using Core Audio.
pub const kAudioHardwarePropertyProcessObjectList: u32 = fourcc(b"prs#");
/// macOS 14.0: qualifier a `pid_t`, data an `AudioObjectID`.
pub const kAudioHardwarePropertyTranslatePIDToProcessObject: u32 = fourcc(b"id2p");

// Devices.
pub const kAudioDevicePropertyDeviceUID: u32 = fourcc(b"uid ");
pub const kAudioDevicePropertyDeviceIsAlive: u32 = fourcc(b"livn");
pub const kAudioDevicePropertyStreams: u32 = fourcc(b"stm#");
pub const kAudioDevicePropertyNominalSampleRate: u32 = fourcc(b"nsrt");

// Streams.
pub const kAudioStreamPropertyVirtualFormat: u32 = fourcc(b"sfmt");

// Process objects (macOS 14.0).
pub const kAudioProcessPropertyPID: u32 = fourcc(b"ppid");
pub const kAudioProcessPropertyBundleID: u32 = fourcc(b"pbid");
pub const kAudioProcessPropertyIsRunningOutput: u32 = fourcc(b"piro");

// Taps (macOS 14.2).
pub const kAudioTapPropertyUID: u32 = fourcc(b"tuid");
pub const kAudioTapPropertyDescription: u32 = fourcc(b"tdsc");
pub const kAudioTapPropertyFormat: u32 = fourcc(b"tfmt");

// Aggregate device description keys (C strings in AudioHardware.h).
pub const kAudioAggregateDeviceUIDKey: &str = "uid";
pub const kAudioAggregateDeviceNameKey: &str = "name";
pub const kAudioAggregateDeviceIsPrivateKey: &str = "private";
pub const kAudioAggregateDeviceIsStackedKey: &str = "stacked";
pub const kAudioAggregateDeviceTapListKey: &str = "taps";
pub const kAudioAggregateDeviceTapAutoStartKey: &str = "tapautostart";
pub const kAudioSubTapUIDKey: &str = "uid";
pub const kAudioSubTapDriftCompensationKey: &str = "drift";

// Formats.
pub const kAudioFormatLinearPCM: u32 = fourcc(b"lpcm");
pub const kAudioFormatFlagIsFloat: u32 = 1 << 0;
pub const kAudioFormatFlagIsNonInterleaved: u32 = 1 << 5;

// CoreFoundation.
pub const kCFStringEncodingUTF8: u32 = 0x0800_0100;
pub const kCFNumberSInt32Type: CFIndex = 3;

// dlfcn.h on macOS: `RTLD_DEFAULT` is `((void *) -2)`.
pub const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;
pub const RTLD_LAZY: c_int = 0x1;

/// `PROC_PIDPATHINFO_MAXSIZE` (4 * MAXPATHLEN).
pub const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;

// AVFoundation's AVAuthorizationStatus.
pub const AVAuthorizationStatusNotDetermined: isize = 0;
pub const AVAuthorizationStatusRestricted: isize = 1;
pub const AVAuthorizationStatusDenied: isize = 2;
pub const AVAuthorizationStatusAuthorized: isize = 3;

/// `NSApplicationActivationPolicyRegular`.
pub const NSApplicationActivationPolicyRegular: isize = 0;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AudioObjectPropertyAddress {
    pub mSelector: AudioObjectPropertySelector,
    pub mScope: AudioObjectPropertyScope,
    pub mElement: AudioObjectPropertyElement,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct AudioStreamBasicDescription {
    pub mSampleRate: f64,
    pub mFormatID: u32,
    pub mFormatFlags: u32,
    pub mBytesPerPacket: u32,
    pub mFramesPerPacket: u32,
    pub mBytesPerFrame: u32,
    pub mChannelsPerFrame: u32,
    pub mBitsPerChannel: u32,
    pub mReserved: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AudioBuffer {
    pub mNumberChannels: u32,
    pub mDataByteSize: u32,
    pub mData: *mut c_void,
}

/// `AudioBufferList` as declared: the buffer array really runs on for
/// `mNumberBuffers` entries.
#[repr(C)]
pub struct AudioBufferList {
    pub mNumberBuffers: u32,
    pub mBuffers: [AudioBuffer; 1],
}

/// Only passed through (we never read the time stamps).
#[repr(C)]
pub struct AudioTimeStamp {
    _opaque: [u8; 0],
}

pub type AudioDeviceIOProc = unsafe extern "C" fn(
    inDevice: AudioObjectID,
    inNow: *const AudioTimeStamp,
    inInputData: *const AudioBufferList,
    inInputTime: *const AudioTimeStamp,
    outOutputData: *mut AudioBufferList,
    inOutputTime: *const AudioTimeStamp,
    inClientData: *mut c_void,
) -> OSStatus;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    pub fn AudioObjectHasProperty(inObjectID: AudioObjectID, inAddress: *const AudioObjectPropertyAddress) -> Boolean;
    pub fn AudioObjectGetPropertyDataSize(
        inObjectID: AudioObjectID,
        inAddress: *const AudioObjectPropertyAddress,
        inQualifierDataSize: u32,
        inQualifierData: *const c_void,
        outDataSize: *mut u32,
    ) -> OSStatus;
    pub fn AudioObjectGetPropertyData(
        inObjectID: AudioObjectID,
        inAddress: *const AudioObjectPropertyAddress,
        inQualifierDataSize: u32,
        inQualifierData: *const c_void,
        ioDataSize: *mut u32,
        outData: *mut c_void,
    ) -> OSStatus;
    pub fn AudioObjectSetPropertyData(
        inObjectID: AudioObjectID,
        inAddress: *const AudioObjectPropertyAddress,
        inQualifierDataSize: u32,
        inQualifierData: *const c_void,
        inDataSize: u32,
        inData: *const c_void,
    ) -> OSStatus;

    /// macOS 10.9.
    pub fn AudioHardwareCreateAggregateDevice(inDescription: CFDictionaryRef, outDeviceID: *mut AudioObjectID) -> OSStatus;
    pub fn AudioHardwareDestroyAggregateDevice(inDeviceID: AudioObjectID) -> OSStatus;

    pub fn AudioDeviceCreateIOProcID(
        inDevice: AudioObjectID,
        inProc: AudioDeviceIOProc,
        inClientData: *mut c_void,
        outIOProcID: *mut AudioDeviceIOProcID,
    ) -> OSStatus;
    pub fn AudioDeviceDestroyIOProcID(inDevice: AudioObjectID, inIOProcID: AudioDeviceIOProcID) -> OSStatus;
    pub fn AudioDeviceStart(inDevice: AudioObjectID, inProcID: AudioDeviceIOProcID) -> OSStatus;
    pub fn AudioDeviceStop(inDevice: AudioObjectID, inProcID: AudioDeviceIOProcID) -> OSStatus;
}

/// `OSStatus AudioHardwareCreateProcessTap(CATapDescription *, AudioObjectID *)`.
pub type CreateProcessTapFn = unsafe extern "C" fn(inDescription: Id, outTapID: *mut AudioObjectID) -> OSStatus;
/// `OSStatus AudioHardwareDestroyProcessTap(AudioObjectID)`.
pub type DestroyProcessTapFn = unsafe extern "C" fn(inTapID: AudioObjectID) -> OSStatus;

/// The process-tap functions, when this macOS has them (14.2+).
#[derive(Clone, Copy)]
pub struct Taps {
    pub create: CreateProcessTapFn,
    pub destroy: DestroyProcessTapFn,
}

impl Taps {
    pub fn get() -> Option<Taps> {
        // SAFETY: looking up symbols by name; a non-null result is the
        // function declared in AudioHardware.h with these signatures.
        unsafe {
            let c = dlsym(RTLD_DEFAULT, c"AudioHardwareCreateProcessTap".as_ptr());
            let d = dlsym(RTLD_DEFAULT, c"AudioHardwareDestroyProcessTap".as_ptr());
            if c.is_null() || d.is_null() {
                return None;
            }
            Some(Taps {
                create: std::mem::transmute::<*mut c_void, CreateProcessTapFn>(c),
                destroy: std::mem::transmute::<*mut c_void, DestroyProcessTapFn>(d),
            })
        }
    }
}

#[repr(C)]
pub struct CFOpaqueCallBacks {
    _opaque: [u8; 0],
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub static kCFTypeDictionaryKeyCallBacks: CFOpaqueCallBacks;
    pub static kCFTypeDictionaryValueCallBacks: CFOpaqueCallBacks;
    pub static kCFTypeArrayCallBacks: CFOpaqueCallBacks;
    pub static kCFBooleanTrue: CFBooleanRef;
    pub static kCFBooleanFalse: CFBooleanRef;

    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    pub fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    pub fn CFStringGetTypeID() -> CFTypeID;

    pub fn CFStringCreateWithBytes(
        alloc: CFAllocatorRef,
        bytes: *const u8,
        numBytes: CFIndex,
        encoding: u32,
        isExternalRepresentation: Boolean,
    ) -> CFStringRef;
    pub fn CFStringGetLength(s: CFStringRef) -> CFIndex;
    pub fn CFStringGetMaximumSizeForEncoding(length: CFIndex, encoding: u32) -> CFIndex;
    pub fn CFStringGetCString(s: CFStringRef, buffer: *mut c_char, bufferSize: CFIndex, encoding: u32) -> Boolean;

    pub fn CFNumberCreate(alloc: CFAllocatorRef, theType: CFIndex, valuePtr: *const c_void) -> CFNumberRef;
    pub fn CFArrayCreate(
        alloc: CFAllocatorRef,
        values: *const *const c_void,
        numValues: CFIndex,
        callBacks: *const CFOpaqueCallBacks,
    ) -> CFArrayRef;
    pub fn CFDictionaryCreate(
        alloc: CFAllocatorRef,
        keys: *const *const c_void,
        values: *const *const c_void,
        numValues: CFIndex,
        keyCallBacks: *const CFOpaqueCallBacks,
        valueCallBacks: *const CFOpaqueCallBacks,
    ) -> CFDictionaryRef;

    pub fn CFURLCreateFromFileSystemRepresentation(
        alloc: CFAllocatorRef,
        buffer: *const u8,
        bufLen: CFIndex,
        isDirectory: Boolean,
    ) -> CFURLRef;
    pub fn CFBundleCreate(alloc: CFAllocatorRef, bundleURL: CFURLRef) -> CFBundleRef;
    /// Get rule: not ours to release.
    pub fn CFBundleGetIdentifier(bundle: CFBundleRef) -> CFStringRef;
}

// NSArray / NSNumber / NSString / NSProcessInfo.
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

// NSRunningApplication. The app links AppKit through wxWidgets anyway; the
// example needs it named.
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    /// `AVMediaType const AVMediaTypeAudio` (an NSString).
    pub static AVMediaTypeAudio: Id;
}

#[link(name = "objc")]
unsafe extern "C" {
    pub fn objc_getClass(name: *const c_char) -> Id;
    pub fn sel_registerName(name: *const c_char) -> Sel;
    /// Called through a pointer cast to the method's real signature.
    pub fn objc_msgSend();
    pub fn objc_autoreleasePoolPush() -> *mut c_void;
    pub fn objc_autoreleasePoolPop(pool: *mut c_void);
}

// libSystem (always linked).
unsafe extern "C" {
    pub fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    pub fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    pub fn proc_pidpath(pid: c_int, buffer: *mut c_void, buffersize: u32) -> c_int;
    pub fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *mut c_void,
        newlen: usize,
    ) -> c_int;
}

/// An owned CoreFoundation object, or an Objective-C object we hold a
/// reference to (`CFRelease` works on both); released on drop. Null allowed.
pub struct Cf(pub CFTypeRef);

impl Cf {
    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: we own one reference.
            unsafe { CFRelease(self.0) };
        }
    }
}

// SAFETY: CF objects' retain counts are thread-safe; the ones we keep
// (strings, dictionaries, a tap description we no longer change from two
// threads) are only used by one thread at a time.
unsafe impl Send for Cf {}

/// A new CFString.
pub fn cf_string(s: &str) -> Cf {
    // SAFETY: valid UTF-8 bytes and their length.
    Cf(unsafe { CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as CFIndex, kCFStringEncodingUTF8, 0) })
}

/// A new CFNumber holding a 32-bit integer.
pub fn cf_i32(v: i32) -> Cf {
    // SAFETY: a pointer to an i32 for kCFNumberSInt32Type.
    Cf(unsafe { CFNumberCreate(std::ptr::null(), kCFNumberSInt32Type, &v as *const i32 as *const c_void) })
}

/// A new CFArray of the given objects (retained by the array).
pub fn cf_array(items: &[CFTypeRef]) -> Cf {
    // SAFETY: `items` are live CF objects; the callbacks retain them.
    Cf(unsafe { CFArrayCreate(std::ptr::null(), items.as_ptr(), items.len() as CFIndex, &kCFTypeArrayCallBacks) })
}

/// A new CFDictionary with string keys.
pub fn cf_dict(pairs: &[(&str, CFTypeRef)]) -> Cf {
    let keys: Vec<Cf> = pairs.iter().map(|(k, _)| cf_string(k)).collect();
    let kp: Vec<CFTypeRef> = keys.iter().map(|k| k.0).collect();
    let vp: Vec<CFTypeRef> = pairs.iter().map(|(_, v)| *v).collect();
    // SAFETY: as many live keys as values; the callbacks retain both.
    Cf(unsafe {
        CFDictionaryCreate(
            std::ptr::null(),
            kp.as_ptr(),
            vp.as_ptr(),
            kp.len() as CFIndex,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    })
}

/// A CFString's (or NSString's) text ("" for null or not a string).
///
/// # Safety
/// `s` is null or a live CF object.
pub unsafe fn string_of(s: CFStringRef) -> String {
    if s.is_null() {
        return String::new();
    }
    unsafe {
        if CFGetTypeID(s) != CFStringGetTypeID() {
            return String::new();
        }
        let len = CFStringGetLength(s);
        let cap = CFStringGetMaximumSizeForEncoding(len, kCFStringEncodingUTF8).max(0) as usize + 1;
        let mut buf = vec![0u8; cap];
        if CFStringGetCString(s, buf.as_mut_ptr() as *mut c_char, cap as CFIndex, kCFStringEncodingUTF8) == 0 {
            return String::new();
        }
        CStr::from_bytes_until_nul(&buf).map(|c| c.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

// ------------------------------------------------------- Objective-C sends

/// A selector.
pub fn sel(name: &CStr) -> Sel {
    // SAFETY: a NUL-terminated name.
    unsafe { sel_registerName(name.as_ptr()) }
}

/// A class by name (null if it isn't loaded, e.g. `CATapDescription` before
/// macOS 14.2).
pub fn class(name: &CStr) -> Id {
    // SAFETY: a NUL-terminated name.
    unsafe { objc_getClass(name.as_ptr()) }
}

/// `[obj sel]` returning an object (or nothing).
///
/// # Safety
/// `obj` is a live object or class that answers `s`, which takes no
/// arguments and returns an object, `void`, or nothing we read.
pub unsafe fn send0(obj: Id, s: &CStr) -> Id {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f(obj, sel(s))
    }
}

/// `[obj sel]` returning an `NSInteger` / `NSUInteger` (as `isize`).
///
/// # Safety
/// As for [`send0`], for a method returning a pointer-sized integer.
pub unsafe fn send0_int(obj: Id, s: &CStr) -> isize {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel) -> isize = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f(obj, sel(s))
    }
}

/// `[obj sel:arg]` with an object (or pointer) argument, returning an
/// object.
///
/// # Safety
/// As for [`send0`], with one object argument.
pub unsafe fn send1(obj: Id, s: &CStr, arg: *const c_void) -> Id {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, *const c_void) -> Id =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f(obj, sel(s), arg)
    }
}

/// `[obj sel:arg]` with an object argument, returning an `NSInteger`.
///
/// # Safety
/// As for [`send1`], for a method returning a pointer-sized integer.
pub unsafe fn send1_int(obj: Id, s: &CStr, arg: *const c_void) -> isize {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, *const c_void) -> isize =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f(obj, sel(s), arg)
    }
}

/// `[obj sel:arg]` with an `int` (`pid_t`) argument, returning an object.
///
/// # Safety
/// As for [`send0`], with one `int` argument.
pub unsafe fn send_i32(obj: Id, s: &CStr, arg: i32) -> Id {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, i32) -> Id = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f(obj, sel(s), arg)
    }
}

/// `[obj sel:arg]` with a `BOOL` argument, returning nothing.
///
/// # Safety
/// As for [`send0`], with one `BOOL` argument (one byte on every Mac:
/// `signed char` on x86_64, `bool` on arm64).
pub unsafe fn send_bool(obj: Id, s: &CStr, arg: bool) {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, i8) = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f(obj, sel(s), arg as i8);
    }
}

/// `[obj respondsToSelector:s]`.
///
/// # Safety
/// `obj` is a live object or class.
pub unsafe fn responds(obj: Id, s: &CStr) -> bool {
    unsafe {
        let f: unsafe extern "C" fn(Id, Sel, Sel) -> i8 = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f(obj, sel(c"respondsToSelector:"), sel(s)) != 0
    }
}

/// Runs `f` inside an autorelease pool (what Cocoa autoreleases on the way
/// is let go at the end, on threads that have no pool of their own).
pub fn with_pool<T>(f: impl FnOnce() -> T) -> T {
    struct Pool(*mut c_void);
    impl Drop for Pool {
        fn drop(&mut self) {
            // SAFETY: popping the pool pushed below, on the same thread.
            unsafe { objc_autoreleasePoolPop(self.0) };
        }
    }
    // SAFETY: pushes a pool for this thread.
    let _pool = Pool(unsafe { objc_autoreleasePoolPush() });
    f()
}
