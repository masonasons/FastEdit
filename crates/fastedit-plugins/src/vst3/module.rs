//! Loading `.vst3` modules on each OS.
//!
//! A `.vst3` is either a plain library (old Windows plugins) or a bundle
//! folder holding one per platform:
//!
//! - Windows: `X.vst3/Contents/x86_64-win/X.vst3`, with `InitDll` called if
//!   it exists.
//! - macOS: `X.vst3/Contents/MacOS/<CFBundleExecutable>`, with `bundleEntry`
//!   given the bundle's `CFBundleRef`.
//! - Linux: `X.vst3/Contents/x86_64-linux/X.so`, with `ModuleEntry` given
//!   the library handle.
//!
//! Like FastRoute, modules are never unloaded and the exit functions never
//! called: unmapping a plugin's code underneath its own worker threads isn't
//! worth the address space it recovers.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use vst3::ComPtr;
use vst3::Steinberg::IPluginFactory;

use crate::{Error, failed};

/// Which OS's bundle layout to resolve (a parameter so every layout can be
/// tested anywhere).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Os {
    Windows,
    MacOs,
    Linux,
}

impl Os {
    pub const HOST: Os = if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::MacOs
    } else {
        Os::Linux
    };
}

/// The architecture folder names to try, best first.
fn arch_dirs(os: Os, arch: &str) -> Vec<String> {
    match os {
        Os::Windows => match arch {
            "aarch64" => vec!["arm64-win".into(), "arm64ec-win".into(), "arm64x-win".into()],
            "x86" => vec!["x86-win".into()],
            // FastRoute's list: the standard name, then two seen in the wild.
            _ => vec!["x86_64-win".into(), "Windows".into(), "x86_64".into()],
        },
        Os::Linux => vec![format!("{}-linux", if arch == "x86" { "i386" } else { arch })],
        Os::MacOs => vec!["MacOS".into()],
    }
}

/// `CFBundleExecutable` from a bundle's `Info.plist`, read without a plist
/// parser: the string after its key.
pub(crate) fn plist_executable(plist: &str) -> Option<String> {
    let after = &plist[plist.find("<key>CFBundleExecutable</key>")? + 29..];
    let start = after.find("<string>")? + 8;
    let end = after[start..].find("</string>")? + start;
    let s = after[start..end].trim();
    (!s.is_empty()).then(|| s.to_string())
}

/// The library file inside the bundle `path` for `os` and `arch` (as in
/// `std::env::consts::ARCH`), in order of preference. A path that is a file
/// is its own library.
pub(crate) fn candidates(path: &Path, os: Os, arch: &str) -> Vec<PathBuf> {
    if path.is_file() {
        return vec![path.to_path_buf()];
    }
    let leaf = path.file_name().map(|s| s.to_os_string()).unwrap_or_default();
    let stem = path.file_stem().map(|s| s.to_os_string()).unwrap_or_default();
    let contents = path.join("Contents");
    match os {
        Os::Windows => arch_dirs(os, arch).iter().map(|a| contents.join(a).join(&leaf)).collect(),
        Os::Linux => {
            let mut so = stem.clone();
            so.push(".so");
            arch_dirs(os, arch).iter().map(|a| contents.join(a).join(&so)).collect()
        }
        Os::MacOs => {
            let exe = std::fs::read_to_string(contents.join("Info.plist"))
                .ok()
                .and_then(|p| plist_executable(&p))
                .map(Into::into)
                .unwrap_or(stem);
            vec![contents.join("MacOS").join(exe)]
        }
    }
}

/// The library to load for the `.vst3` module at `path` on this computer,
/// if it has one.
pub fn vst3_binary(path: &Path) -> Option<PathBuf> {
    candidates(path, Os::HOST, std::env::consts::ARCH).into_iter().find(|p| p.is_file())
}

/// The module's exit function (`ExitDll`, `ModuleExit`, `bundleExit`).
type ExitFn = unsafe extern "system" fn() -> bool;

struct Loaded(PathBuf, ComPtr<IPluginFactory>, Option<ExitFn>);
// SAFETY: the factory pointer is only cloned out of this list (an atomic
// reference count in any real plugin) and used on the thread that asked.
unsafe impl Send for Loaded {}

static MODULES: Mutex<Vec<Loaded>> = Mutex::new(Vec::new());

