//! The download, started only after the user's click: the signature first (a refusal there costs
//! no installer download), then the installer into a new owner-only file in the `updates`
//! directory, then the signature check on that same file, and only then its final name.
//!
//! * The file is created new (never an existing file), under a name that is not the final one.
//! * Its size is bounded twice: the release's declared size (at most 400 MB, and the response's
//!   `Content-Length` must agree) and the bytes that actually arrive (one byte more than declared,
//!   or fewer when the stream ends, is a refusal).
//! * It is verified through a handle that stays open, closed to other writers where the OS can do
//!   that (Windows), and the same handle is kept in [`VerifiedFile`] until the installer has been
//!   started: the bytes that were verified are the bytes that run. A local attacker with the
//!   user's own rights is out of scope (see the crate README).
//! * Any failure or cancel deletes everything this call created. At start the whole `updates`
//!   directory is emptied ([`clean_updates_dir`]).

use super::config::{Config, Hop};
use super::error::UpdateError;
use super::http::Client;
use super::platform;
use super::release::{Installer, Offer};
use super::verify::{decode_expected, verify_reader};
use super::version::Version;
use super::{DOWNLOAD_TIMEOUT, MAX_DOWNLOAD_BYTES, MAX_SIGNATURE_BYTES};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Progress of a download, shared with the UI thread.
#[derive(Default)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
}

impl Progress {
    pub fn new() -> Progress {
        Progress::default()
    }
    /// Bytes received so far.
    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }
    /// Bytes expected in all (0 until known).
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }
}

/// A file that passed the signature check for exactly this name and version. Holding it keeps the
/// verified file open; start the installer from [`VerifiedFile::path`] while it is held.
#[derive(Debug)]
pub struct VerifiedFile {
    path: PathBuf,
    version: Version,
    _hold: File,
}

impl VerifiedFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn version(&self) -> Version {
        self.version
    }
}

/// Remove everything in the `updates` directory (start-up clean-up: partial and old downloads).
/// Best effort; links are removed, never followed.
pub fn clean_updates_dir(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let is_real_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_real_dir {
            let _ = std::fs::remove_dir_all(&p);
        } else {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Deletes what a download created unless it is told the download succeeded.
struct Cleanup {
    paths: Vec<PathBuf>,
}

impl Cleanup {
    fn disarm(mut self) {
        self.paths.clear();
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for p in &self.paths {
            let _ = std::fs::remove_file(p);
        }
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Download `offer`'s installer into `dir`, verify it and give it its final name.
///
/// On `Ok` the file is `dir/<installer name>`, signed by a trusted key for exactly that name and
/// `offer.version`. On any `Err` (a refusal, a cancel, a network error) nothing created by this
/// call is left in `dir`.
pub fn download_and_verify(
    cfg: &Config,
    app_version: &str,
    offer: &Offer,
    dir: &Path,
    progress: &Progress,
    cancel: &AtomicBool,
) -> Result<VerifiedFile, UpdateError> {
    let installer = offer.installer.as_ref().ok_or(UpdateError::NoInstaller)?;
    run(
        cfg,
        app_version,
        &offer.version,
        installer,
        dir,
        progress,
        cancel,
    )
}

fn run(
    cfg: &Config,
    app_version: &str,
    version: &Version,
    installer: &Installer,
    dir: &Path,
    progress: &Progress,
    cancel: &AtomicBool,
) -> Result<VerifiedFile, UpdateError> {
    if installer.size == 0 || installer.size > MAX_DOWNLOAD_BYTES {
        return Err(UpdateError::SizeMismatch(
            "the declared size is over the limit".into(),
        ));
    }
    if Path::new(&installer.name)
        .file_name()
        .and_then(|n| n.to_str())
        != Some(&installer.name)
    {
        return Err(UpdateError::Refused(
            "the file name is not a plain name".into(),
        ));
    }
    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(installer.size, Ordering::Relaxed);
    let client = Client::new(cfg, app_version, DOWNLOAD_TIMEOUT);
    if cancel.load(Ordering::Relaxed) {
        return Err(UpdateError::Cancelled);
    }

    // 1. The signature, and what it says, before any installer byte is fetched.
    let sig_resp = client.get(
        &installer.signature_url,
        Hop::Asset,
        "application/octet-stream",
    )?;
    let sig_bytes = super::http::read_bounded(sig_resp, MAX_SIGNATURE_BYTES)?;
    let sig_text = String::from_utf8(sig_bytes)
        .map_err(|_| UpdateError::Refused("the signature file is not text".into()))?;
    decode_expected(&sig_text, &installer.name, version)?;

    // 2. The installer into a new file.
    if !dir.exists() {
        std::fs::create_dir_all(dir)?;
        crate::platform::restrict_dir(dir);
    }
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let part = dir.join(format!(
        "{}.{}-{n}.part",
        installer.name,
        std::process::id()
    ));
    let final_path = dir.join(&installer.name);
    let mut cleanup = Cleanup {
        paths: vec![part.clone()],
    };
    let mut opts = OpenOptions::new();
    platform::configure_download_file(&mut opts);
    let mut file = opts.open(&part)?;
    let _ = crate::platform::restrict_file(&part);
    fetch(&client, installer, &mut file, progress, cancel)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);

    // 3. Verify the file as it is on disk, through a handle that stays open.
    let mut sopts = OpenOptions::new();
    platform::configure_sealed(&mut sopts);
    let mut held = sopts.open(&part)?;
    held.seek(SeekFrom::Start(0))?;
    verify_reader(cfg, &mut held, &sig_text, &installer.name, version)?;

    // 4. Its final name, only now.
    platform::seal_file(&part)?;
    cleanup.paths.push(final_path.clone());
    if final_path.exists() {
        // Cannot happen in a clean `updates` directory; never replace anything.
        cleanup.paths.retain(|p| *p != final_path);
        return Err(UpdateError::Io("the file name is already taken".into()));
    }
    std::fs::rename(&part, &final_path)?;
    cleanup.paths.retain(|p| *p != part);
    // Everything held in `cleanup` is now the final file only: it stays.
    cleanup.disarm();
    Ok(VerifiedFile {
        path: final_path,
        version: *version,
        _hold: held,
    })
}

/// Stream the installer into `file`: exactly `installer.size` bytes, checked as they arrive.
fn fetch(
    client: &Client,
    installer: &Installer,
    file: &mut File,
    progress: &Progress,
    cancel: &AtomicBool,
) -> Result<(), UpdateError> {
    let resp = client.get(&installer.url, Hop::Asset, "application/octet-stream")?;
    if let Some(declared) = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        && declared != installer.size
    {
        return Err(UpdateError::SizeMismatch(
            "the server announced another size".into(),
        ));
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
        if got > installer.size {
            return Err(UpdateError::SizeMismatch("more bytes than declared".into()));
        }
        file.write_all(&buf[..n])?;
        progress.done.store(got, Ordering::Relaxed);
    }
    if got != installer.size {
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
    fn clean_removes_files_and_folders_but_not_what_links_point_to() {
        let t = tempfile::tempdir().unwrap();
        let keep = t.path().join("keep.txt");
        std::fs::write(&keep, b"x").unwrap();
        let d = t.path().join("updates");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("a.part"), b"x").unwrap();
        std::fs::write(d.join("sub").join("b"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(t.path(), d.join("link")).unwrap();
        clean_updates_dir(&d);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        assert!(keep.exists());
        clean_updates_dir(&t.path().join("missing"));
    }
}
