//! An Audio Unit's own Cocoa editor (`kAudioUnitProperty_CocoaUI`): a
//! factory class in a bundle the plugin names, asked for an `NSView` with
//! `uiViewForAudioUnit:withSize:`. Plain `objc_msgSend` calls, each cast to
//! the method's signature. The generic view Apple's AUs fall back on is not
//! used: FastEdit lists their parameters itself.

use std::ffi::c_void;

use super::ffi::*;
use crate::{Error, failed};

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct NSSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct NSRect {
    x: f64,
    y: f64,
    size: NSSize,
}

type Id = *mut c_void;

/// `[obj sel]` returning an object.
unsafe fn send0(obj: Id, s: &std::ffi::CStr) -> Id {
    // SAFETY: the caller sends a selector taking no arguments and returning
    // an object (or nothing) to a live object or class.
    unsafe {
        let f: unsafe extern "C" fn(Id, Id) -> Id = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f(obj, sel(s))
    }
}

/// `[obj sel:arg]` with an object (or pointer) argument, returning an object.
unsafe fn send1(obj: Id, s: &std::ffi::CStr, arg: *const c_void) -> Id {
    // SAFETY: as for `send0`, with one pointer-sized argument.
    unsafe {
        let f: unsafe extern "C" fn(Id, Id, *const c_void) -> Id =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f(obj, sel(s), arg)
    }
}

/// `[obj respondsToSelector:s]`.
unsafe fn responds(obj: Id, s: &std::ffi::CStr) -> bool {
    // SAFETY: NSObject's method; BOOL is one byte on every Mac.
    unsafe {
        let f: unsafe extern "C" fn(Id, Id, Id) -> i8 = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        f(obj, sel(c"respondsToSelector:"), sel(s)) != 0
    }
}

/// `[view frame]`.
unsafe fn frame(view: Id) -> NSRect {
    // SAFETY: NSView's `frame`; a 32-byte struct comes back in memory on
    // x86_64 (`_stret`) and in registers on arm64.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        {
            let mut r = NSRect::default();
            let f: unsafe extern "C" fn(*mut NSRect, Id, Id) = std::mem::transmute(objc_msgSend_stret as unsafe extern "C" fn());
            f(&mut r, view, sel(c"frame"));
            r
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let f: unsafe extern "C" fn(Id, Id) -> NSRect = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            f(view, sel(c"frame"))
        }
    }
}

/// Runs `f` inside an autorelease pool, so what Cocoa autoreleases on the
/// way (the view factory's temporaries, a removed view) is let go before
/// the Audio Unit itself can be disposed of.
fn pooled<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: a matched push and pop on this thread.
    unsafe {
        let pool = objc_autoreleasePoolPush();
        let r = f();
        objc_autoreleasePoolPop(pool);
        r
    }
}

/// An open editor view (retained; released by [`close`]).
pub(crate) struct View(Id);

/// Whether the plugin names a Cocoa view.
pub(crate) fn has_view(unit: AudioUnit) -> bool {
    let mut size = 0u32;
    let mut writable = 0u8;
    // SAFETY: a live unit and out-pointers of the right types.
    let st = unsafe {
        AudioUnitGetPropertyInfo(unit, kAudioUnitProperty_CocoaUI, kAudioUnitScope_Global, 0, &mut size, &mut writable)
    };
    st == noErr && size as usize >= 2 * std::mem::size_of::<*const c_void>()
}

