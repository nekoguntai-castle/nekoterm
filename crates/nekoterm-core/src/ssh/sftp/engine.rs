//! Run one transfer (a file or a tree, in any direction) without the queue.

use super::error::{NoSpace, SftpError};
use super::partial::TempFiles;
use super::progress::{ProgressSnapshot, Tracker};
use super::transfer::{
    ControlToken, Dest, FileControl, FileEvent, FileOutcome, Place, Run, Signal, SkipReason,
    TransferOptions, transfer_file,
};
use super::tree::{TreeReport, transfer_tree};
use super::wire::{FileType, StatusCode};
use std::sync::Arc;
use std::time::Duration;

/// How a transfer ended (when it did not fail).
#[derive(Debug, Clone, PartialEq)]
pub enum TransferResult {
    File(FileOutcome),
    /// A directory tree. `stopped` is `Some` when it was paused or cancelled part way; the
    /// report says what had been done by then.
    Tree {
        report: TreeReport,
        stopped: Option<Signal>,
    },
}

impl TransferResult {
    /// Stopped by a pause request.
    pub fn is_paused(&self) -> bool {
        matches!(
            self,
            TransferResult::File(FileOutcome::Paused)
                | TransferResult::Tree {
                    stopped: Some(Signal::Pause),
                    ..
                }
        )
    }
    pub fn is_cancelled(&self) -> bool {
        matches!(
            self,
            TransferResult::File(FileOutcome::Cancelled)
                | TransferResult::Tree {
                    stopped: Some(Signal::Cancel),
                    ..
                }
        )
    }
}

/// What a caller can hang on a transfer besides pause and cancel.
pub struct TransferHooks {
    /// Throttled snapshots (at most one per [`TransferOptions::progress_interval`], plus one at
    /// the start and one at the end).
    pub on_progress: Box<dyn Fn(ProgressSnapshot) + Send + Sync>,
    /// One event per file (started, completed, skipped, failed), for a list in a GUI.
    pub on_file: Option<Arc<dyn Fn(FileEvent) + Send + Sync>>,
    /// The ledger of partial and completed files. Pass the same one to every attempt of the
    /// same transfer so a restart continues instead of starting over, and call
    /// [`TempFiles::remove_all`] when giving up.
    pub temps: TempFiles,
    /// Which files of a tree the user skipped ([`FileControl::skip`]); pass the same one to every
    /// attempt so a skip lasts.
    pub files: FileControl,
}

impl Default for TransferHooks {
    fn default() -> Self {
        TransferHooks {
            on_progress: Box::new(|_| {}),
            on_file: None,
            temps: TempFiles::new(),
            files: FileControl::new(),
        }
    }
}

/// After a cancel the transfer gets this long to wind down by itself (close its files, remove
/// its partial file); then it is dropped where it stands, whatever it waits for (a server that
/// does not answer, a stuck file system call), and `run_transfer_with` returns. What it left is
/// in the ledger, which a clean-up ([`TempFiles::remove_all`]) removes.
pub const CANCEL_GRACE: Duration = Duration::from_millis(250);

/// Move `src` to `dst`: a file, or a whole directory (the destination is then the directory
/// that receives the contents). Pause, resume and cancel go through `ctl`; `on_progress` gets
/// throttled snapshots (at most one per [`TransferOptions::progress_interval`], plus one at
/// the start and one at the end).
///
/// Returns `Err` for failures. A tree with some failed items returns `Ok` with the failures in
/// its report; the queue turns those into [`SftpError::Partial`].
pub async fn run_transfer(
    src: &Place,
    dst: &Place,
    options: TransferOptions,
    ctl: ControlToken,
    on_progress: impl Fn(ProgressSnapshot) + Send + Sync + 'static,
) -> Result<TransferResult, SftpError> {
    run_transfer_with(
        src,
        dst,
        options,
        ctl,
        TransferHooks {
            on_progress: Box::new(on_progress),
            ..TransferHooks::default()
        },
    )
    .await
}

/// [`run_transfer`] with per-file events and a caller-owned ledger.
pub async fn run_transfer_with(
    src: &Place,
    dst: &Place,
    options: TransferOptions,
    ctl: ControlToken,
    hooks: TransferHooks,
) -> Result<TransferResult, SftpError> {
    let watch = ctl.clone();
    let body = run_body(src, dst, options, ctl, hooks);
    tokio::pin!(body);
    tokio::select! {
        biased;
        r = &mut body => r,
        // Cancel is prompt: every await of the body (a `setstat`, a `mkdir`, a rename) is
        // covered at once, not one by one.
        () = async { watch.wait_cancel().await; tokio::time::sleep(CANCEL_GRACE).await } => {
            // What the dropped run still has going on is counted in the ledger; the clean-up waits for it.
            Ok(TransferResult::File(FileOutcome::Cancelled))
        }
    }
}

