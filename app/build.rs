use std::path::{Path, PathBuf};
use std::process::Command;

use shipfitter::build::{CommitInfo, commit_info};
use shipfitter::windows::{ManifestOptions, VersionInfo, embed_manifest_with};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let commit = embed_commit_info();

    // Windows only (both do nothing for other targets). The manifest asks for
    // Common Controls v6 (native themed, fully accessible controls), per-monitor
    // DPI awareness v2, long paths, the segment heap and UTF-8 as the ANSI code
    // page, as the app has always had.
    embed_manifest_with("FastEdit", ManifestOptions { utf8_code_page: true })
        .unwrap_or_else(|e| panic!("embedding the Windows manifest: {e}"));

    // What Explorer's Details tab shows. Development builds put the commit in
    // the product version, e.g. "0.1.0 (1a2b3c4)".
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let product_version = if commit.is_dev && commit.hash != "unknown" {
        format!("{version} ({})", commit.short_hash)
    } else {
        version
    };
    VersionInfo {
        product_name: "FastEdit",
        company: "",
        copyright: "Copyright (c) 2026 Bryn and the FastEdit contributors",
        original_filename: "fastedit.exe",
        product_version: Some(&product_version),
        icon: None,
    }
    .embed()
    .unwrap_or_else(|e| panic!("embedding the Windows version resource: {e}"));
}

/// What `shipfitter::build::embed_commit_info("FASTEDIT")` does: sets
/// `FASTEDIT_COMMIT_HASH` (full hash, or "unknown" outside a Git checkout),
/// `FASTEDIT_SHORT_HASH` (its first 7 characters, as ship-shape's Dev channel
/// compares) and `FASTEDIT_IS_DEV` (1 unless HEAD is exactly on a tag).
///
/// It differs only in watching just the Git files that exist: shipfitter 0.2.6
/// always watches `.git/packed-refs`, and Cargo treats a missing watched file
/// as changed, so a checkout without one rebuilt the app on every build.
fn embed_commit_info() -> CommitInfo {
    let info = commit_info();
    println!("cargo:rustc-env=FASTEDIT_COMMIT_HASH={}", info.hash);
    println!("cargo:rustc-env=FASTEDIT_SHORT_HASH={}", info.short_hash);
    println!("cargo:rustc-env=FASTEDIT_IS_DEV={}", u8::from(info.is_dev));
    if let Some(git_dir) = git(&["rev-parse", "--absolute-git-dir"]).map(PathBuf::from) {
        watch_if_exists(&git_dir.join("HEAD"));
        watch_if_exists(&git_dir.join("packed-refs"));
        if let Some(head_ref) = git(&["symbolic-ref", "-q", "HEAD"]) {
            // A packed branch has no file of its own until its next commit,
            // which creates one in this folder.
            let head_ref = git_dir.join(head_ref);
            if !watch_if_exists(&head_ref) {
                head_ref.parent().map(watch_if_exists);
            }
        }
    }
    info
}

fn watch_if_exists(path: &Path) -> bool {
    let exists = path.exists();
    if exists {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    exists
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}
