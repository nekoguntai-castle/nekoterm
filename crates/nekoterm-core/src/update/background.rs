//! The optional background pictures: four JPEGs a release publishes next to its installers, each
//! with a minisign signature, fetched only when the user clicks. Same rules as an update: the
//! signature is read first, it must name exactly this file and this version, a trusted key must
//! have made it, and the picture gets its final name only after the bytes verified.
//!
//! The pictures are not run, so there is no sealed handle: the file is written under a part name,
//! verified from a second read, and renamed. Any failure or cancel deletes the part file.

use super::config::{Config, Hop};
use super::download::{COUNTER, Cleanup, Progress};
use super::error::UpdateError;
use super::http::Client;
use super::verify::{precheck, verify_reader};
use super::version::Version;
use super::{DOWNLOAD_TIMEOUT, MAX_SIGNATURE_BYTES};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Longest picture id.
const MAX_ID_LEN: usize = 32;

/// Biggest picture downloaded, in bytes (declared and actual).
pub const MAX_BACKGROUND_BYTES: u64 = 8 * 1024 * 1024;

/// The release asset name of picture `id` at `version`, or `None` for an id that is not a plain
/// name (lower-case letters, digits, `-` and `_`, at most 32). Which pictures exist is the app's
/// table, not decided here; the id is part of a file name and an address, so its shape is.
pub fn background_asset_name(version: &Version, id: &str) -> Option<String> {
    let plain = !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    plain.then(|| format!("NekoTerm-{version}-background-{id}.jpg"))
}

/// Download picture `id` of release `version` to `dest` (its final file name). The folder is
/// created when missing. On `Ok` the file at `dest` is signed for exactly this asset name and
/// version; on any `Err` nothing created by this call is left behind (an older `dest` stays).
pub fn download_background(
    cfg: &Config,
    app_version: &str,
    version: &Version,
    id: &str,
    dest: &Path,
    progress: &Progress,
    cancel: &AtomicBool,
) -> Result<(), UpdateError> {
    let name = background_asset_name(version, id)
        .ok_or_else(|| UpdateError::Refused("that is not a picture name".into()))?;
    let tag = version.tag();
    let url = cfg.asset_url(&tag, &name);
    let sig_url = format!("{url}.minisig");
    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(0, Ordering::Relaxed);
    let client = Client::new(cfg, app_version, DOWNLOAD_TIMEOUT);
    if cancel.load(Ordering::Relaxed) {
        return Err(UpdateError::Cancelled);
    }

    // 1. The signature and what it says, before any picture byte is fetched.
    let sig_resp = client.get(&sig_url, Hop::Asset, "application/octet-stream")?;
    let sig_bytes = super::http::read_bounded(sig_resp, MAX_SIGNATURE_BYTES)?;
    let sig_text = String::from_utf8(sig_bytes)
        .map_err(|_| UpdateError::Refused("the signature file is not text".into()))?;
    precheck(cfg, &sig_text, &name, version)?;

    // 2. The picture into a new part file next to its final place.
    let dir = dest
        .parent()
        .ok_or_else(|| UpdateError::Io("no folder to save into".into()))?;
    std::fs::create_dir_all(dir)?;
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let part = dir.join(format!("{id}.{}-{n}.part", std::process::id()));
    let cleanup = Cleanup {
        paths: vec![part.clone()],
    };
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let mut file = opts.open(&part)?;
    fetch(&client, &url, &mut file, progress, cancel)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);

    // 3. Verified from what is on disk, then the final name.
    let mut again = std::fs::File::open(&part)?;
    verify_reader(cfg, &mut again, &sig_text, &name, version)?;
    drop(again);
    if cancel.load(Ordering::Relaxed) {
        return Err(UpdateError::Cancelled);
    }
    std::fs::rename(&part, dest)?;
    cleanup.disarm();
    Ok(())
}

/// Stream the picture into `file`, never more than [`MAX_BACKGROUND_BYTES`].
fn fetch(
    client: &Client,
    url: &str,
    file: &mut std::fs::File,
    progress: &Progress,
    cancel: &AtomicBool,
) -> Result<(), UpdateError> {
    let resp = client.get(url, Hop::Asset, "application/octet-stream")?;
    let declared = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if let Some(d) = declared {
        if d > MAX_BACKGROUND_BYTES {
            return Err(UpdateError::TooLarge);
        }
        progress.total.store(d, Ordering::Relaxed);
    }
    let mut body = resp.into_body();
    let mut reader = body.as_reader();
    let mut buf = vec![0u8; 64 * 1024];
    let mut got: u64 = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(UpdateError::Cancelled);
        }
        let n = reader
            .read(&mut buf)
            .map_err(|e| UpdateError::Network(super::error::short(&e.to_string())))?;
        if n == 0 {
            break;
        }
        got += n as u64;
        if got > MAX_BACKGROUND_BYTES || declared.is_some_and(|d| got > d) {
            return Err(UpdateError::SizeMismatch("more bytes than declared".into()));
        }
        file.write_all(&buf[..n])?;
        progress.done.store(got, Ordering::Relaxed);
    }
    if got == 0 || declared.is_some_and(|d| got != d) {
        return Err(UpdateError::SizeMismatch(
            "fewer bytes than declared".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_names_follow_the_release_naming() {
        let v = Version::parse("0.2.1-rc.3").unwrap();
        assert_eq!(
            background_asset_name(&v, "aurora").as_deref(),
            Some("NekoTerm-0.2.1-rc.3-background-aurora.jpg")
        );
        assert_eq!(background_asset_name(&v, "../x"), None);
        assert_eq!(background_asset_name(&v, ""), None);
    }

    #[test]
    fn urls_are_the_release_download_addresses() {
        let c = Config::production();
        let v = Version::parse("0.2.1").unwrap();
        let name = background_asset_name(&v, "dawn").unwrap();
        assert_eq!(
            c.asset_url(&v.tag(), &name),
            "https://github.com/nekoguntai-castle/nekoterm/releases/download/v0.2.1/NekoTerm-0.2.1-background-dawn.jpg"
        );
    }
}
