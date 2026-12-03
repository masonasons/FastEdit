//! The few AudioToolbox, CoreFoundation and Objective-C runtime calls the
//! Audio Unit host needs, declared by hand from the macOS SDK headers
//! (AudioComponent.h, AUComponent.h, AudioUnitProperties.h,
//! AudioUnitUtilities.h, CoreAudioBaseTypes.h, CFPropertyList.h, objc.h).

#![allow(non_camel_case_types, non_snake_case, non_upper_case_globals, dead_code)]

use std::ffi::{c_char, c_void};

pub type OSStatus = i32;
pub type OSType = u32;
pub type Boolean = u8;
pub type AudioComponent = *mut c_void;
pub type AudioUnit = *mut c_void;
pub type AUEventListenerRef = *mut c_void;

pub type CFTypeRef = *const c_void;
pub type CFStringRef = *const c_void;
pub type CFArrayRef = *const c_void;
pub type CFDataRef = *const c_void;
pub type CFDictionaryRef = *const c_void;
pub type CFMutableDictionaryRef = *mut c_void;
pub type CFURLRef = *const c_void;
pub type CFErrorRef = *mut c_void;
pub type CFRunLoopRef = *mut c_void;
pub type CFAllocatorRef = *const c_void;
pub type CFIndex = isize;
pub type CFTypeID = usize;
pub type CFOptionFlags = usize;

pub const noErr: OSStatus = 0;

// Scopes.
pub const kAudioUnitScope_Global: u32 = 0;
pub const kAudioUnitScope_Input: u32 = 1;
pub const kAudioUnitScope_Output: u32 = 2;

// Properties.
pub const kAudioUnitProperty_ClassInfo: u32 = 0;
pub const kAudioUnitProperty_ParameterList: u32 = 3;
pub const kAudioUnitProperty_ParameterInfo: u32 = 4;
pub const kAudioUnitProperty_StreamFormat: u32 = 8;
pub const kAudioUnitProperty_Latency: u32 = 12;
pub const kAudioUnitProperty_MaximumFramesPerSlice: u32 = 14;
pub const kAudioUnitProperty_ParameterValueStrings: u32 = 16;
pub const kAudioUnitProperty_TailTime: u32 = 20;
pub const kAudioUnitProperty_SetRenderCallback: u32 = 23;
pub const kAudioUnitProperty_FactoryPresets: u32 = 24;
pub const kAudioUnitProperty_CurrentPreset: u32 = 28;
pub const kAudioUnitProperty_CocoaUI: u32 = 31;
pub const kAudioUnitProperty_ParameterStringFromValue: u32 = 33;
pub const kAudioUnitProperty_ParameterClumpName: u32 = 35;
pub const kAudioUnitProperty_PresentPreset: u32 = 36;
pub const kAudioUnitProperty_OfflineRender: u32 = 37;
pub const kAudioUnitProperty_ParameterValueFromString: u32 = 38;

// Events.
pub const kAudioUnitEvent_ParameterValueChange: u32 = 0;
pub const kAUParameterListener_AnyParameter: u32 = 0xFFFF_FFFF;

// Render action flags.
pub const kAudioUnitRenderAction_OutputIsSilence: u32 = 1 << 4;

// Time stamp flags.
pub const kAudioTimeStampSampleTimeValid: u32 = 1;

// Stream formats.
pub const kAudioFormatLinearPCM: u32 = u32::from_be_bytes(*b"lpcm");
pub const kAudioFormatFlagIsFloat: u32 = 1 << 0;
pub const kAudioFormatFlagIsPacked: u32 = 1 << 3;
pub const kAudioFormatFlagIsNonInterleaved: u32 = 1 << 5;

// Component flags.
pub const kAudioComponentFlag_IsV3AudioUnit: u32 = 4;
pub const kAudioComponentFlag_RequiresAsyncInstantiation: u32 = 8;

