//! Operations built from several requests.

use super::client::SftpClient;
use super::error::SftpError;
use super::partial::PARTIAL_SUFFIX;
use super::path::RemotePath;
use super::wire::{Attrs, FileType, OpenFlags};
use crate::ssh::Untrusted;
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Semaphore;

const MAX_DEPTH: usize = 128;
const MAX_FAILURES_KEPT: usize = 100;

/// What [`remove_all`] did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RemoveReport {
    /// Files and links removed (a link is removed, never followed).
    pub files: u64,
    pub dirs: u64,
    pub failures: Vec<(Untrusted, SftpError)>,
    pub failures_total: u64,
}

struct Walk<'a> {
    client: &'a SftpClient,
    sem: Semaphore,
    report: Mutex<RemoveReport>,
    fan_out: usize,
}

impl Walk<'_> {
    fn rep(&self) -> std::sync::MutexGuard<'_, RemoveReport> {
        self.report
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    fn fail(&self, p: &RemotePath, e: SftpError) {
        let mut r = self.rep();
        r.failures_total += 1;
        if r.failures.len() < MAX_FAILURES_KEPT {
            r.failures.push((p.display(), e));
        }
    }
    async fn remove_leaf(&self, p: &RemotePath) -> Result<(), SftpError> {
        let _permit = self.sem.acquire().await.map_err(|_| SftpError::Cancelled)?;
        self.client.remove_file(p).await?;
        self.rep().files += 1;
        Ok(())
    }
}

/// Remove `path` and everything below it (`rm -rf`).
///
/// Symbolic links are removed, never followed, so a link pointing out of the tree cannot make
/// this delete anything outside it. At most `concurrency` removals run at once (and each
/// directory lists and removes up to that many children at a time); a directory is listed in
/// batches, so a huge one does not have to fit in memory. Failures of single items are
/// collected in the report and do not stop the rest; a lost connection does.
pub async fn remove_all(
    client: &SftpClient,
    path: impl Into<RemotePath>,
    concurrency: usize,
) -> Result<RemoveReport, SftpError> {
    let path = path.into();
    let w = Walk {
        client,
        sem: Semaphore::new(concurrency.clamp(1, 64)),
        report: Mutex::new(RemoveReport::default()),
        fan_out: concurrency.clamp(1, 64),
    };
    let top = client.lstat(&path).await?;
    if top.file_type() == FileType::Dir {
        rm_dir(&w, path.clone(), 0).await?;
    } else {
        w.remove_leaf(&path).await?;
    }
    let report = std::mem::take(&mut *w.rep());
    Ok(report)
}

fn rm_dir<'a>(
    w: &'a Walk<'a>,
    dir: RemotePath,
    depth: usize,
) -> BoxFuture<'a, Result<(), SftpError>> {
    Box::pin(async move {
        if depth > MAX_DEPTH {
            w.fail(
                &dir,
                SftpError::Limit("directory tree deeper than 128 levels"),
            );
            return Ok(());
        }
        // A concurrent writer can add entries while we delete; two more passes catch those.
        let mut last_err = None;
        for _pass in 0..3 {
            let mut rd = match w.client.read_dir(&dir).await {
                Ok(r) => r,
                Err(e) if e.is_transient() => return Err(e),
                Err(e) => {
                    w.fail(&dir, e);
                    return Ok(());
                }
            };
            let mut active: FuturesUnordered<BoxFuture<'a, Result<(), SftpError>>> =
                FuturesUnordered::new();
            loop {
                let batch = match rd.next_batch().await {
                    Ok(Some(b)) => b,
                    Ok(None) => break,
                    Err(e) if e.is_transient() => return Err(e),
                    Err(e) => {
                        w.fail(&dir, e);
                        break;
                    }
                };
                for entry in batch {
                    let child = dir.join(entry.name.as_bytes());
                    let kind = match entry.attrs.file_type() {
                        FileType::Unknown => match w.client.lstat(&child).await {
                            Ok(a) => a.file_type(),
                            Err(e) if e.is_transient() => return Err(e),
                            Err(e) => {
                                w.fail(&child, e);
                                continue;
                            }
                        },
                        k => k,
                    };
                    while active.len() >= w.fan_out {
                        if let Some(r) = active.next().await {
                            r?;
                        }
                    }
                    if kind == FileType::Dir {
                        active.push(rm_dir(w, child, depth + 1));
                    } else {
                        active.push(Box::pin(async move {
                            match w.remove_leaf(&child).await {
                                Ok(()) => Ok(()),
                                Err(e) if e.is_transient() => Err(e),
                                Err(e) => {
                                    w.fail(&child, e);
                                    Ok(())
                                }
                            }
                        }));
                    }
                }
            }
            rd.close().await;
            while let Some(r) = active.next().await {
                r?;
            }
            let _permit = w.sem.acquire().await.map_err(|_| SftpError::Cancelled)?;
            match w.client.remove_dir(&dir).await {
                Ok(()) => {
                    w.rep().dirs += 1;
                    return Ok(());
                }
                Err(e) if e.is_transient() => return Err(e),
                Err(e) => last_err = Some(e),
            }
        }
        if let Some(e) = last_err {
            w.fail(&dir, e);
        }
        Ok(())
    })
}

