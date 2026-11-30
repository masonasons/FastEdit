//! Builds the Signalsmith Stretch shim (header-only C++, MIT) used by the
//! Time and Pitch effects. cc-rs follows `+crt-static` (/MT) on Windows.

fn main() {
    println!("cargo:rerun-if-changed=cpp/stretch_shim.cpp");
    println!("cargo:rerun-if-changed=vendor/signalsmith-stretch");

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++14")
        .file("cpp/stretch_shim.cpp")
        .include("vendor/signalsmith-stretch")
        // Vendored code: its warnings are not ours to fix.
        .warnings(false)
        // The stretcher is far too slow unoptimised, even in debug builds.
        .opt_level(2);
    build.compile("fastedit_stretch");
}
