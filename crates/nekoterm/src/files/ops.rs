//! Remote operations the engine has no single call for. The engine's `remove_all` reports only
//! when it is done; the pane shows the count as it goes and can be cancelled, so the walk is
//! done here with the engine's public single-request calls (links are removed, never followed).

use super::board::plain_error;
use super::model::{kind_label, safe_text};
use futures::stream::{self, StreamExt};
use nekoterm_core::ssh::sftp::{
    FileType, Place, RemotePath, SftpClient, SftpError, StatusCode, find_orphans,
    find_orphans_in_tree,
};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Counters the UI reads while a delete runs.
#[derive(Default, Debug)]
pub struct DeleteCounts {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub failed: AtomicU64,
    /// Items the user picked that are gone (a folder counts once, not with what was inside it).
    picked: AtomicU64,
    /// Entries looked at so far, over everything this run deletes (the total bound).
    seen: AtomicU64,
    first: Mutex<Option<String>>,
}

impl DeleteCounts {
    pub fn removed(&self) -> u64 {
        self.files.load(Ordering::Relaxed) + self.dirs.load(Ordering::Relaxed)
    }
    pub fn failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }
    /// The picked items that are gone: the number the "Delete N items?" question counted.
    pub fn picked(&self) -> u64 {
        self.picked.load(Ordering::Relaxed)
    }
    /// The count the status line names. A clean delete says how many items were picked (a folder
    /// is one item, as in the question); a delete with a failure or a stop says how many entries
    /// went, because some of the picked ones are only partly removed.
    pub fn removed_for_summary(&self, clean: bool) -> u64 {
        if clean && self.failed() == 0 {
            self.picked()
        } else {
            self.removed()
        }
    }
    /// The first thing that could not be removed, in plain words (item and reason).
    pub fn first_problem(&self) -> Option<String> {
        self.first
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    fn fail(&self, path: &RemotePath, reason: String) {
        self.failed.fetch_add(1, Ordering::Relaxed);
        let mut g = self
            .first
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.is_none() {
            *g = Some(format!("{}: {reason}", safe_text(path.as_bytes())));
        }
    }
}

/// How far a delete walks. A folder with more entries than this, or a delete that has looked at
/// more than `total` entries, stops with a plain message; the names held in memory are bounded by
/// the same figures. The defaults are the engine's own: a listing stops at 1,000,000 entries and
/// `TransferOptions::max_tree_entries` is 5,000,000.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub per_dir: u64,
    pub total: u64,
}

pub const LIMITS: Limits = Limits {
    per_dir: 1_000_000,
    total: 5_000_000,
};

const MAX_DEPTH: usize = 64;
const FAN_OUT: usize = 8;

type Fut<'a> = Pin<Box<dyn Future<Output = Result<bool, SftpError>> + Send + 'a>>;

/// Does what the dialog showed still match what is there? An item the user saw as a folder must
/// still be a folder, a file or a link still not a folder; an item shown with no type is removed
/// only when it is still not a folder.
pub fn kinds_agree(confirmed: FileType, now: FileType) -> bool {
    match confirmed {
        FileType::Unknown => now != FileType::Dir,
        k => k == now,
    }
}

/// An error that ends the whole delete: the session is gone or the user cancelled.
fn fatal(e: &SftpError) -> bool {
    e.is_transient() || e.ends_session() || e.lost_session()
}

fn is_missing(e: &SftpError) -> bool {
    matches!(e, SftpError::Status { code, .. } if *code == StatusCode::NO_SUCH_FILE)
}

/// Remove `path` and everything below it, if it still is a `confirmed` kind of item. A failure of
/// a single item (a folder that cannot be read, a file that cannot be removed) is counted with its
/// reason and the walk goes on with the siblings; a lost connection or a bound stops it (the error
/// is returned). Dropping the future stops the walk at once (that is how the pane cancels it).
pub async fn delete_tree(
    client: &SftpClient,
    path: RemotePath,
    confirmed: FileType,
    counts: Arc<DeleteCounts>,
) -> Result<(), SftpError> {
    delete_tree_with(client, path, confirmed, counts, LIMITS).await
}