/// Outcome of [`write_file_atomic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtomicWriteOutcome {
    pub bytes_written: usize,
    pub overwritten: bool,
}

fn validate_target_file_path(path: &RemotePath) -> Result<&[u8], SftpError> {
    let raw = path.as_bytes();
    if raw.is_empty() || raw.contains(&0) || raw.ends_with(b"/") {
        return Err(SftpError::InvalidName {
            name: path.display(),
            reason: "target path must name a file, not a directory or root",
        });
    }
    let Some(name) = path.file_name() else {
        return Err(SftpError::InvalidName {
            name: path.display(),
            reason: "target path has no file name",
        });
    };
    if name.is_empty() || name == b"." || name == b".." {
        return Err(SftpError::InvalidName {
            name: path.display(),
            reason: "target path must name a regular file",
        });
    }
    Ok(name)
}

fn atomic_temp_sibling(target: &RemotePath) -> RemotePath {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(seq);
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    h.write(target.as_bytes());
    let token = h.finish();
    let name = format!(".nekoterm-w-{token:016x}-{seq}{PARTIAL_SUFFIX}");
    match target.parent() {
        Some(dir) => dir.join(name.as_bytes()),
        None => RemotePath::new(name.into_bytes()),
    }
}

fn check_existing_writable_target(
    target: &RemotePath,
    attrs: &Attrs,
    overwrite: bool,
    posix_rename: bool,
) -> Result<(), SftpError> {
    if attrs.is_symlink() {
        return Err(SftpError::Unsupported {
            what: "replacing a symbolic link",
        });
    }
    if attrs.is_dir() {
        return Err(SftpError::Unsupported {
            what: "replacing a directory",
        });
    }
    // Fail closed: require an explicitly confirmed regular file (`FileType::File`), never
    // `FileType::Unknown` (missing mode bits) or special files.
    if attrs.file_type() != FileType::File {
        return Err(SftpError::Unsupported {
            what: "replacing a non-regular file or file of unknown type",
        });
    }
    if !overwrite {
        return Err(SftpError::Exists {
            path: target.display(),
        });
    }
    if !posix_rename {
        return Err(SftpError::ReplaceUnavailable {
            path: target.display(),
        });
    }
    Ok(())
}

/// Probe once per session whether plain `SSH_FXP_RENAME` silently replaces an existing target on
/// this server (matching `transfer.rs::ensure_rename_probe`).
async fn ensure_atomic_rename_probe(
    client: &SftpClient,
    target: &RemotePath,
) -> Result<(), SftpError> {
    if client.rename_replaces().is_some() {
        return Ok(());
    }
    let _gate = client.probe_gate().await;
    if client.rename_replaces().is_some() {
        return Ok(());
    }
    let a = atomic_temp_sibling(target);
    let b = atomic_temp_sibling(target);
    let attrs = Attrs {
        permissions: Some(0o600),
        ..Attrs::default()
    };
    let flags = OpenFlags::WRITE
        .or(OpenFlags::CREATE)
        .or(OpenFlags::EXCLUSIVE);
    let mut outcome: Result<Option<bool>, SftpError> = Ok(None);
    let mut made = 0u8;
    for p in [&a, &b] {
        match client.open_file(p.clone(), flags, &attrs).await {
            Ok(f) => {
                let _ = f.close().await;
                made += 1;
            }
            Err(e) if e.lost_session() || e.is_transient() => {
                outcome = Err(e);
                break;
            }
            Err(_) => break,
        }
    }
    if made == 2 && outcome.is_ok() {
        outcome = match client.rename_plain(&a, &b).await {
            Ok(()) => Ok(Some(true)),
            Err(e) if e.lost_session() || e.is_transient() => Err(e),
            Err(_) => Ok(Some(false)),
        };
    }
    for p in [&a, &b] {
        let _ = client.remove_file(p).await;
    }
    if let Some(replaces) = outcome? {
        client.set_rename_replaces(replaces);
    }
    Ok(())
}