// CoreFoundation.
pub const kCFStringEncodingUTF8: u32 = 0x0800_0100;
pub const kCFPropertyListImmutable: CFOptionFlags = 0;
pub const kCFPropertyListXMLFormat_v1_0: CFIndex = 100;
pub const kCFPropertyListBinaryFormat_v1_0: CFIndex = 200;
pub const kCFNumberSInt64Type: CFIndex = 4;
pub const kCFURLPOSIXPathStyle: CFIndex = 0;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct AudioComponentDescription {
    pub componentType: OSType,
    pub componentSubType: OSType,
    pub componentManufacturer: OSType,
    pub componentFlags: u32,
    pub componentFlagsMask: u32,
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

/// An `AudioBufferList` with room for two buffers (FastEdit hands Audio
/// Units mono or stereo, non-interleaved: one buffer per channel).
#[repr(C)]
pub struct AudioBufferList2 {
    pub mNumberBuffers: u32,
    pub mBuffers: [AudioBuffer; 2],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SMPTETime {
    pub mSubframes: i16,
    pub mSubframeDivisor: i16,
    pub mCounter: u32,
    pub mType: u32,
    pub mFlags: u32,
    pub mHours: i16,
    pub mMinutes: i16,
    pub mSeconds: i16,
    pub mFrames: i16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct AudioTimeStamp {
    pub mSampleTime: f64,
    pub mHostTime: u64,
    pub mRateScalar: f64,
    pub mWordClockTime: u64,
    pub mSMPTETime: SMPTETime,
    pub mFlags: u32,
    pub mReserved: u32,
}

pub type AURenderCallback = unsafe extern "C" fn(
    inRefCon: *mut c_void,
    ioActionFlags: *mut u32,
    inTimeStamp: *const AudioTimeStamp,
    inBusNumber: u32,
    inNumberFrames: u32,
    ioData: *mut AudioBufferList,
) -> OSStatus;

#[repr(C)]
pub struct AURenderCallbackStruct {
    pub inputProc: Option<AURenderCallback>,
    pub inputProcRefCon: *mut c_void,
}

#[repr(C)]
pub struct AudioUnitParameterInfo {
    pub name: [c_char; 52],
    pub unitName: CFStringRef,
    pub clumpID: u32,
    pub cfNameString: CFStringRef,
    pub unit: u32,
    pub minValue: f32,
    pub maxValue: f32,
    pub defaultValue: f32,
    pub flags: u32,
}

#[repr(C)]
pub struct AudioUnitParameterStringFromValue {
    pub inParamID: u32,
    pub inValue: *const f32,
    pub outString: CFStringRef,
}

#[repr(C)]
pub struct AudioUnitParameterValueFromString {
    pub inParamID: u32,
    pub inString: CFStringRef,
    pub outValue: f32,
}

#[repr(C)]
pub struct AudioUnitParameterNameInfo {
    pub inID: u32,
    pub inDesiredLength: i32,
    pub outName: CFStringRef,
}

#[repr(C)]
pub struct AUPreset {
    pub presetNumber: i32,
    pub presetName: CFStringRef,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioUnitParameter {
    pub mAudioUnit: AudioUnit,
    pub mParameterID: u32,
    pub mScope: u32,
    pub mElement: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioUnitProperty {
    pub mAudioUnit: AudioUnit,
    pub mPropertyID: u32,
    pub mScope: u32,
    pub mElement: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union AudioUnitEventArgument {
    pub mParameter: AudioUnitParameter,
    pub mProperty: AudioUnitProperty,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioUnitEvent {
    pub mEventType: u32,
    pub mArgument: AudioUnitEventArgument,
}

pub type AUEventListenerProc = unsafe extern "C" fn(
    inCallbackRefCon: *mut c_void,
    inObject: *mut c_void,
    inEvent: *const AudioUnitEvent,
    inEventHostTime: u64,
    inParameterValue: f32,
);

pub type AudioUnitPropertyListenerProc =
    unsafe extern "C" fn(inRefCon: *mut c_void, inUnit: AudioUnit, inID: u32, inScope: u32, inElement: u32);

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    pub fn AudioComponentFindNext(inComponent: AudioComponent, inDesc: *const AudioComponentDescription) -> AudioComponent;
    pub fn AudioComponentCopyName(inComponent: AudioComponent, outName: *mut CFStringRef) -> OSStatus;
    pub fn AudioComponentGetDescription(inComponent: AudioComponent, outDesc: *mut AudioComponentDescription) -> OSStatus;
    pub fn AudioComponentGetVersion(inComponent: AudioComponent, outVersion: *mut u32) -> OSStatus;
    pub fn AudioComponentInstanceNew(inComponent: AudioComponent, outInstance: *mut AudioUnit) -> OSStatus;
    pub fn AudioComponentInstanceDispose(inInstance: AudioUnit) -> OSStatus;

    pub fn AudioUnitInitialize(inUnit: AudioUnit) -> OSStatus;
    pub fn AudioUnitUninitialize(inUnit: AudioUnit) -> OSStatus;
    pub fn AudioUnitGetPropertyInfo(
        inUnit: AudioUnit,
        inID: u32,
        inScope: u32,
        inElement: u32,
        outDataSize: *mut u32,
        outWritable: *mut Boolean,
    ) -> OSStatus;
    pub fn AudioUnitGetProperty(
        inUnit: AudioUnit,
        inID: u32,
        inScope: u32,
        inElement: u32,
        outData: *mut c_void,
        ioDataSize: *mut u32,
    ) -> OSStatus;
    pub fn AudioUnitSetProperty(
        inUnit: AudioUnit,
        inID: u32,
        inScope: u32,
        inElement: u32,
        inData: *const c_void,
        inDataSize: u32,
    ) -> OSStatus;
    pub fn AudioUnitAddPropertyListener(
        inUnit: AudioUnit,
        inID: u32,
        inProc: AudioUnitPropertyListenerProc,
        inProcUserData: *mut c_void,
    ) -> OSStatus;
    pub fn AudioUnitRemovePropertyListenerWithUserData(
        inUnit: AudioUnit,
        inID: u32,
        inProc: AudioUnitPropertyListenerProc,
        inProcUserData: *mut c_void,
    ) -> OSStatus;
    pub fn AudioUnitGetParameter(inUnit: AudioUnit, inID: u32, inScope: u32, inElement: u32, outValue: *mut f32) -> OSStatus;
    pub fn AudioUnitSetParameter(
        inUnit: AudioUnit,
        inID: u32,
        inScope: u32,
        inElement: u32,
        inValue: f32,
        inBufferOffsetInFrames: u32,
    ) -> OSStatus;
    pub fn AudioUnitRender(
        inUnit: AudioUnit,
        ioActionFlags: *mut u32,
        inTimeStamp: *const AudioTimeStamp,
        inOutputBusNumber: u32,
        inNumberFrames: u32,
        ioData: *mut AudioBufferList,
    ) -> OSStatus;
    pub fn AudioUnitReset(inUnit: AudioUnit, inScope: u32, inElement: u32) -> OSStatus;

    pub fn AUEventListenerCreate(
        inProc: AUEventListenerProc,
        inUserData: *mut c_void,
        inRunLoop: CFRunLoopRef,
        inRunLoopMode: CFStringRef,
        inNotificationInterval: f32,
        inNotificationLatency: f32,
        outListener: *mut AUEventListenerRef,
    ) -> OSStatus;
    pub fn AUEventListenerAddEventType(
        inListener: AUEventListenerRef,
        inObject: *mut c_void,
        inEvent: *const AudioUnitEvent,
    ) -> OSStatus;
    pub fn AUListenerDispose(inListener: AUEventListenerRef) -> OSStatus;
    pub fn AUParameterListenerNotify(
        inSendingListener: AUEventListenerRef,
        inSendingObject: *mut c_void,
        inParameter: *const AudioUnitParameter,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub static kCFRunLoopCommonModes: CFStringRef;

    pub fn CFRelease(cf: CFTypeRef);
    pub fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    pub fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;
    pub fn CFStringGetTypeID() -> CFTypeID;
    pub fn CFNumberGetTypeID() -> CFTypeID;
    pub fn CFDictionaryGetTypeID() -> CFTypeID;
    pub fn CFArrayGetTypeID() -> CFTypeID;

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

    pub fn CFArrayGetCount(a: CFArrayRef) -> CFIndex;
    pub fn CFArrayGetValueAtIndex(a: CFArrayRef, idx: CFIndex) -> *const c_void;

    pub fn CFDataCreate(alloc: CFAllocatorRef, bytes: *const u8, length: CFIndex) -> CFDataRef;
    pub fn CFDataGetLength(d: CFDataRef) -> CFIndex;
    pub fn CFDataGetBytePtr(d: CFDataRef) -> *const u8;

    pub fn CFPropertyListCreateData(
        alloc: CFAllocatorRef,
        propertyList: CFTypeRef,
        format: CFIndex,
        options: CFOptionFlags,
        error: *mut CFErrorRef,
    ) -> CFDataRef;
    pub fn CFPropertyListCreateWithData(
        alloc: CFAllocatorRef,
        data: CFDataRef,
        options: CFOptionFlags,
        format: *mut CFIndex,
        error: *mut CFErrorRef,
    ) -> CFTypeRef;

    pub fn CFDictionaryGetValue(d: CFDictionaryRef, key: *const c_void) -> *const c_void;
    pub fn CFDictionaryCreateMutableCopy(alloc: CFAllocatorRef, capacity: CFIndex, d: CFDictionaryRef)
    -> CFMutableDictionaryRef;
    pub fn CFDictionarySetValue(d: CFMutableDictionaryRef, key: *const c_void, value: *const c_void);

    pub fn CFNumberGetValue(n: CFTypeRef, theType: CFIndex, valuePtr: *mut c_void) -> Boolean;
    pub fn CFURLCopyFileSystemPath(url: CFURLRef, style: CFIndex) -> CFStringRef;
    pub fn CFRunLoopGetMain() -> CFRunLoopRef;
}

// NSBundle (for Cocoa views) lives in Foundation; the app links AppKit
// through wxWidgets anyway.
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "objc")]
unsafe extern "C" {
    pub fn objc_getClass(name: *const c_char) -> *mut c_void;
    pub fn sel_registerName(name: *const c_char) -> *mut c_void;
    /// Called through a pointer cast to the method's real signature.
    pub fn objc_msgSend();
    /// x86_64 only: methods returning large structs (NSRect).
    #[cfg(target_arch = "x86_64")]
    pub fn objc_msgSend_stret();
    pub fn objc_autoreleasePoolPush() -> *mut c_void;
    pub fn objc_autoreleasePoolPop(pool: *mut c_void);
}

/// An owned CoreFoundation object (released on drop; null allowed).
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

/// A new CFString.
pub fn cf_string(s: &str) -> Cf {
    // SAFETY: valid UTF-8 bytes and their length.
    Cf(unsafe { CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as CFIndex, kCFStringEncodingUTF8, 0) })
}

/// A CFString's text ("" for null or not a string).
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
        crate::c_text(&buf)
    }
}

/// A selector.
pub fn sel(name: &std::ffi::CStr) -> *mut c_void {
    // SAFETY: a NUL-terminated name.
    unsafe { sel_registerName(name.as_ptr()) }
}

/// A class by name (null if it isn't loaded).
pub fn class(name: &std::ffi::CStr) -> *mut c_void {
    // SAFETY: a NUL-terminated name.
    unsafe { objc_getClass(name.as_ptr()) }
}
