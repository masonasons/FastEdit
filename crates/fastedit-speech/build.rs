//! macOS: Prism's AVSpeech backend uses `@available(...)`, which compiles to
//! calls to `__isPlatformVersionAtLeast` in Clang's runtime library
//! (`libclang_rt.osx.a`). rustc links with `-nodefaultlibs`, so that library
//! isn't pulled in automatically and linking fails with an undefined symbol.
//! Find it next to the compiler and link it. Does nothing on other systems.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let Some(dir) = clang_resource_dir() else {
        println!("cargo:warning=could not find clang's resource directory; Prism may fail to link");
        return;
    };
    let lib_dir = dir.join("lib").join("darwin");
    if lib_dir.join("libclang_rt.osx.a").exists() {
        println!("cargo:rustc-link-search=native={}", lib_dir.display());
        println!("cargo:rustc-link-lib=static=clang_rt.osx");
    } else {
        println!("cargo:warning=libclang_rt.osx.a not found in {}", lib_dir.display());
    }
}

fn clang_resource_dir() -> Option<PathBuf> {
    // `cc` is Apple clang on macOS; xcrun finds it inside Xcode if needed.
    for cmd in [vec!["cc", "--print-resource-dir"], vec!["xcrun", "clang", "--print-resource-dir"]] {
        if let Ok(out) = Command::new(cmd[0]).args(&cmd[1..]).output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return Some(PathBuf::from(s));
                }
            }
        }
    }
    None
}