/// Write `data` to `target` atomically without ever truncating or writing over the destination in
/// place.
///
/// Safety invariants:
/// * Always creates a brand-new sibling temporary file with `FXP_OPEN(WRITE | CREATE | EXCLUSIVE)`
///   and private `0o600` permissions.
/// * Preserves existing regular file `rwx` permissions (masked to `0o777`, never widening `0o600`
///   and never setting setuid/setgid/sticky bits) when overwriting.
/// * Never replaces a symbolic link, directory, special file, or `FileType::Unknown`.
/// * Refuses to overwrite an existing file when `overwrite == false` or when the server does not
///   advertise `posix-rename@openssh.com` (never deletes the destination first).
/// * When `overwrite == false` and `hardlink@openssh.com` is unavailable, probes plain rename
///   semantics and fails closed with [`SftpError::NoReplaceUnavailable`] if plain rename replaces
///   existing files (or could not be confirmed non-replacing).
/// * Verifies the temporary file's type and size and invokes `before_publish` immediately before
///   publishing; if `before_publish` returns `Err`, the temporary file is removed and `target` is
///   untouched.
pub async fn write_file_atomic<F>(
    client: &SftpClient,
    target: impl Into<RemotePath>,
    data: &[u8],
    overwrite: bool,
    before_publish: F,
) -> Result<AtomicWriteOutcome, SftpError>
where
    F: FnMut() -> Result<(), SftpError>,
{
    write_file_atomic_checked(client, target, data, overwrite, before_publish, || {
        std::future::ready(Ok(()))
    })
    .await
}

