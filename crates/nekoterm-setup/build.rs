//! Embeds a VERSIONINFO resource (name, version, licence notice) into the setup exe, as `nekoterm`'s
//! build script does (`.res` file as a linker input; msvc targets only, no extra tools). The
//! format code is shared with `crates/nekoterm/windows/`.

use std::path::PathBuf;

#[path = "../nekoterm/windows/manifest_res.rs"]
mod manifest_res;
#[path = "../nekoterm/windows/version_res.rs"]
mod version_res;

fn fail(msg: String) -> ! {
    println!("cargo:warning={msg}");
    std::process::exit(1);
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=setup.manifest");
    println!("cargo:rerun-if-changed=../nekoterm/windows/version_res.rs");
    println!("cargo:rerun-if-changed=../../LICENSE");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if manifest_res::embed_for(&os, &env) != manifest_res::Embed::Res {
        return;
    }
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let license = std::fs::read_to_string(dir.join("../../LICENSE"))
        .unwrap_or_else(|e| fail(format!("cannot read the repo LICENSE: {e}")));
    let (copyright, notice) = version_res::notice_from_license(&license)
        .unwrap_or_else(|e| fail(format!("LICENSE: {e}")));
    let comments = version_res::comments(&notice);
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let mut res = version_res::version_only_res(&version_res::Info {
        file_description: "NekoTerm Setup",
        version: &version,
        original_filename: "nekoterm-setup.exe",
        legal_copyright: &copyright,
        comments: &comments,
    });
    let manifest = std::fs::read(dir.join("setup.manifest"))
        .unwrap_or_else(|e| fail(format!("cannot read setup.manifest: {e}")));
    manifest_res::push_record(
        &mut res,
        manifest_res::RT_MANIFEST,
        manifest_res::CREATEPROCESS_MANIFEST_RESOURCE_ID,
        0x0030,
        &manifest,
    );
    let out =
        PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default()).join("setup-version.res");
    if let Err(e) = std::fs::write(&out, res) {
        fail(format!("cannot write {}: {e}", out.display()));
    }
    println!("cargo:rustc-link-arg-bins={}", out.display());
}