async fn run_body(
    src: &Place,
    dst: &Place,
    options: TransferOptions,
    ctl: ControlToken,
    hooks: TransferHooks,
) -> Result<TransferResult, SftpError> {
    let opts = Arc::new(options);
    let tracker = Arc::new(Tracker::new(opts.progress_interval, hooks.on_progress));
    let run = Run {
        opts,
        ctl,
        tracker: tracker.clone(),
        ask: Arc::new(tokio::sync::Mutex::new(())),
        temps: hooks.temps,
        umask: super::localfs::umask(),
        files: hooks.on_file,
        fctl: hooks.files,
        label: None,
    };
    // An "apply to all" answer is about the attempt it was given in (see `TempFiles::clear_sticky`).
    run.temps.clear_sticky();

    let outcome: Result<TransferResult, SftpError> = async {
        let follow_src = run.opts.follow_top_level_symlink;
        let info = match if follow_src {
            src.stat().await?
        } else {
            src.lstat().await?
        } {
            Some(i) => i,
            None => {
                return Err(match src {
                    Place::Local(p) => SftpError::Local {
                        op: "stat",
                        path: p.display().to_string(),
                        message: "no such file or directory".into(),
                        transient: false,
                    },
                    Place::Remote(_, p) => {
                        SftpError::status("stat", StatusCode::NO_SUCH_FILE, b"", Some(p.as_bytes()))
                    }
                    Place::LocalIn(c) => SftpError::Local {
                        op: "stat",
                        path: c.path().display().to_string(),
                        message: "no such file or directory".into(),
                        transient: false,
                    },
                });
            }
        };
        if info.kind == FileType::Symlink && !follow_src {
            tracker.counters.add_files_total(1);
            tracker.totals_final();
            tracker.file_done();
            run.emit(FileEvent::Skipped {
                path: src.display(),
                reason: SkipReason::Symlink,
            });
            tracker.flush();
            return Ok(TransferResult::File(FileOutcome::Skipped(
                SkipReason::Symlink,
            )));
        }
        ensure_distinct(src, dst, info.kind == FileType::Dir).await?;
        let result = match info.kind {
            FileType::File => {
                tracker.counters.set_bytes_total(info.size.unwrap_or(0));
                tracker.counters.add_files_total(1);
                tracker.totals_final();
                tracker.set_current(Some(src.display()));
                tracker.flush();
                let d = Dest::for_place(dst, true, run.temps.inflight()).await?;
                run.emit(FileEvent::Started {
                    path: src.display(),
                });
                let out = match transfer_file(&run, src, &d, &info, None, follow_src).await {
                    Ok(o) => o,
                    Err(e) => {
                        run.emit(FileEvent::Failed {
                            path: src.display(),
                            error: e.clone(),
                        });
                        return Err(e);
                    }
                };
                match &out {
                    FileOutcome::Completed {
                        bytes, destination, ..
                    } => run.emit(FileEvent::Completed {
                        path: src.display(),
                        bytes: *bytes,
                        destination: destination.clone(),
                    }),
                    FileOutcome::Skipped(reason) => {
                        tracker
                            .counters
                            .bytes_done
                            .store(info.size.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
                        run.emit(FileEvent::Skipped {
                            path: src.display(),
                            reason: *reason,
                        });
                    }
                    _ => {}
                }
                if matches!(out, FileOutcome::Completed { .. } | FileOutcome::Skipped(_)) {
                    tracker.file_done();
                }
                TransferResult::File(out)
            }
            FileType::Dir if run.opts.expect_destination.is_some() => {
                // One scan stamp is about one destination file; it cannot stand for every child of a tree.
                return Err(SftpError::Local {
                    op: "transfer",
                    path: src.display().to_string(),
                    message: "a copy checked against a scan is for one file, not a folder".into(),
                    transient: false,
                });
            }
            FileType::Dir => {
                tracker.flush();
                let r = transfer_tree(&run, src, dst).await?;
                TransferResult::Tree {
                    report: r.report,
                    stopped: r.stop,
                }
            }
            _ => {
                return Err(SftpError::Local {
                    op: "transfer",
                    path: src.display().to_string(),
                    message: "not a file or a directory".into(),
                    transient: false,
                });
            }
        };
        // A probe that a lost connection interrupted earlier in this transfer left empty hidden files: removed now.
        if let Place::Remote(c, _) = dst {
            super::transfer::remove_old_probes(&run.temps, c).await;
        }
        tracker.flush();
        Ok(result)
    }
    .await;
    match outcome {
        Err(e) => Err(confirm_server_full(e, dst, tracker.remaining()).await),
        ok => ok,
    }
}

/// Whether a `statvfs` answer shows the disk has no room for `remaining` more bytes: nothing
/// available, or less than is still to be written. No answer shows nothing.
fn statvfs_shows_full(avail_bytes: Option<u64>, remaining: u64) -> bool {
    avail_bytes.is_some_and(|a| a == 0 || a < remaining)
}

/// A generic failure on a write to a server ([`NoSpace::ServerMaybe`]) is turned into
/// [`SftpError::ServerFull`] only when `statvfs@openssh.com` shows the disk is full for what is left
/// to write. A server without it, an answer that does not come in time, or free room leave the
/// error as the server gave it.
async fn confirm_server_full(e: SftpError, dst: &Place, remaining: u64) -> SftpError {
    if e.no_space() != Some(NoSpace::ServerMaybe) {
        return e;
    }
    let Place::Remote(c, p) = dst else {
        return e;
    };
    let dir = p.parent().unwrap_or_else(|| p.clone());
    let avail = match tokio::time::timeout(Duration::from_secs(5), c.statvfs(dir)).await {
        Ok(Ok(v)) => Some(v.blocks_avail.saturating_mul(v.fragment_size.max(1))),
        _ => None,
    };
    if statvfs_shows_full(avail, remaining) {
        SftpError::ServerFull {
            path: p.display().as_str().to_string(),
        }
    } else {
        e
    }
}

fn same(what: &str) -> SftpError {
    SftpError::Local {
        op: "transfer",
        path: what.to_string(),
        message:
            "source and destination are the same file (or the destination is inside the source)"
                .into(),
        transient: false,
    }
}

/// Refuse a copy onto itself: it would recurse for
/// ever. Paths are resolved (`realpath`) before they are compared, so `a//b`, `a/./b`, links
/// and case on a case-insensitive file system do not get past it. Two *sessions* to one server
/// cannot be told apart from here (they are compared by resolved path only within one session).
async fn ensure_distinct(src: &Place, dst: &Place, is_dir: bool) -> Result<(), SftpError> {
    match (src, dst) {
        (Place::Local(s), Place::Local(d)) => {
            let (s, d) = (s.clone(), d.clone());
            let shown = s.display().to_string();
            let r = super::localfs::blocking(move || {
                let (cs, cd) = (
                    super::localfs::resolve_existing(&s),
                    super::localfs::resolve_existing(&d),
                );
                let sk = fold(&cs);
                let dk = fold(&cd);
                Ok(dk == sk || (is_dir && dk.starts_with(&format!("{sk}/"))))
            })
            .await
            .unwrap_or(false);
            if r { Err(same(&shown)) } else { Ok(()) }
        }
        (Place::Remote(c1, p1), Place::Remote(c2, p2)) if c1.same_session(c2) => {
            let rs = c1.realpath(p1).await?;
            let rd = match c2.try_stat(p2).await? {
                Some(_) => c2.realpath(p2).await?,
                None => match (p2.parent(), p2.file_name()) {
                    (Some(par), Some(n)) => match c2.try_stat(&par).await? {
                        Some(_) => c2.realpath(&par).await?.join(n),
                        None => return Ok(()),
                    },
                    _ => return Ok(()),
                },
            };
            let sk = String::from_utf8_lossy(rs.as_bytes())
                .trim_end_matches('/')
                .to_string();
            let dk = String::from_utf8_lossy(rd.as_bytes())
                .trim_end_matches('/')
                .to_string();
            if dk == sk || (is_dir && dk.starts_with(&format!("{sk}/"))) {
                Err(same(&p1.display().to_string()))
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

/// Compare local paths the way the file system would.
fn fold(p: &std::path::Path) -> String {
    let s = p
        .to_string_lossy()
        .trim_end_matches(['/', '\\'])
        .replace('\\', "/");
    if cfg!(any(windows, target_os = "macos")) {
        s.to_lowercase()
    } else {
        s
    }
}

#[cfg(test)]
mod full_disk_tests {
    use super::*;

    #[test]
    fn only_a_statvfs_answer_makes_the_server_full() {
        // No room at all, or less than is left to write: full.
        assert!(statvfs_shows_full(Some(0), 10));
        assert!(statvfs_shows_full(Some(500), 6_000));
        // Room for the rest: the failure was something else (a quota, a permission), not "full".
        assert!(!statvfs_shows_full(Some(6_000), 500));
        assert!(!statvfs_shows_full(Some(500), 500));
        // The server has no statvfs, or did not answer: nothing is shown.
        assert!(!statvfs_shows_full(None, 500));
    }

    #[test]
    fn a_generic_write_failure_to_a_local_place_is_left_alone() {
        let e = SftpError::status("write", StatusCode::FAILURE, b"Failure", None);
        let r = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(confirm_server_full(
                e.clone(),
                &Place::Local(std::path::PathBuf::from("/tmp/x")),
                10,
            ));
        assert_eq!(r, e);
        assert_eq!(r.no_space(), Some(NoSpace::ServerMaybe));
    }
}