/// [`write_file_atomic`] with one more check, which may ask the server: `last_check` runs once,
/// after the temporary file is written and verified and right before it is published. If it fails
/// the temporary file is removed and `target` is untouched.
pub async fn write_file_atomic_checked<F, C, Fut>(
    client: &SftpClient,
    target: impl Into<RemotePath>,
    data: &[u8],
    overwrite: bool,
    mut before_publish: F,
    last_check: C,
) -> Result<AtomicWriteOutcome, SftpError>
where
    F: FnMut() -> Result<(), SftpError>,
    C: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), SftpError>>,
{
    let target = target.into();
    let _ = validate_target_file_path(&target)?;
    before_publish()?;

    // Pre-check target before allocating a temporary file on the server.
    let existing_perms = if let Some(existing) = client.try_lstat(&target).await? {
        check_existing_writable_target(
            &target,
            &existing,
            overwrite,
            client.extensions().posix_rename,
        )?;
        existing.permissions.map(|m| m & 0o777)
    } else {
        None
    };

    // Create a fresh sibling temporary file with CREAT | EXCL and private 0o600 permissions.
    let flags = OpenFlags::WRITE
        .or(OpenFlags::CREATE)
        .or(OpenFlags::EXCLUSIVE);
    let temp_attrs = Attrs {
        permissions: Some(0o600),
        ..Attrs::default()
    };
    let mut opened = None;
    let mut last_err = None;
    for _ in 0..8 {
        before_publish()?;
        let candidate = atomic_temp_sibling(&target);
        match client
            .open_file(candidate.clone(), flags, &temp_attrs)
            .await
        {
            Ok(file) => {
                opened = Some((candidate, file));
                break;
            }
            Err(e) if e.is_transient() => return Err(e),
            Err(e) => last_err = Some(e),
        }
    }
    let Some((temp_path, file)) = opened else {
        return Err(last_err.unwrap_or_else(|| SftpError::AtomicUnavailable {
            path: target.display(),
        }));
    };

    // Write full payload, apply preserved target mode (when overwriting), flush, and close handle;
    // remove temp on any failure.
    let write_res: Result<(), SftpError> = async {
        let step = (client.limits().write_len as usize).max(1);
        let mut off = 0u64;
        for chunk in data.chunks(step) {
            before_publish()?;
            file.write_at(off, chunk).await?;
            off += chunk.len() as u64;
        }
        if overwrite && let Some(mode) = existing_perms {
            let mode_attrs = Attrs {
                permissions: Some(mode),
                ..Attrs::default()
            };
            if let Err(e) = file.set_attrs(&mode_attrs).await
                && !matches!(
                    e,
                    SftpError::Status {
                        code: super::wire::StatusCode::OP_UNSUPPORTED,
                        ..
                    }
                )
            {
                return Err(e);
            }
        }
        if client.extensions().fsync {
            let _ = file.fsync().await;
        }
        file.close().await
    }
    .await;
    if let Err(err) = write_res {
        let _ = file.close().await;
        let _ = client.remove_file(&temp_path).await;
        return Err(err);
    }

    // Verify temp file is still a regular file with the exact size we wrote.
    let temp_ok = match client.try_lstat(&temp_path).await {
        Ok(Some(a)) => {
            a.file_type() == FileType::File && a.size.is_none_or(|sz| sz == data.len() as u64)
        }
        Ok(None) => false,
        Err(err) => {
            let _ = client.remove_file(&temp_path).await;
            return Err(err);
        }
    };
    if !temp_ok {
        let _ = client.remove_file(&temp_path).await;
        return Err(SftpError::AtomicUnavailable {
            path: target.display(),
        });
    }

    // Final capability/cancel check immediately before publishing.
    if let Err(err) = before_publish() {
        let _ = client.remove_file(&temp_path).await;
        return Err(err);
    }

    // Re-lstat destination right before rename/publish so symlinks/directories/raced files are caught.
    let dest_now = match client.try_lstat(&target).await {
        Ok(v) => v,
        Err(err) => {
            let _ = client.remove_file(&temp_path).await;
            return Err(err);
        }
    };
    // The caller's own check, then the cheap one again: it may have taken a while.
    let checked = match last_check().await {
        Ok(()) => before_publish(),
        Err(err) => Err(err),
    };
    if let Err(err) = checked {
        let _ = client.remove_file(&temp_path).await;
        return Err(err);
    }
    match dest_now {
        Some(attrs) => {
            if let Err(err) = check_existing_writable_target(
                &target,
                &attrs,
                overwrite,
                client.extensions().posix_rename,
            ) {
                let _ = client.remove_file(&temp_path).await;
                return Err(err);
            }
            if let Err(err) = client.posix_rename_direct(&temp_path, &target).await {
                let _ = client.remove_file(&temp_path).await;
                return Err(err);
            }
            Ok(AtomicWriteOutcome {
                bytes_written: data.len(),
                overwritten: true,
            })
        }
        None => {
            let pub_res = if !overwrite && client.extensions().hardlink {
                match client.hardlink(&temp_path, &target).await {
                    Ok(()) => {
                        let _ = client.remove_file(&temp_path).await;
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            } else if overwrite && client.extensions().posix_rename {
                client.posix_rename_direct(&temp_path, &target).await
            } else {
                // Plain `SSH_FXP_RENAME`: verify the server does not silently replace an existing
                // target when publishing a new file (`!overwrite`), matching `transfer.rs::publish_new`.
                if !overwrite {
                    if let Err(err) = ensure_atomic_rename_probe(client, &target).await {
                        let _ = client.remove_file(&temp_path).await;
                        return Err(err);
                    }
                    if client.rename_replaces() != Some(false) {
                        let _ = client.remove_file(&temp_path).await;
                        return Err(SftpError::NoReplaceUnavailable {
                            path: target.display(),
                        });
                    }
                }
                client
                    .rename(temp_path.clone(), target.clone(), false)
                    .await
            };
            if let Err(err) = pub_res {
                let _ = client.remove_file(&temp_path).await;
                return Err(err);
            }
            Ok(AtomicWriteOutcome {
                bytes_written: data.len(),
                overwritten: false,
            })
        }
    }
}

/// Delete a single remote regular file after verifying via `lstat` that it exists and is a regular
/// file (refusing directories, symbolic links, devices, and root paths).
///
/// Invokes `before_delete` immediately before issuing `FXP_REMOVE`.
pub async fn delete_regular_file<F>(
    client: &SftpClient,
    target: impl Into<RemotePath>,
    mut before_delete: F,
) -> Result<(), SftpError>
where
    F: FnMut() -> Result<(), SftpError>,
{
    let target = target.into();
    let _ = validate_target_file_path(&target)?;
    before_delete()?;

    let attrs = client.lstat(&target).await?;
    if attrs.is_symlink() {
        return Err(SftpError::Unsupported {
            what: "deleting a symbolic link (only regular files are allowed)",
        });
    }
    if attrs.is_dir() {
        return Err(SftpError::Unsupported {
            what: "deleting a directory (only regular files are allowed)",
        });
    }
    if attrs.file_type() != FileType::File {
        return Err(SftpError::Unsupported {
            what: "deleting a non-regular file (only regular files are allowed)",
        });
    }

    before_delete()?;
    client.remove_file(&target).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::sftp::client::SftpOptions;
    use crate::ssh::sftp::wire::{
        FXP_ATTRS, FXP_CLOSE, FXP_EXTENDED, FXP_FSETSTAT, FXP_HANDLE, FXP_INIT, FXP_LSTAT,
        FXP_OPEN, FXP_REMOVE, FXP_RENAME, FXP_STATUS, FXP_VERSION, FXP_WRITE, Rd, StatusCode, Wr,
    };
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Clone, Debug)]
    struct MockEntry {
        mode: Option<u32>,
        data: Vec<u8>,
    }

    #[derive(Default)]
    struct MockFs {
        entries: HashMap<Vec<u8>, MockEntry>,
        handles: HashMap<u32, (Vec<u8>, Vec<u8>)>,
        next_handle: u32,
        saw_open_flags: Vec<(Vec<u8>, u32, Option<u32>)>,
        plain_rename_replaces: bool,
    }

    fn mock_attrs(e: &MockEntry) -> Attrs {
        Attrs {
            size: Some(e.data.len() as u64),
            permissions: e.mode,
            ..Attrs::default()
        }
    }

    async fn spawn_mock_sftp(
        fs: Arc<Mutex<MockFs>>,
        posix_rename: bool,
        hardlink: bool,
    ) -> SftpClient {
        let (cli, mut srv) = tokio::io::duplex(256 * 1024);
        tokio::spawn(async move {
            let mut lenb = [0u8; 4];
            loop {
                if srv.read_exact(&mut lenb).await.is_err() {
                    return;
                }
                let len = u32::from_be_bytes(lenb) as usize;
                let mut pkt = vec![0u8; len];
                if srv.read_exact(&mut pkt).await.is_err() {
                    return;
                }
                let mut rd = Rd::new(&pkt);
                let Ok(ty) = rd.u8() else { return };
                let reply = match ty {
                    FXP_INIT => {
                        let mut w = Wr::new(FXP_VERSION, 64);
                        w.u32(3);
                        if posix_rename {
                            w.string(b"posix-rename@openssh.com").string(b"1");
                        }
                        if hardlink {
                            w.string(b"hardlink@openssh.com").string(b"1");
                        }
                        w.finish()
                    }
                    FXP_LSTAT => {
                        let id = rd.u32().unwrap();
                        let path = rd.string().unwrap().to_vec();
                        let g = fs.lock().unwrap();
                        if let Some(e) = g.entries.get(&path) {
                            let mut w = Wr::new(FXP_ATTRS, 64);
                            w.u32(id).attrs(&mock_attrs(e));
                            w.finish()
                        } else {
                            let mut w = Wr::new(FXP_STATUS, 32);
                            w.u32(id)
                                .u32(StatusCode::NO_SUCH_FILE.0)
                                .string(b"no such file")
                                .string(b"");
                            w.finish()
                        }
                    }
                    FXP_OPEN => {
                        let id = rd.u32().unwrap();
                        let path = rd.string().unwrap().to_vec();
                        let pflags = rd.u32().unwrap();
                        let open_attrs = rd.attrs().unwrap_or_default();
                        let mut g = fs.lock().unwrap();
                        g.saw_open_flags
                            .push((path.clone(), pflags, open_attrs.permissions));
                        let excl = (pflags & OpenFlags::EXCLUSIVE.0) != 0;
                        if excl && g.entries.contains_key(&path) {
                            let mut w = Wr::new(FXP_STATUS, 32);
                            w.u32(id)
                                .u32(StatusCode::FAILURE.0)
                                .string(b"exists")
                                .string(b"");
                            w.finish()
                        } else {
                            g.next_handle += 1;
                            let hid = g.next_handle;
                            let perm_bits = open_attrs.permissions.unwrap_or(0o644) & 0o777;
                            g.entries.insert(
                                path.clone(),
                                MockEntry {
                                    mode: Some(0o100000 | perm_bits),
                                    data: Vec::new(),
                                },
                            );
                            g.handles.insert(hid, (path, Vec::new()));
                            let mut w = Wr::new(FXP_HANDLE, 16);
                            w.u32(id).string(&hid.to_be_bytes());
                            w.finish()
                        }
                    }
                    FXP_FSETSTAT => {
                        let id = rd.u32().unwrap();
                        let hbytes = rd.string().unwrap();
                        let attrs = rd.attrs().unwrap_or_default();
                        let hid = u32::from_be_bytes(hbytes.try_into().unwrap());
                        let mut g = fs.lock().unwrap();
                        if let Some((path, _)) = g.handles.get(&hid).cloned()
                            && let Some(e) = g.entries.get_mut(&path)
                            && let Some(new_perms) = attrs.permissions
                        {
                            let file_bits = e.mode.unwrap_or(0o100644) & !0o7777;
                            e.mode = Some(file_bits | (new_perms & 0o7777));
                        }
                        let mut w = Wr::new(FXP_STATUS, 16);
                        w.u32(id).u32(StatusCode::OK.0).string(b"").string(b"");
                        w.finish()
                    }
                    FXP_WRITE => {
                        let id = rd.u32().unwrap();
                        let hbytes = rd.string().unwrap();
                        let off = rd.u64().unwrap() as usize;
                        let data = rd.string().unwrap();
                        let hid = u32::from_be_bytes(hbytes.try_into().unwrap());
                        let mut g = fs.lock().unwrap();
                        let (path, buf) = g.handles.get_mut(&hid).unwrap();
                        if buf.len() < off + data.len() {
                            buf.resize(off + data.len(), 0);
                        }
                        buf[off..off + data.len()].copy_from_slice(data);
                        let p = path.clone();
                        let snapshot = buf.clone();
                        if let Some(e) = g.entries.get_mut(&p) {
                            e.data = snapshot;
                        }
                        let mut w = Wr::new(FXP_STATUS, 16);
                        w.u32(id).u32(StatusCode::OK.0).string(b"").string(b"");
                        w.finish()
                    }
                    FXP_CLOSE => {
                        let id = rd.u32().unwrap();
                        let hbytes = rd.string().unwrap();
                        let hid = u32::from_be_bytes(hbytes.try_into().unwrap());
                        fs.lock().unwrap().handles.remove(&hid);
                        let mut w = Wr::new(FXP_STATUS, 16);
                        w.u32(id).u32(StatusCode::OK.0).string(b"").string(b"");
                        w.finish()
                    }
                    FXP_REMOVE => {
                        let id = rd.u32().unwrap();
                        let path = rd.string().unwrap().to_vec();
                        let mut g = fs.lock().unwrap();
                        let code = if g.entries.remove(&path).is_some() {
                            StatusCode::OK
                        } else {
                            StatusCode::NO_SUCH_FILE
                        };
                        let mut w = Wr::new(FXP_STATUS, 16);
                        w.u32(id).u32(code.0).string(b"").string(b"");
                        w.finish()
                    }
                    FXP_RENAME => {
                        let id = rd.u32().unwrap();
                        let from = rd.string().unwrap().to_vec();
                        let to = rd.string().unwrap().to_vec();
                        let mut g = fs.lock().unwrap();
                        let code = if !g.plain_rename_replaces && g.entries.contains_key(&to) {
                            StatusCode::FAILURE
                        } else if let Some(v) = g.entries.remove(&from) {
                            g.entries.insert(to, v);
                            StatusCode::OK
                        } else {
                            StatusCode::NO_SUCH_FILE
                        };
                        let mut w = Wr::new(FXP_STATUS, 16);
                        w.u32(id).u32(code.0).string(b"").string(b"");
                        w.finish()
                    }
                    FXP_EXTENDED => {
                        let id = rd.u32().unwrap();
                        let name = rd.string().unwrap().to_vec();
                        let a = rd.string().unwrap().to_vec();
                        let b = rd.string().unwrap().to_vec();
                        let mut g = fs.lock().unwrap();
                        let code = if name == b"posix-rename@openssh.com" {
                            if let Some(v) = g.entries.remove(&a) {
                                g.entries.insert(b, v);
                                StatusCode::OK
                            } else {
                                StatusCode::NO_SUCH_FILE
                            }
                        } else if name == b"hardlink@openssh.com" {
                            if g.entries.contains_key(&b) {
                                StatusCode::FAILURE
                            } else if let Some(v) = g.entries.get(&a).cloned() {
                                g.entries.insert(b, v);
                                StatusCode::OK
                            } else {
                                StatusCode::NO_SUCH_FILE
                            }
                        } else {
                            StatusCode::OP_UNSUPPORTED
                        };
                        let mut w = Wr::new(FXP_STATUS, 16);
                        w.u32(id).u32(code.0).string(b"").string(b"");
                        w.finish()
                    }
                    _ => return,
                };
                if srv.write_all(&reply).await.is_err() {
                    return;
                }
            }
        });
        SftpClient::from_stream(cli, SftpOptions::default())
            .await
            .expect("mock SFTP handshake")
    }

    #[tokio::test]
    async fn write_file_atomic_uses_excl_temp_and_enforces_overwrite_and_symlink_guards() {
        let fs = Arc::new(Mutex::new(MockFs::default()));
        fs.lock().unwrap().entries.insert(
            b"/srv/link.txt".to_vec(),
            MockEntry {
                mode: Some(0o120777),
                data: b"/etc/passwd".to_vec(),
            },
        );
        fs.lock().unwrap().entries.insert(
            b"/srv/dir".to_vec(),
            MockEntry {
                mode: Some(0o040755),
                data: Vec::new(),
            },
        );
        let client = spawn_mock_sftp(fs.clone(), true, true).await;

        // 1. Fresh file write succeeds via CREAT | EXCL temp file with private 0o600 mode.
        let out = write_file_atomic(&client, "/srv/app.conf", b"v1=true\n", false, || Ok(()))
            .await
            .expect("new file write");
        assert_eq!(out.bytes_written, 8);
        assert!(!out.overwritten);
        {
            let g = fs.lock().unwrap();
            assert_eq!(
                g.entries.get(b"/srv/app.conf".as_slice()).unwrap().data,
                b"v1=true\n"
            );
            assert_eq!(g.saw_open_flags.len(), 1);
            let (opened_path, flags, open_mode) = &g.saw_open_flags[0];
            assert_ne!(opened_path, b"/srv/app.conf");
            assert_ne!(flags & OpenFlags::CREATE.0, 0);
            assert_ne!(flags & OpenFlags::EXCLUSIVE.0, 0);
            assert_eq!(*open_mode, Some(0o600));
        }

        // 2. Existing file refused when overwrite == false.
        let err = write_file_atomic(&client, "/srv/app.conf", b"v2\n", false, || Ok(()))
            .await
            .expect_err("must refuse overwrite when overwrite=false");
        assert!(matches!(err, SftpError::Exists { .. }), "{err:?}");

        // 3. Existing file replaced atomically when overwrite == true.
        let out2 = write_file_atomic(&client, "/srv/app.conf", b"v2=true\n", true, || Ok(()))
            .await
            .expect("overwrite file");
        assert!(out2.overwritten);
        assert_eq!(
            fs.lock()
                .unwrap()
                .entries
                .get(b"/srv/app.conf".as_slice())
                .unwrap()
                .data,
            b"v2=true\n"
        );

        // 4. Symlink and directory are ALWAYS refused even with overwrite == true.
        assert!(matches!(
            write_file_atomic(&client, "/srv/link.txt", b"bad", true, || Ok(())).await,
            Err(SftpError::Unsupported { .. })
        ));
        assert!(matches!(
            write_file_atomic(&client, "/srv/dir", b"bad", true, || Ok(())).await,
            Err(SftpError::Unsupported { .. })
        ));

        // 5. Cancellation right before publish removes temp file and leaves destination untouched.
        let mut calls = 0usize;
        let cancelled = write_file_atomic(&client, "/srv/app.conf", b"v3", true, || {
            calls += 1;
            if calls >= 4 {
                Err(SftpError::Cancelled)
            } else {
                Ok(())
            }
        })
        .await;
        assert!(matches!(cancelled, Err(SftpError::Cancelled)));
        let g = fs.lock().unwrap();
        assert_eq!(
            g.entries.get(b"/srv/app.conf".as_slice()).unwrap().data,
            b"v2=true\n"
        );
        assert!(
            !g.entries
                .keys()
                .any(|k| String::from_utf8_lossy(k).contains(PARTIAL_SUFFIX)),
            "temp file must be cleaned up on cancel"
        );
    }

    #[tokio::test]
    async fn write_file_atomic_refuses_overwrite_without_posix_rename() {
        let fs = Arc::new(Mutex::new(MockFs::default()));
        fs.lock().unwrap().entries.insert(
            b"/srv/existing.txt".to_vec(),
            MockEntry {
                mode: Some(0o100644),
                data: b"keep".to_vec(),
            },
        );
        let client = spawn_mock_sftp(fs.clone(), false, false).await;
        let err = write_file_atomic(&client, "/srv/existing.txt", b"new", true, || Ok(()))
            .await
            .expect_err("must refuse overwrite without posix-rename");
        assert!(
            matches!(err, SftpError::ReplaceUnavailable { .. }),
            "{err:?}"
        );
        assert_eq!(
            fs.lock()
                .unwrap()
                .entries
                .get(b"/srv/existing.txt".as_slice())
                .unwrap()
                .data,
            b"keep"
        );
    }

    #[tokio::test]
    async fn delete_regular_file_refuses_dirs_symlinks_root_and_honors_cancel() {
        let fs = Arc::new(Mutex::new(MockFs::default()));
        {
            let mut g = fs.lock().unwrap();
            g.entries.insert(
                b"/srv/a.txt".to_vec(),
                MockEntry {
                    mode: Some(0o100644),
                    data: b"hi".to_vec(),
                },
            );
            g.entries.insert(
                b"/srv/dir".to_vec(),
                MockEntry {
                    mode: Some(0o040755),
                    data: Vec::new(),
                },
            );
            g.entries.insert(
                b"/srv/link".to_vec(),
                MockEntry {
                    mode: Some(0o120777),
                    data: b"/srv/a.txt".to_vec(),
                },
            );
        }
        let client = spawn_mock_sftp(fs.clone(), true, true).await;

        assert!(matches!(
            delete_regular_file(&client, "/", || Ok(())).await,
            Err(SftpError::InvalidName { .. })
        ));
        assert!(matches!(
            delete_regular_file(&client, "/srv/dir", || Ok(())).await,
            Err(SftpError::Unsupported { .. })
        ));
        assert!(matches!(
            delete_regular_file(&client, "/srv/link", || Ok(())).await,
            Err(SftpError::Unsupported { .. })
        ));

        // Cancelled right before FXP_REMOVE leaves file intact.
        let mut calls = 0usize;
        assert!(matches!(
            delete_regular_file(&client, "/srv/a.txt", || {
                calls += 1;
                if calls >= 2 {
                    Err(SftpError::Cancelled)
                } else {
                    Ok(())
                }
            })
            .await,
            Err(SftpError::Cancelled)
        ));
        assert!(
            fs.lock()
                .unwrap()
                .entries
                .contains_key(b"/srv/a.txt".as_slice())
        );

        // Regular file delete succeeds.
        delete_regular_file(&client, "/srv/a.txt", || Ok(()))
            .await
            .expect("delete regular file");
        assert!(
            !fs.lock()
                .unwrap()
                .entries
                .contains_key(b"/srv/a.txt".as_slice())
        );
    }

    #[tokio::test]
    async fn write_file_atomic_fails_closed_on_unknown_file_type_and_replacing_plain_rename() {
        // 1. lstat returning permissions: None (FileType::Unknown) MUST be refused.
        let fs_unknown = Arc::new(Mutex::new(MockFs::default()));
        fs_unknown.lock().unwrap().entries.insert(
            b"/srv/mystery".to_vec(),
            MockEntry {
                mode: None,
                data: b"secret".to_vec(),
            },
        );
        let client_u = spawn_mock_sftp(fs_unknown.clone(), true, true).await;
        assert!(matches!(
            write_file_atomic(&client_u, "/srv/mystery", b"overwrite", true, || Ok(())).await,
            Err(SftpError::Unsupported { .. })
        ));
        assert_eq!(
            fs_unknown
                .lock()
                .unwrap()
                .entries
                .get(b"/srv/mystery".as_slice())
                .unwrap()
                .data,
            b"secret"
        );

        // 2. hardlink == false + plain rename replaces existing -> overwrite == false MUST fail
        // with NoReplaceUnavailable and remove the temp file cleanly.
        let fs_rep = Arc::new(Mutex::new(MockFs {
            plain_rename_replaces: true,
            ..MockFs::default()
        }));
        let client_r = spawn_mock_sftp(fs_rep.clone(), false, false).await;
        let err = write_file_atomic(&client_r, "/srv/new.txt", b"hello", false, || Ok(()))
            .await
            .expect_err("must fail closed when plain rename replaces and hardlink is absent");
        assert!(
            matches!(err, SftpError::NoReplaceUnavailable { .. }),
            "{err:?}"
        );
        let g = fs_rep.lock().unwrap();
        assert!(!g.entries.contains_key(b"/srv/new.txt".as_slice()));
        assert!(
            !g.entries
                .keys()
                .any(|k| String::from_utf8_lossy(k).contains(PARTIAL_SUFFIX)),
            "temp and probe files must be removed on NoReplaceUnavailable"
        );
    }

    #[tokio::test]
    async fn write_file_atomic_preserves_0600_and_private_staging_without_widening() {
        let fs = Arc::new(Mutex::new(MockFs::default()));
        fs.lock().unwrap().entries.insert(
            b"/srv/secret.env".to_vec(),
            MockEntry {
                mode: Some(0o100600),
                data: b"OLD=1\n".to_vec(),
            },
        );
        fs.lock().unwrap().entries.insert(
            b"/srv/config.ini".to_vec(),
            MockEntry {
                mode: Some(0o104640), // setuid + 0640 -> setuid must be stripped, 0640 preserved
                data: b"a=1\n".to_vec(),
            },
        );
        let client = spawn_mock_sftp(fs.clone(), true, true).await;

        let out1 = write_file_atomic(&client, "/srv/secret.env", b"NEW=2\n", true, || Ok(()))
            .await
            .expect("overwrite 0600");
        assert!(out1.overwritten);
        let out2 = write_file_atomic(&client, "/srv/config.ini", b"a=2\n", true, || Ok(()))
            .await
            .expect("overwrite 0640");
        assert!(out2.overwritten);

        let g = fs.lock().unwrap();
        assert_eq!(
            g.entries.get(b"/srv/secret.env".as_slice()).unwrap().mode,
            Some(0o100600)
        );
        assert_eq!(
            g.entries.get(b"/srv/config.ini".as_slice()).unwrap().mode,
            Some(0o100640)
        );
        assert!(
            g.saw_open_flags
                .iter()
                .all(|(_, _, perm)| *perm == Some(0o600)),
            "all temporary staging files must be opened with 0o600"
        );
    }
}
