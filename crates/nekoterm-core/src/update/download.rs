//! The download, started only after the user's click: the signature first (a refusal there costs
//! no installer download), then the installer into a new owner-only file in the `updates`
//! directory, then the file gets its final name, and the signature check runs on that final file
//! through a handle that stays open.
//!
//! * The `updates` directory is only ever a real directory this app made ([`prepare_updates_dir`],
//!   [`clean_updates_dir`]): a link or a plain file under that name is removed itself, never
//!   listed, written through or followed.
//! * The file is created new (never an existing file), under a name that is not the final one.
//! * Its size is bounded twice: the release's declared size (at most 400 MB, and the response's
//!   `Content-Length` must agree before one body byte is read) and the bytes that actually arrive
//!   (one byte more than declared, or fewer when the stream ends, is a refusal; no more than the
//!   declared size is ever written).
//! * The part file is renamed to the final name first and *then* opened again (Windows: read
//!   sharing only, so nobody can write, rename or delete it while it is held) and verified through
//!   that handle, which is kept in [`VerifiedFile`] until the installer has been started. What was
//!   verified is what is held; anything swapped in before the handle was opened fails the
//!   verification. A file at the final name that is not verified is deleted. A local attacker with
//!   the user's own rights is out of scope (see the crate README).
//! * Cancel wins until the very end: the flag is checked after the verification and before the
//!   call returns `Ok`, and a cancelled download leaves nothing.
//! * Any failure or cancel deletes everything this call created. At start the whole `updates`
//!   directory is emptied ([`clean_updates_dir`]).
//! * Timeouts: 15 s to connect, 30 s without a byte during a read, 60 minutes for the whole
//!   download ([`super::DOWNLOAD_TIMEOUT`]). Cancel is looked at between reads: a stalled server
//!   delays it by up to the 30 s read timeout, a slow one by the time one 64 KiB read takes.

use super::config::{Config, Hop};
use super::error::UpdateError;
use super::http::Client;
use super::platform;
use super::release::{Installer, Offer};
use super::verify::{precheck, verify_reader};
use super::version::Version;
use super::{DOWNLOAD_TIMEOUT, MAX_DOWNLOAD_BYTES, MAX_SIGNATURE_BYTES};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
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
    size: u64,
    hold: File,
}

impl VerifiedFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn version(&self) -> Version {
        self.version
    }

    /// Is the verified file still there, the one that was verified? The path is opened again and
    /// must be a regular file (not a link) of the verified size, and on Unix the very file this
    /// handle holds. Called right before anything is shut down for an install.
    pub fn revalidate(&self) -> Result<(), String> {
        let gone = || "the downloaded installer is no longer there".to_string();
        let by_path = std::fs::symlink_metadata(&self.path).map_err(|_| gone())?;
        if !by_path.file_type().is_file() {
            return Err(gone());
        }
        let reopened = File::open(&self.path).map_err(|_| gone())?;
        let meta = reopened.metadata().map_err(|_| gone())?;
        if !meta.is_file() || meta.len() != self.size {
            return Err("the downloaded installer was changed".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let held = self.hold.metadata().map_err(|_| gone())?;
            if (held.dev(), held.ino()) != (meta.dev(), meta.ino()) {
                return Err("the downloaded installer was replaced".into());
            }
        }
        Ok(())
    }

    /// Give the file up: close the handle and delete the file.
    pub fn discard(self) {
        let VerifiedFile { path, hold, .. } = self;
        drop(hold);
        remove_file_retry(&path);
    }
}

/// Remove a file, retrying briefly on Windows when an antivirus scanner temporarily holds a
/// sharing lock (`ERROR_SHARING_VIOLATION` / os error 32).
fn remove_file_retry(path: &Path) {
    #[cfg(windows)]
    {
        for attempt in 0..6u8 {
            match std::fs::remove_file(path) {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) if e.raw_os_error() == Some(32) && attempt < 5 => {
                    std::thread::sleep(std::time::Duration::from_millis(
                        25 * u64::from(attempt + 1),
                    ));
                }
                Err(_) => return,
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = std::fs::remove_file(path);
    }
}

/// The `updates` directory as a real directory this app made. If something else is under that
/// name (a symbolic link, a Windows junction, a plain file) that entry itself is removed, without
/// being followed, and a new owner-only directory is created.
pub fn prepare_updates_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => return Ok(()),
        Ok(_) => remove_entry_itself(dir)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::create_dir_all(dir)?;
    crate::platform::restrict_dir(dir);
    Ok(())
}

/// Remove a file or a link (to a file or to a directory) without following it.
fn remove_entry_itself(p: &Path) -> std::io::Result<()> {
    std::fs::remove_file(p).or_else(|_| std::fs::remove_dir(p))
}

/// Remove everything in the `updates` directory (start-up clean-up: partial and old downloads).
/// Best effort. Only a real directory is ever listed: if `dir` is a link or a plain file, that
/// entry itself is removed and nothing it points to is touched. Links inside are removed, never
/// followed.
pub fn clean_updates_dir(dir: &Path) {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => {}
        Ok(_) => {
            let _ = remove_entry_itself(dir);
            return;
        }
        Err(_) => return,
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let is_real_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_real_dir {
            let _ = std::fs::remove_dir_all(&p);
        } else {
            let _ = remove_entry_itself(&p);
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
            remove_file_retry(p);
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
        &|| {},
    )
}