pub async fn delete_tree_with(
    client: &SftpClient,
    path: RemotePath,
    confirmed: FileType,
    counts: Arc<DeleteCounts>,
    limits: Limits,
) -> Result<(), SftpError> {
    let gone = remove(client, path, Some(confirmed), &counts, limits, 0).await?;
    if gone {
        counts.picked.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

/// Remove one item. `Ok(true)`: it is gone; `Ok(false)`: something stayed (counted).
fn remove<'a>(
    c: &'a SftpClient,
    path: RemotePath,
    confirmed: Option<FileType>,
    counts: &'a Arc<DeleteCounts>,
    limits: Limits,
    depth: usize,
) -> Fut<'a> {
    Box::pin(async move {
        let kind = match c.lstat(&path).await {
            Ok(a) => a.file_type(),
            Err(e) if is_missing(&e) => return Ok(true),
            Err(e) if fatal(&e) => return Err(e),
            Err(e) => {
                counts.fail(&path, plain_error(&e));
                return Ok(false);
            }
        };
        if let Some(conf) = confirmed
            && !kinds_agree(conf, kind)
        {
            counts.fail(
                &path,
                format!(
                    "It was a different kind of item when you chose it ({}); now it is: {}. Nothing was removed.",
                    kind_label(conf),
                    kind_label(kind)
                ),
            );
            return Ok(false);
        }
        if kind != FileType::Dir {
            return match c.remove_file(&path).await {
                Ok(()) => {
                    counts.files.fetch_add(1, Ordering::Relaxed);
                    Ok(true)
                }
                Err(e) if is_missing(&e) => Ok(true),
                Err(e) if fatal(&e) => Err(e),
                Err(e) => {
                    counts.fail(&path, plain_error(&e));
                    Ok(false)
                }
            };
        }
        if depth >= MAX_DEPTH {
            counts.fail(&path, "The folders are nested too deeply.".into());
            return Ok(false);
        }
        let mut clean = true;
        let mut rd = match c.read_dir(&path).await {
            Ok(r) => r,
            Err(e) if fatal(&e) => return Err(e),
            Err(e) => {
                counts.fail(&path, plain_error(&e));
                return Ok(false);
            }
        };
        let mut subdirs: Vec<RemotePath> = Vec::new();
        let mut leaves: Vec<RemotePath> = Vec::new();
        let mut in_dir = 0u64;
        loop {
            let batch = match rd.next_batch().await {
                Ok(Some(b)) => b,
                Ok(None) => break,
                Err(e) if fatal(&e) => return Err(e),
                Err(e) => {
                    counts.fail(&path, plain_error(&e));
                    clean = false;
                    break;
                }
            };
            in_dir += batch.len() as u64;
            let seen =
                counts.seen.fetch_add(batch.len() as u64, Ordering::Relaxed) + batch.len() as u64;
            if in_dir > limits.per_dir {
                return Err(SftpError::Limit(
                    "a folder has more entries than can be deleted in one go",
                ));
            }
            if seen > limits.total {
                return Err(SftpError::Limit(
                    "more items than can be deleted in one go were found",
                ));
            }
            for e in batch {
                let child = path.join(e.name.as_bytes());
                match e.file_type() {
                    FileType::Dir => subdirs.push(child),
                    FileType::Unknown => match c.lstat(&child).await {
                        Ok(a) if a.file_type() == FileType::Dir => subdirs.push(child),
                        Ok(_) => leaves.push(child),
                        Err(e) if is_missing(&e) => {}
                        Err(e) if fatal(&e) => return Err(e),
                        Err(e) => {
                            counts.fail(&child, plain_error(&e));
                            clean = false;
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
            while let Some((r, p)) = results.next().await {
                match r {
                    Ok(()) => {
                        counts.files.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) if is_missing(&e) => {}
                    Err(e) if fatal(&e) => return Err(e),
                    Err(e) => {
                        counts.fail(&p, plain_error(&e));
                        clean = false;
                    }
                }
            }
        }
        rd.close().await;
        for d in subdirs {
            if !remove(c, d, None, counts, limits, depth + 1).await? {
                clean = false;
            }
        }
        if !clean {
            // Something below stayed (and was counted): removing this folder would fail again.
            return Ok(false);
        }
        match c.remove_dir(&path).await {
            Ok(()) => {
                counts.dirs.fetch_add(1, Ordering::Relaxed);
                Ok(true)
            }
            Err(e) if is_missing(&e) => Ok(true),
            Err(e) if fatal(&e) => Err(e),
            Err(e) => {
                counts.fail(&path, plain_error(&e));
                Ok(false)
            }
        }
    })
}

// ------------------------------------------------------------------ partial files

/// Where a transfer puts its item.
#[derive(Clone, Debug)]
pub enum Where {
    Local(PathBuf),
    Remote(RemotePath),
}

/// The final place of a transfer's item, and whether it is a folder (whose partial files are
/// inside it) or one file (whose partial file is beside it).
#[derive(Clone, Debug)]
pub struct DestInfo {
    pub at: Where,
    pub is_dir: bool,
}

impl DestInfo {
    /// The name the item is meant to have (the real bytes).
    pub fn name(&self) -> Vec<u8> {
        match &self.at {
            Where::Local(p) => p.file_name().map(super::local::raw_of).unwrap_or_default(),
            Where::Remote(p) => p.file_name().map(<[u8]>::to_vec).unwrap_or_default(),
        }
    }

    /// The folder where its partial files would be, drawn safely.
    pub fn folder_text(&self) -> String {
        match (&self.at, self.is_dir) {
            (Where::Local(p), true) => safe_text(p.to_string_lossy().as_bytes()),
            (Where::Local(p), false) => safe_text(
                p.parent()
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_default()
                    .as_bytes(),
            ),
            (Where::Remote(p), true) => safe_text(p.as_bytes()),
            (Where::Remote(p), false) => safe_text(
                p.parent()
                    .map(|d| d.as_bytes().to_vec())
                    .unwrap_or_default()
                    .as_slice(),
            ),
        }
    }
}

/// Partial files of a transfer that are still at its destination: the hidden
/// `.NAME.<16 hex digits>.nekopart` files, found by their exact form. `Err` says why the place
/// could not be looked at (no connection): what is there is then unknown.
pub async fn find_leftovers(
    info: &DestInfo,
    client: Option<SftpClient>,
) -> Result<Vec<String>, String> {
    let name = info.name();
    let (place, tree) = match (&info.at, info.is_dir) {
        (Where::Local(p), true) => (Place::Local(p.clone()), true),
        (Where::Local(p), false) => match p.parent() {
            Some(d) => (Place::Local(d.to_path_buf()), false),
            None => return Ok(Vec::new()),
        },
        (Where::Remote(p), is_dir) => {
            let Some(c) = client.filter(|c| !c.is_closed()) else {
                return Err("the connection to the server is down".into());
            };
            if is_dir {
                (Place::Remote(c, p.clone()), true)
            } else {
                match p.parent() {
                    Some(d) => (Place::Remote(c, d), false),
                    None => return Ok(Vec::new()),
                }
            }
        }
    };
    let gone = |e: &SftpError| match e {
        SftpError::Status { code, .. } => *code == StatusCode::NO_SUCH_FILE,
        SftpError::Local { message, .. } => {
            if let Place::Local(dir) = &place
                && !dir.exists()
            {
                return true;
            }
            let low = message.to_lowercase();
            low.contains("no such file")
                || low.contains("cannot find the file")
                || low.contains("cannot find the path")
        }
        _ => false,
    };
    let found = if tree {
        find_orphans_in_tree(&place, 16).await
    } else {
        find_orphans(&place).await
    };
    match found {
        Ok(v) => {
            let prefix = {
                let mut p = vec![b'.'];
                p.extend_from_slice(&name);
                p.push(b'.');
                p
            };
            Ok(v.into_iter()
                .filter(|o| tree || o.raw_name.starts_with(&prefix))
                .map(|o| safe_text(&o.raw_name))
                .collect())
        }
        Err(e) if gone(&e) => Ok(Vec::new()),
        Err(e) => Err(plain_error(&e)),
    }
}

/// What a failed row says when its partial files could not all be removed.
pub fn leftover_text(info: &DestInfo, result: &Result<Vec<String>, String>) -> Option<String> {
    let folder = info.folder_text();
    match result {
        Ok(names) if names.is_empty() => None,
        Ok(names) => Some(format!(
            "Not removed: {}{} in {folder}. They are hidden files; delete them by hand if you do not retry.",
            names.iter().take(3).cloned().collect::<Vec<_>>().join(", "),
            if names.len() > 3 {
                format!(" and {} more", names.len() - 3)
            } else {
                String::new()
            }
        )),
        Err(why) => Some(format!(
            "Partly copied files may still be in {folder} ({why}). They are hidden files named .NAME.(16 letters and digits).nekopart."
        )),
    }
}

/// A look for leftovers ([`find_leftovers`]) with a bound. One that does not end in time is an
/// `Err`: what is at the destination is unknown, and the row says so.
pub async fn leftovers_within(
    bound: std::time::Duration,
    look: impl Future<Output = Result<Vec<String>, String>>,
) -> Result<Vec<String>, String> {
    match tokio::time::timeout(bound, look).await {
        Ok(r) => r,
        Err(_) => Err("the place did not answer in time".into()),
    }
}

/// "N files and folders": a count of entries that went, which is not the count of items picked
/// (a folder picked is one item but also takes what is inside it).
pub fn entries(n: u64) -> String {
    if n == 1 {
        "1 file or folder".to_string()
    } else {
        format!("{n} files and folders")
    }
}

/// The summary of a finished or stopped delete, in plain words.
pub fn delete_summary(
    removed: u64,
    failed: u64,
    first: Option<&str>,
    stopped: Option<&SftpError>,
) -> String {
    let items = |n: u64| format!("{n} item{}", if n == 1 { "" } else { "s" });
    let mut s = match (failed, stopped) {
        (0, None) => return format!("Deleted {}.", items(removed)),
        (_, None) => format!("{removed} removed, {failed} could not be removed."),
        (0, Some(e)) => format!(
            "Delete stopped after {} were removed: {}",
            entries(removed),
            plain_error(e)
        ),
        (_, Some(e)) => format!(
            "Delete stopped: {removed} removed, {failed} could not be removed. {}",
            plain_error(e)
        ),
    };
    if let Some(f) = first {
        s.push_str(&format!(" First problem: {f}"));
    }
    s
}

// These tests run the walk against OpenSSH's `sftp-server` on this machine's file system (file
// modes, symbolic links), so they are Unix-only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use nekoterm_core::ssh::sftp::SftpOptions;
    use std::os::unix::fs::PermissionsExt;

    /// OpenSSH's `sftp-server` over pipes: the "server" is this machine's file system, so what
    /// the walk did can be looked at on disk.
    async fn server() -> Option<(SftpClient, tokio::process::Child)> {
        let found = [
            "/usr/lib/openssh/sftp-server",
            "/usr/libexec/openssh/sftp-server",
            "/usr/lib/ssh/sftp-server",
            "/usr/libexec/sftp-server",
        ]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists());
        let Some(bin) = found else {
            assert!(
                std::env::var("NEKOTERM_SSH_TESTS").is_ok_and(|v| v == "skip"),
                "sftp-server not found (set NEKOTERM_SSH_TESTS=skip to run without it)"
            );
            return None;
        };
        let mut child = tokio::process::Command::new(bin)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let (r, w) = (child.stdout.take()?, child.stdin.take()?);
        let c = SftpClient::from_stream(tokio::io::join(r, w), SftpOptions::default())
            .await
            .ok()?;
        Some((c, child))
    }

    fn rp(p: &std::path::Path) -> RemotePath {
        RemotePath::from(p.to_str().unwrap_or_default())
    }

    fn running_as_root() -> bool {
        // Permission bits do not stop root: the unreadable-folder test cannot show anything.
        std::fs::read_dir("/root").is_ok() && std::env::var("USER").is_ok_and(|u| u == "root")
    }

    #[test]
    fn what_was_shown_must_still_be_what_is_there() {
        assert!(kinds_agree(FileType::File, FileType::File));
        assert!(kinds_agree(FileType::Dir, FileType::Dir));
        assert!(!kinds_agree(FileType::File, FileType::Dir));
        assert!(!kinds_agree(FileType::Dir, FileType::File));
        assert!(!kinds_agree(FileType::Symlink, FileType::Dir));
        assert!(kinds_agree(FileType::Unknown, FileType::File));
        assert!(!kinds_agree(FileType::Unknown, FileType::Dir));
    }

    #[test]
    fn a_clean_delete_counts_the_picked_items_not_what_was_inside() {
        // One folder picked, holding one file: two entries went, one item was picked.
        let counts = DeleteCounts::default();
        counts.files.fetch_add(1, Ordering::Relaxed);
        counts.dirs.fetch_add(1, Ordering::Relaxed);
        counts.picked.fetch_add(1, Ordering::Relaxed);
        assert_eq!(counts.removed(), 2);
        assert_eq!(
            delete_summary(counts.removed_for_summary(true), 0, None, None),
            "Deleted 1 item."
        );
        // A stopped delete still says how many entries went.
        assert_eq!(counts.removed_for_summary(false), 2);
    }

    #[test]
    fn the_summary_says_removed_failed_and_the_first_reason() {
        assert_eq!(delete_summary(3, 0, None, None), "Deleted 3 items.");
        assert_eq!(delete_summary(1, 0, None, None), "Deleted 1 item.");
        let s = delete_summary(5, 2, Some("/x/b: The server did not allow that"), None);
        assert!(s.starts_with("5 removed, 2 could not be removed."), "{s}");
        assert!(s.contains("First problem: /x/b: The server"), "{s}");
        let s = delete_summary(5, 0, None, Some(&SftpError::ConnectionLost("eof".into())));
        assert!(
            s.starts_with("Delete stopped after 5 files and folders were removed"),
            "{s}"
        );
    }

    /// The dialog said "File" for `x`; by the time the delete runs `x` is a folder with contents.
    #[tokio::test]
    async fn a_file_that_became_a_folder_is_not_removed() {
        let Some((c, _s)) = server().await else {
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let x = d.path().join("x");
        std::fs::create_dir(&x).unwrap();
        for i in 0..5 {
            std::fs::write(x.join(format!("important{i}")), b"data").unwrap();
        }
        let counts = Arc::new(DeleteCounts::default());
        let r = delete_tree(&c, rp(&x), FileType::File, counts.clone()).await;
        assert!(r.is_ok());
        assert_eq!((counts.removed(), counts.failed()), (0, 1));
        assert_eq!(std::fs::read_dir(&x).unwrap().count(), 5, "nothing removed");
        let why = counts.first_problem().unwrap_or_default();
        assert!(why.contains("different kind of item"), "{why}");
    }

    #[tokio::test]
    async fn a_folder_that_became_a_file_is_not_removed_either() {
        let Some((c, _s)) = server().await else {
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let x = d.path().join("x");
        std::fs::write(&x, b"now a file").unwrap();
        let counts = Arc::new(DeleteCounts::default());
        delete_tree(&c, rp(&x), FileType::Dir, counts.clone())
            .await
            .unwrap();
        assert!(x.exists());
        assert_eq!((counts.removed(), counts.failed()), (0, 1));
    }

    #[tokio::test]
    async fn a_confirmed_tree_is_removed_with_its_contents_and_a_link_is_not_followed() {
        let Some((c, _s)) = server().await else {
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let keep = d.path().join("keep");
        std::fs::create_dir(&keep).unwrap();
        std::fs::write(keep.join("precious"), b"1").unwrap();
        let top = d.path().join("top");
        std::fs::create_dir_all(top.join("sub/deeper")).unwrap();
        std::fs::write(top.join("a"), b"a").unwrap();
        std::fs::write(top.join("sub/deeper/b"), b"b").unwrap();
        std::os::unix::fs::symlink(&keep, top.join("link")).unwrap();
        let counts = Arc::new(DeleteCounts::default());
        delete_tree(&c, rp(&top), FileType::Dir, counts.clone())
            .await
            .unwrap();
        assert!(!top.exists());
        assert!(
            keep.join("precious").exists(),
            "the link was removed, not followed"
        );
        assert_eq!(counts.failed(), 0);
        assert_eq!(counts.removed(), 6, "a, b, link, deeper, sub, top");
    }

    /// One unreadable sub-folder stops nothing else: its siblings and the later selected items go.
    #[tokio::test]
    async fn one_unreadable_subfolder_does_not_stop_the_rest() {
        if running_as_root() {
            return;
        }
        let Some((c, _s)) = server().await else {
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let top = d.path().join("top");
        std::fs::create_dir(&top).unwrap();
        for n in ["a", "b", "c", "d"] {
            let s = top.join(n);
            std::fs::create_dir(&s).unwrap();
            std::fs::write(s.join("f"), b"1").unwrap();
        }
        std::fs::set_permissions(top.join("b"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let later = d.path().join("later.txt");
        std::fs::write(&later, b"x").unwrap();
        let counts = Arc::new(DeleteCounts::default());
        // Two selected items, as the pane runs them: the second still goes after the first had a failure.
        let r1 = delete_tree(&c, rp(&top), FileType::Dir, counts.clone()).await;
        let r2 = delete_tree(&c, rp(&later), FileType::File, counts.clone()).await;
        assert!(r1.is_ok() && r2.is_ok());
        let left: Vec<_> = std::fs::read_dir(&top)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        std::fs::set_permissions(top.join("b"), std::fs::Permissions::from_mode(0o755)).ok();
        assert_eq!(
            left,
            vec![std::ffi::OsString::from("b")],
            "only the unreadable one is left"
        );
        assert!(!later.exists(), "the next selected item was removed");
        // a/f, a, c/f, c, d/f, d and later.txt; b is the one failure.
        assert_eq!((counts.removed(), counts.failed()), (7, 1));
        let first = counts.first_problem().unwrap_or_default();
        assert!(first.contains("/b: "), "names the folder: {first}");
    }

    /// Looking at the destination has a bound: a server that does not answer cannot keep the row
    /// "removing partial files" (Retry and Clear disabled) for good. What is there is then unknown.
    #[tokio::test]
    async fn a_look_for_leftovers_that_does_not_end_says_so_after_its_bound() {
        let never = std::future::pending::<Result<Vec<String>, String>>();
        let r = leftovers_within(std::time::Duration::from_millis(20), never).await;
        assert_eq!(r, Err("the place did not answer in time".to_string()));
        let info = DestInfo {
            at: Where::Local(PathBuf::from("/x/a.bin")),
            is_dir: false,
        };
        assert!(
            leftover_text(&info, &r).is_some(),
            "the row stays and says so"
        );
        let quick = async { Ok(vec!["a".to_string()]) };
        assert_eq!(
            leftovers_within(std::time::Duration::from_secs(5), quick).await,
            Ok(vec!["a".to_string()])
        );
    }

    #[tokio::test]
    async fn leftover_partial_files_are_found_beside_a_file_and_inside_a_folder_on_both_sides() {
        let d = tempfile::tempdir().unwrap();
        let part = |n: &str| format!(".{n}.0123456789abcdef.nekopart");
        std::fs::write(d.path().join(part("a.bin")), b"x").unwrap();
        std::fs::write(d.path().join(part("other")), b"x").unwrap();
        std::fs::create_dir_all(d.path().join("tree/sub")).unwrap();
        std::fs::write(d.path().join("tree/sub").join(part("deep")), b"x").unwrap();
        // A file the user made with a similar name is not ours.
        std::fs::write(d.path().join(".a.bin.nekopart"), b"x").unwrap();
        let file = DestInfo {
            at: Where::Local(d.path().join("a.bin")),
            is_dir: false,
        };
        assert_eq!(file.name(), b"a.bin");
        assert_eq!(
            find_leftovers(&file, None).await.unwrap(),
            vec![part("a.bin")]
        );
        let tree = DestInfo {
            at: Where::Local(d.path().join("tree")),
            is_dir: true,
        };
        assert_eq!(
            find_leftovers(&tree, None).await.unwrap(),
            vec![part("deep")]
        );
        // The folder was never made: nothing is left.
        let none = DestInfo {
            at: Where::Local(d.path().join("nowhere/x")),
            is_dir: false,
        };
        assert!(find_leftovers(&none, None).await.unwrap().is_empty());
        // The same on a server.
        let Some((c, _s)) = server().await else {
            return;
        };
        let rfile = DestInfo {
            at: Where::Remote(rp(&d.path().join("a.bin"))),
            is_dir: false,
        };
        assert_eq!(
            find_leftovers(&rfile, Some(c.clone())).await.unwrap(),
            vec![part("a.bin")]
        );
        // Offline: what is there is not known, and the answer says so.
        let off = find_leftovers(&rfile, None).await;
        assert!(
            off.as_ref().is_err_and(|e| e.contains("connection")),
            "{off:?}"
        );
        let text = leftover_text(&rfile, &off).unwrap_or_default();
        assert!(
            text.contains("may still be in") && text.contains(".nekopart"),
            "{text}"
        );
        let text = leftover_text(&file, &Ok(vec![part("a.bin")])).unwrap_or_default();
        assert!(
            text.starts_with("Not removed: .a.bin.0123456789abcdef.nekopart in "),
            "{text}"
        );
        assert!(leftover_text(&file, &Ok(vec![])).is_none());
    }

    #[tokio::test]
    async fn the_walk_stops_at_a_bound_with_a_plain_message() {
        let Some((c, _s)) = server().await else {
            return;
        };
        let d = tempfile::tempdir().unwrap();
        let top = d.path().join("top");
        std::fs::create_dir(&top).unwrap();
        for i in 0..20 {
            std::fs::write(top.join(format!("f{i:02}")), b"1").unwrap();
        }
        // More entries in one folder than the bound.
        let counts = Arc::new(DeleteCounts::default());
        let r = delete_tree_with(
            &c,
            rp(&top),
            FileType::Dir,
            counts.clone(),
            Limits {
                per_dir: 10,
                total: 1_000,
            },
        )
        .await;
        assert!(matches!(r, Err(SftpError::Limit(_))), "{r:?}");
        assert!(top.exists(), "nothing past the bound was walked into");
        // More entries over several folders than the total bound.
        let many = d.path().join("many");
        for s in 0..5 {
            std::fs::create_dir_all(many.join(format!("s{s}"))).unwrap();
            for i in 0..4 {
                std::fs::write(many.join(format!("s{s}/f{i}")), b"1").unwrap();
            }
        }
        let counts = Arc::new(DeleteCounts::default());
        let r = delete_tree_with(
            &c,
            rp(&many),
            FileType::Dir,
            counts,
            Limits {
                per_dir: 100,
                total: 12,
            },
        )
        .await;
        assert!(matches!(r, Err(SftpError::Limit(_))), "{r:?}");
        let msg = delete_summary(0, 0, None, r.as_ref().err());
        assert!(msg.contains("limit"), "{msg}");
    }
}