/// The plugin factory of the module at `path`, loading it the first time.
pub(crate) fn factory_for(path: &Path) -> Result<ComPtr<IPluginFactory>, Error> {
    let mut list = MODULES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = list.iter().find(|m| m.0 == path) {
        return Ok(m.1.clone());
    }
    let bin = vst3_binary(path)
        .ok_or_else(|| failed(format!("{} does not contain a plugin for this computer.", path.display())))?;
    // SAFETY: loading a plugin runs its code; that's what hosting is.
    let (factory, exit) = unsafe { load(path, &bin)? };
    list.push(Loaded(path.to_path_buf(), factory.clone(), exit));
    Ok(factory)
}

/// Let every loaded module shut itself down: release its factory and call
/// its exit function, as the VST3 module rules ask before a module goes
/// away. Without it some plugins crash as the process exits (their
/// statics torn down under threads still running). Call once at exit, when
/// no plugin is left; the libraries stay mapped.
pub(crate) fn shutdown() {
    let list = std::mem::take(&mut *MODULES.lock().unwrap_or_else(|e| e.into_inner()));
    for Loaded(_, factory, exit) in list {
        drop(factory);
        if let Some(exit) = exit {
            // SAFETY: the module's own exit function, called once.
            unsafe { exit() };
        }
    }
}

/// The module's exit function, if it has one.
fn exit_fn(lib: &libloading::Library, names: &[&[u8]]) -> Option<ExitFn> {
    names.iter().find_map(|n| unsafe { lib.get::<ExitFn>(n) }.ok().map(|s| *s))
}

type GetFactory = unsafe extern "system" fn() -> *mut IPluginFactory;

unsafe fn factory_from(lib: &libloading::Library, path: &Path) -> Result<ComPtr<IPluginFactory>, Error> {
    let get: libloading::Symbol<GetFactory> = unsafe { lib.get(b"GetPluginFactory\0") }
        .map_err(|_| failed(format!("{} is not a VST3 plugin: it has no plugin factory.", path.display())))?;
    // GetPluginFactory hands over a reference.
    unsafe { ComPtr::from_raw(get()) }
        .ok_or_else(|| failed(format!("{} gave no plugin factory.", path.display())))
}

#[cfg(windows)]
unsafe fn load(path: &Path, bin: &Path) -> Result<(ComPtr<IPluginFactory>, Option<ExitFn>), Error> {
    let lib = unsafe { libloading::Library::new(bin) }
        .map_err(|e| failed(format!("{} could not be loaded: {e}.", bin.display())))?;
    if let Ok(init) = unsafe { lib.get::<unsafe extern "system" fn() -> bool>(b"InitDll\0") }
        && !unsafe { init() }
    {
        return Err(failed(format!("{} refused to initialise.", path.display())));
    }
    let f = unsafe { factory_from(&lib, path)? };
    let exit = exit_fn(&lib, &[b"ExitDll\0"]);
    std::mem::forget(lib);
    Ok((f, exit))
}

#[cfg(target_os = "linux")]
unsafe fn load(path: &Path, bin: &Path) -> Result<(ComPtr<IPluginFactory>, Option<ExitFn>), Error> {
    use libloading::os::unix::{Library, RTLD_LAZY, RTLD_LOCAL};
    let lib = unsafe { Library::open(Some(bin), RTLD_LAZY | RTLD_LOCAL) }
        .map_err(|e| failed(format!("{} could not be loaded: {e}.", bin.display())))?;
    let handle = lib.into_raw();
    // SAFETY: the handle just came from `into_raw`.
    let lib = unsafe { Library::from_raw(handle) };
    match unsafe { lib.get::<unsafe extern "system" fn(*mut c_void) -> bool>(b"ModuleEntry\0") } {
        Ok(entry) => {
            if !unsafe { entry(handle) } {
                return Err(failed(format!("{} refused to initialise.", path.display())));
            }
        }
        Err(_) => return Err(failed(format!("{} is not a VST3 plugin: it has no ModuleEntry.", path.display()))),
    }
    let lib: libloading::Library = lib.into();
    let f = unsafe { factory_from(&lib, path)? };
    let exit = exit_fn(&lib, &[b"ModuleExit\0"]);
    std::mem::forget(lib);
    Ok((f, exit))
}