/// [`download_and_verify`] that calls `after_verify` once the file is verified and before the
/// download is committed (the test hook for "cancel wins until the end").
#[cfg(feature = "update-test-hooks")]
pub fn download_and_verify_hooked(
    cfg: &Config,
    app_version: &str,
    offer: &Offer,
    dir: &Path,
    progress: &Progress,
    cancel: &AtomicBool,
    after_verify: &dyn Fn(),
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
        after_verify,
    )
}

#[allow(clippy::too_many_arguments)]
fn run(
    cfg: &Config,
    app_version: &str,
    version: &Version,
    installer: &Installer,
    dir: &Path,
    progress: &Progress,
    cancel: &AtomicBool,
    after_verify: &dyn Fn(),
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
    precheck(cfg, &sig_text, &installer.name, version)?;

    // 2. The installer into a new file.
    prepare_updates_dir(dir)?;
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

    // 3. The final name, then the verification through a handle that stays open.
    platform::seal_file(&part)?;
    cleanup.paths.push(final_path.clone());
    if std::fs::symlink_metadata(&final_path).is_ok() {
        // Cannot happen in a clean `updates` directory; never replace anything.
        cleanup.paths.retain(|p| *p != final_path);
        return Err(UpdateError::Io("the file name is already taken".into()));
    }
    std::fs::rename(&part, &final_path)?;
    cleanup.paths.retain(|p| *p != part);
    // Declared after `cleanup`, so it is closed first when an error drops both: the failed file
    // can then be deleted (Windows refuses to delete a file that is open without delete sharing).
    let mut sopts = OpenOptions::new();
    platform::configure_sealed(&mut sopts);
    let mut held = sopts.open(&final_path)?;
    verify_reader(cfg, &mut held, &sig_text, &installer.name, version)?;

    // 4. Commit. Until here cancel wins; after this the file is the user's verified installer.
    after_verify();
    if cancel.load(Ordering::Relaxed) {
        return Err(UpdateError::Cancelled);
    }
    cleanup.disarm();
    Ok(VerifiedFile {
        path: final_path,
        version: *version,
        size: installer.size,
        hold: held,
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

    /// A folder with a file and a sub-folder holding a file: what a link must never lead a clean-up into.
    fn precious(root: &Path) -> PathBuf {
        let d = root.join("precious");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("keep.txt"), b"x").unwrap();
        std::fs::write(d.join("sub").join("deep.txt"), b"y").unwrap();
        d
    }

    fn untouched(d: &Path) {
        assert!(
            d.join("keep.txt").is_file(),
            "file in the link target was deleted"
        );
        assert!(
            d.join("sub").join("deep.txt").is_file(),
            "sub-folder content was deleted"
        );
    }

    #[test]
    fn clean_removes_files_and_folders_but_not_what_links_point_to() {
        let t = tempfile::tempdir().unwrap();
        let keep = precious(t.path());
        let d = t.path().join("updates");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("a.part"), b"x").unwrap();
        std::fs::write(d.join("sub").join("b"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&keep, d.join("link")).unwrap();
        clean_updates_dir(&d);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        untouched(&keep);
        clean_updates_dir(&t.path().join("missing"));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_updates_directory_is_removed_itself_and_its_target_survives() {
        let t = tempfile::tempdir().unwrap();
        let target = precious(t.path());
        let d = t.path().join("updates");
        std::os::unix::fs::symlink(&target, &d).unwrap();
        clean_updates_dir(&d);
        assert!(
            std::fs::symlink_metadata(&d).is_err(),
            "the link is still there"
        );
        untouched(&target);
    }

    /// A junction (no administrator rights needed) is the Windows link a user can make.
    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        let s = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(s.success(), "mklink /J failed");
    }

    #[cfg(windows)]
    #[test]
    fn a_junctioned_updates_directory_is_removed_itself_and_its_target_survives() {
        let t = tempfile::tempdir().unwrap();
        let target = precious(t.path());
        let d = t.path().join("updates");
        junction(&d, &target);
        clean_updates_dir(&d);
        assert!(
            std::fs::symlink_metadata(&d).is_err(),
            "the junction is still there"
        );
        untouched(&target);
        // And preparing it never writes through it.
        junction(&d, &target);
        prepare_updates_dir(&d).unwrap();
        let m = std::fs::symlink_metadata(&d).unwrap();
        assert!(m.file_type().is_dir() && !m.file_type().is_symlink());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        untouched(&target);
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn preparing_replaces_a_link_or_a_file_by_a_real_directory_and_never_writes_through() {
        let t = tempfile::tempdir().unwrap();
        let target = precious(t.path());
        let d = t.path().join("updates");
        std::os::unix::fs::symlink(&target, &d).unwrap();
        prepare_updates_dir(&d).unwrap();
        let m = std::fs::symlink_metadata(&d).unwrap();
        assert!(m.file_type().is_dir() && !m.file_type().is_symlink());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        untouched(&target);
        assert_eq!(
            std::fs::read_dir(&target).unwrap().count(),
            2,
            "nothing was added to the target"
        );
        // A plain file under that name.
        std::fs::remove_dir(&d).unwrap();
        std::fs::write(&d, b"not a directory").unwrap();
        prepare_updates_dir(&d).unwrap();
        assert!(std::fs::symlink_metadata(&d).unwrap().file_type().is_dir());
        // A real directory is left alone, with what is in it.
        std::fs::write(d.join("x"), b"1").unwrap();
        prepare_updates_dir(&d).unwrap();
        assert!(d.join("x").is_file());
    }
}
