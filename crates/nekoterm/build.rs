//! Embeds the application manifest (`windows/nekoterm.manifest`) and the application icon\n//! (`windows/icon/nekoterm.ico`, RT_GROUP_ICON id 1 as gpui expects; a PLACEHOLDER, see\n//! `scripts/windows/make-icon.ps1`) into the Windows
//! executable: Common Controls v6 (without it the exe fails at load with "entry
//! point TaskDialogIndirect not found"), per-monitor-v2 DPI awareness, UTF-8 as the
//! ANSI code page and long-path awareness.
//!
//! A manifest file next to the exe did not work in the field, so the manifest goes
//! into the exe's `.rsrc` as resource RT_MANIFEST id 1. The resource is written as a
//! binary `.res` file (`windows/manifest_res.rs`, shared with the unit tests: the format is
//! documented and trivial) and handed to the linker as an input file. That works with
//! `link.exe` and `lld-link` (target env `msvc`), from any host, with no `rc.exe` /
//! `llvm-rc`, `libxml2`, or extra crates. GNU targets (`x86_64-pc-windows-gnu`) use `ld`,
//! which does not take a `.res`: nothing is embedded there and a warning says so.
//! Only acts when the *target* is Windows (`CARGO_CFG_TARGET_OS`, never the host).

use std::path::PathBuf;

#[path = "windows/manifest_res.rs"]
mod manifest_res;
#[path = "windows/version_res.rs"]
mod version_res;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=windows/manifest_res.rs");
    println!("cargo:rerun-if-changed=windows/version_res.rs");
    println!("cargo:rerun-if-changed=../../LICENSE");
    println!("cargo:rustc-check-cfg=cfg(nekoterm_gui_subsystem)");
    println!("cargo:rerun-if-changed=windows/nekoterm.manifest");
    println!("cargo:rerun-if-changed=windows/icon/nekoterm.ico");
    record_git_commit();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let decision = manifest_res::embed_for(&os, &env);
    if decision != manifest_res::Embed::NotWindows {
        // GUI subsystem (no console window) for release PROFILES, whatever the linker. `main.rs`
        // cannot test the profile with `debug_assertions`: a release build that turns debug assertions
        // on (the cross-build workaround for gpui's fxc.exe step) must still be a GUI exe.
        if std::env::var("PROFILE").as_deref() == Ok("release") {
            println!("cargo:rustc-cfg=nekoterm_gui_subsystem");
        }
    }
    match decision {
        manifest_res::Embed::NotWindows => return,
        manifest_res::Embed::UnsupportedLinker(env) => {
            println!(
                "cargo:warning=target env {env:?}: the application manifest is not embedded (only the msvc linkers take the .res file); \
                 the exe will fail to start with \"entry point TaskDialogIndirect not found\" unless a manifest is added another way"
            );
            return;
        }
        manifest_res::Embed::Res => {}
    }
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let manifest = match std::fs::read(dir.join("windows/nekoterm.manifest")) {
        Ok(m) => m,
        Err(e) => {
            println!("cargo:warning=cannot read windows/nekoterm.manifest: {e}");
            std::process::exit(1);
        }
    };
    let ico = match std::fs::read(dir.join("windows/icon/nekoterm.ico")) {
        Ok(i) => i,
        Err(e) => {
            println!("cargo:warning=cannot read windows/icon/nekoterm.ico: {e}");
            std::process::exit(1);
        }
    };
    let mut res = match manifest_res::app_res(&manifest, &ico) {
        Ok(r) => r,
        Err(e) => {
            println!("cargo:warning=windows/icon/nekoterm.ico: {e}");
            std::process::exit(1);
        }
    };
    // VERSIONINFO: the licence notice travels inside the exe (the portable exe ships alone).
    let license = match std::fs::read_to_string(dir.join("../../LICENSE")) {
        Ok(t) => t,
        Err(e) => {
            println!("cargo:warning=cannot read the repo LICENSE: {e}");
            std::process::exit(1);
        }
    };
    let (copyright, notice) = match version_res::notice_from_license(&license) {
        Ok(n) => n,
        Err(e) => {
            println!("cargo:warning=LICENSE: {e}");
            std::process::exit(1);
        }
    };
    let comments = version_res::comments(&notice);
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    version_res::push_version(
        &mut res,
        &version_res::Info {
            file_description: "NekoTerm terminal",
            version: &version,
            original_filename: "nekoterm.exe",
            legal_copyright: &copyright,
            comments: &comments,
        },
    );
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default())
        .join("nekoterm-resources.res");
    if let Err(e) = std::fs::write(&out, res) {
        println!("cargo:warning=cannot write {}: {e}", out.display());
        std::process::exit(1);
    }
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

/// Hands the short git commit to the program as `NEKOTERM_GIT_COMMIT` for the problem report.
/// `NEKOTERM_GIT_COMMIT` in the environment wins (a release build outside a checkout sets it);
/// otherwise `git rev-parse` is asked, and with no git or no checkout the commit is simply not
/// recorded (the report says so). Never fails the build.
fn record_git_commit() {
    println!("cargo:rerun-if-env-changed=NEKOTERM_GIT_COMMIT");
    let commit = if let Some(c) = std::env::var("NEKOTERM_GIT_COMMIT")
        .ok()
        .filter(|c| !c.trim().is_empty())
    {
        Some(c)
    } else {
        let git = |args: &[&str]| -> Option<String> {
            let out = std::process::Command::new("git").args(args).output().ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
        };
        // Rebuild when the checked-out commit moves.
        if let Some(head) = git(&["rev-parse", "--git-path", "HEAD"]) {
            println!("cargo:rerun-if-changed={head}");
        }
        if let Some(r) = git(&["symbolic-ref", "-q", "HEAD"])
            && let Some(p) = git(&["rev-parse", "--git-path", &r])
        {
            println!("cargo:rerun-if-changed={p}");
        }
        git(&["rev-parse", "--short=12", "HEAD"])
    };
    // Only a plain hex string goes into the binary.
    if let Some(c) = commit.filter(|c| c.len() <= 40 && c.bytes().all(|b| b.is_ascii_hexdigit())) {
        println!("cargo:rustc-env=NEKOTERM_GIT_COMMIT={c}");
    }
}