#[cfg(target_os = "macos")]
mod cf {
    use std::ffi::c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub fn CFURLCreateFromFileSystemRepresentation(
            alloc: *const c_void,
            buf: *const u8,
            len: isize,
            is_dir: u8,
        ) -> *const c_void;
        pub fn CFBundleCreate(alloc: *const c_void, url: *const c_void) -> *mut c_void;
        pub fn CFRelease(cf: *const c_void);
    }
}

#[cfg(target_os = "macos")]
unsafe fn load(path: &Path, bin: &Path) -> Result<(ComPtr<IPluginFactory>, Option<ExitFn>), Error> {
    use std::os::unix::ffi::OsStrExt;
    let lib = unsafe { libloading::Library::new(bin) }
        .map_err(|e| failed(format!("{} could not be loaded: {e}.", bin.display())))?;
    let bytes = path.as_os_str().as_bytes();
    // The bundle reference is kept for the life of the process, like the
    // library.
    let bundle = unsafe {
        let url = cf::CFURLCreateFromFileSystemRepresentation(std::ptr::null(), bytes.as_ptr(), bytes.len() as isize, 1);
        let b = if url.is_null() { std::ptr::null_mut() } else { cf::CFBundleCreate(std::ptr::null(), url) };
        if !url.is_null() {
            cf::CFRelease(url);
        }
        b
    };
    type Entry = unsafe extern "C" fn(*mut c_void) -> bool;
    let entry = unsafe { lib.get::<Entry>(b"bundleEntry\0").or_else(|_| lib.get::<Entry>(b"BundleEntry\0")) };
    if let Ok(entry) = entry
        && !unsafe { entry(bundle) }
    {
        return Err(failed(format!("{} refused to initialise.", path.display())));
    }
    let f = unsafe { factory_from(&lib, path)? };
    let exit = exit_fn(&lib, &[b"bundleExit\0", b"BundleExit\0"]);
    std::mem::forget(lib);
    Ok((f, exit))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
unsafe fn load(path: &Path, _bin: &Path) -> Result<(ComPtr<IPluginFactory>, Option<ExitFn>), Error> {
    Err(Error::NotSupported(format!("{}: VST3 plugins aren't supported on this system.", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fastedit-vst3-paths-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn bundle_layouts_per_os() {
        let b = Path::new("/no/such/Echo Thing.vst3");
        let c = b.join("Contents");
        assert_eq!(candidates(b, Os::Windows, "x86_64")[0], c.join("x86_64-win").join("Echo Thing.vst3"));
        assert_eq!(candidates(b, Os::Windows, "aarch64")[0], c.join("arm64-win").join("Echo Thing.vst3"));
        assert_eq!(candidates(b, Os::Linux, "x86_64"), vec![c.join("x86_64-linux").join("Echo Thing.so")]);
        assert_eq!(candidates(b, Os::Linux, "aarch64"), vec![c.join("aarch64-linux").join("Echo Thing.so")]);
        // No Info.plist to read: the bundle's own name.
        assert_eq!(candidates(b, Os::MacOs, "aarch64"), vec![c.join("MacOS").join("Echo Thing")]);
    }

    #[test]
    fn mac_executable_from_info_plist() {
        let d = tmp("mac");
        let b = d.join("Thing.vst3");
        std::fs::create_dir_all(b.join("Contents/MacOS")).unwrap();
        std::fs::write(
            b.join("Contents/Info.plist"),
            "<plist><dict>\n\t<key>CFBundleName</key>\n\t<string>Thing</string>\n\t\
             <key>CFBundleExecutable</key>\n\t<string> ThingBinary </string>\n</dict></plist>",
        )
        .unwrap();
        assert_eq!(candidates(&b, Os::MacOs, "x86_64"), vec![b.join("Contents").join("MacOS").join("ThingBinary")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_plain_file_is_its_own_library_and_bundles_resolve_on_this_os() {
        let d = tmp("host");
        let file = d.join("Single.vst3");
        std::fs::write(&file, b"not really a dll").unwrap();
        assert_eq!(vst3_binary(&file), Some(file.clone()));
        // A bundle with this computer's layout.
        let b = d.join("Bundle.vst3");
        let want = candidates(&b, Os::HOST, std::env::consts::ARCH).remove(0);
        assert_eq!(vst3_binary(&b), None);
        std::fs::create_dir_all(want.parent().unwrap()).unwrap();
        std::fs::write(&want, b"x").unwrap();
        assert_eq!(vst3_binary(&b), Some(want));
        let _ = std::fs::remove_dir_all(&d);
    }
}
