//! Operations built from several requests.

use super::client::SftpClient;
use super::error::SftpError;
use super::path::RemotePath;
use super::wire::FileType;
use crate::ssh::Untrusted;
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use std::sync::Mutex;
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
