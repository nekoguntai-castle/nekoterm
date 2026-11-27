//! Remote operations the engine has no single call for. The engine's `remove_all` reports only
//! when it is done; the pane shows the count as it goes and can be cancelled, so the walk is
//! done here with the engine's public single-request calls (links are removed, never followed).

use futures::stream::{self, StreamExt};
use nekoterm_core::ssh::sftp::{FileType, RemotePath, SftpClient, SftpError};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Counters the UI reads while a delete runs.
#[derive(Default, Debug)]
pub struct DeleteCounts {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub failed: AtomicU64,
}

impl DeleteCounts {
    pub fn removed(&self) -> u64 {
        self.files.load(Ordering::Relaxed) + self.dirs.load(Ordering::Relaxed)
    }
    pub fn failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
}

const MAX_DEPTH: usize = 64;
const FAN_OUT: usize = 8;

type Fut<'a> = Pin<Box<dyn Future<Output = Result<(), SftpError>> + Send + 'a>>;

/// Remove `path` and everything below it. Failures of single items are counted and do not stop
/// the rest; a lost connection does (the error is returned). Dropping the future stops the walk
/// at once (that is how the pane cancels it).
pub async fn delete_tree(
    client: &SftpClient,
    path: RemotePath,
    counts: Arc<DeleteCounts>,
) -> Result<(), SftpError> {
    remove(client, path, &counts, 0).await
}

fn remove<'a>(
    c: &'a SftpClient,
    path: RemotePath,
    counts: &'a Arc<DeleteCounts>,
    depth: usize,
) -> Fut<'a> {
    Box::pin(async move {
        let kind = c.lstat(&path).await?.file_type();
        if kind != FileType::Dir {
            c.remove_file(&path).await?;
            counts.files.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        if depth >= MAX_DEPTH {
            counts.failed.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        let mut rd = c.read_dir(&path).await?;
        let mut subdirs: Vec<RemotePath> = Vec::new();
        let mut leaves: Vec<RemotePath> = Vec::new();
        while let Some(batch) = rd.next_batch().await? {
            for e in batch {
                let child = path.join(e.name.as_bytes());
                match e.file_type() {
                    FileType::Dir => subdirs.push(child),
                    FileType::Unknown => match c.lstat(&child).await {
                        Ok(a) if a.file_type() == FileType::Dir => subdirs.push(child),
                        Ok(_) => leaves.push(child),
                        Err(e) if e.is_transient() || e.ends_session() => return Err(e),
                        Err(_) => {
                            counts.failed.fetch_add(1, Ordering::Relaxed);
                        }
                    },
                    _ => leaves.push(child),
                }
            }
            // Leaves of this batch go at once, a few in flight; sub-folders wait for the end of the
            // listing so that only one directory handle per level is open.
            let work = std::mem::take(&mut leaves);
            let mut results = stream::iter(work)
                .map(|p| async move { (c.remove_file(&p).await, p) })
                .buffer_unordered(FAN_OUT);
            while let Some((r, _)) = results.next().await {
                match r {
                    Ok(()) => {
                        counts.files.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) if e.is_transient() || e.ends_session() => return Err(e),
                    Err(_) => {
                        counts.failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
        rd.close().await;
        for d in subdirs {
            remove(c, d, counts, depth + 1).await?;
        }
        match c.remove_dir(&path).await {
            Ok(()) => {
                counts.dirs.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(e) if e.is_transient() || e.ends_session() => Err(e),
            Err(_) => {
                counts.failed.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }
    })
}