/// Make the plugin's view and put it in `parent` (an `NSView*`). Returns it
/// and its size in points.
///
/// # Safety
/// `unit` is a live Audio Unit and `parent` a live `NSView` that outlives
/// the view; main thread only.
pub(crate) unsafe fn open(unit: AudioUnit, parent: *mut c_void) -> Result<(View, (u32, u32)), Error> {
    let none = || Error::NotSupported("This plugin has no editor of its own.".into());
    if parent.is_null() {
        return Err(failed("There's no window to put the plugin's editor in."));
    }
    let mut size = 0u32;
    let mut writable = 0u8;
    let ptr = std::mem::size_of::<*const c_void>();
    // SAFETY: a live unit and out-pointers of the right types.
    let st = unsafe {
        AudioUnitGetPropertyInfo(unit, kAudioUnitProperty_CocoaUI, kAudioUnitScope_Global, 0, &mut size, &mut writable)
    };
    if st != noErr || (size as usize) < 2 * ptr {
        return Err(none());
    }
    // AudioUnitCocoaViewInfo: the bundle's URL, then one or more class
    // names; all of them ours to release.
    let count = size as usize / ptr;
    let mut info: Vec<*const c_void> = vec![std::ptr::null(); count];
    let mut got = (count * ptr) as u32;
    // SAFETY: a buffer of `size` bytes, pointer-aligned.
    let st = unsafe {
        AudioUnitGetProperty(
            unit,
            kAudioUnitProperty_CocoaUI,
            kAudioUnitScope_Global,
            0,
            info.as_mut_ptr() as *mut c_void,
            &mut got,
        )
    };
    if st != noErr {
        return Err(none());
    }
    let owned: Vec<Cf> = info.iter().take(got as usize / ptr).map(|&p| Cf(p)).collect();
    let (url, class_name) = match owned.as_slice() {
        [url, class_name, ..] if !url.is_null() && !class_name.is_null() => (url.0, class_name.0),
        _ => return Err(none()),
    };
    pooled(|| {
        // SAFETY: CF/Objective-C calls on live objects; CFString and NSString
        // are toll-free bridged.
        unsafe {
            let path = Cf(CFURLCopyFileSystemPath(url, kCFURLPOSIXPathStyle));
            if path.is_null() {
                return Err(none());
            }
            let ns_bundle = class(c"NSBundle");
            if ns_bundle.is_null() {
                return Err(none());
            }
            let bundle = send1(ns_bundle, c"bundleWithPath:", path.0);
            if bundle.is_null() {
                return Err(failed("The plugin's editor could not be found."));
            }
            let cls = send1(bundle, c"classNamed:", class_name);
            if cls.is_null() {
                return Err(failed("The plugin's editor could not be loaded."));
            }
            let factory = send0(send0(cls, c"alloc"), c"init");
            if factory.is_null() {
                return Err(failed("The plugin's editor could not be loaded."));
            }
            if !responds(factory, c"uiViewForAudioUnit:withSize:") {
                send0(factory, c"release");
                return Err(none());
            }
            let make: unsafe extern "C" fn(Id, Id, AudioUnit, NSSize) -> Id =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let view = make(factory, sel(c"uiViewForAudioUnit:withSize:"), unit, NSSize::default());
            if view.is_null() {
                send0(factory, c"release");
                return Err(failed("The plugin's editor would not open."));
            }
            send0(view, c"retain");
            send0(factory, c"release");
            send1(parent, c"addSubview:", view);
            let r = frame(view);
            Ok((View(view), size_of_rect(&r)))
        }
    })
}

fn size_of_rect(r: &NSRect) -> (u32, u32) {
    let px = |v: f64| if v.is_finite() && v > 0.0 { v.round().min(16_384.0) as u32 } else { 0 };
    match (px(r.size.width), px(r.size.height)) {
        (0, _) | (_, 0) => (640, 400),
        s => s,
    }
}

/// The view's size now.
pub(crate) fn size(v: &View) -> (u32, u32) {
    // SAFETY: a live, retained view.
    size_of_rect(&unsafe { frame(v.0) })
}

/// Take the view out of its window and let it go.
pub(crate) fn close(v: View) {
    pooled(|| {
        // SAFETY: a live view we retained once.
        unsafe {
            send0(v.0, c"removeFromSuperview");
            send0(v.0, c"release");
        }
    });
}
