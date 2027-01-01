//! Running one undo from the flight recorder against the server: each check is made again here,
//! as late as the protocol allows.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use nekoterm_core::ssh::sftp::{
    FileType, RemotePath, SftpClient, SftpError, write_file_atomic_checked,
};

use super::inline_edit::{read_remote_inline_file, sha256_bytes};
use crate::flight_recorder::{ItemStamp, UndoHook};
use crate::ui::panes::PaneId;

pub(crate) const STOPPED: &str = "The undo was stopped: Watch only or Prod-Lock turned on.";
pub(crate) const CHANGED: &str =
    "The file changed on the server after the edit. Nothing was written.";
pub(crate) const REPLACED: &str = "The item changed since the rename. Nothing was renamed.";
pub(crate) const CLOSED: &str = "The undo was stopped: its Files view was closed.";

/// `result`, saying why it was stopped.
pub(crate) fn stop_reason(result: Result<(), String>, closed: bool) -> Result<(), String> {
    match result {
        Err(e) if closed && e == STOPPED => Err(CLOSED.into()),
        other => other,
    }
}

/// Whether what is under the new name is still what arrived there. A folder's size and time move
/// with what is done inside it, which an undo of its rename does not touch.
fn same_item(then: &ItemStamp, now: &ItemStamp) -> bool {
    then.kind == now.kind && (now.kind == FileType::Dir || then == now)
}

struct Running {
    connection: String,
    /// The pane whose timeline the undo was started from, and whether it was Production then.
    pane: PaneId,
    pane_was_prod: bool,
    stop: Weak<AtomicBool>,
}

/// The undos under way in every window, so that a lock turning on anywhere for the same
/// connection reaches them.
#[derive(Default)]
pub(crate) struct RunningUndos(Vec<Running>);

impl gpui::Global for RunningUndos {}

impl RunningUndos {
    pub(crate) fn add(
        connection: String,
        pane: PaneId,
        pane_was_prod: bool,
        stop: &Arc<AtomicBool>,
        cx: &mut gpui::App,
    ) {
        let all = &mut cx.default_global::<RunningUndos>().0;
        all.retain(|r| r.stop.strong_count() > 0);
        all.push(Running {
            connection,
            pane,
            pane_was_prod,
            stop: Arc::downgrade(stop),
        });
    }

    fn stop_if(cx: &mut gpui::App, which: impl Fn(&Running) -> bool) {
        if cx.has_global::<RunningUndos>() {
            for r in cx.global::<RunningUndos>().0.iter().filter(|r| which(r)) {
                if let Some(stop) = r.stop.upgrade() {
                    stop.store(true, Ordering::Release);
                }
            }
        }
    }

    /// Undos started on `connection` so far.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn started_for_test(connection: &str, cx: &gpui::App) -> usize {
        cx.try_global::<RunningUndos>().map_or(0, |all| {
            all.0.iter().filter(|r| r.connection == connection).count()
        })
    }

    /// Watch only turned on.
    pub(crate) fn stop_all(cx: &mut gpui::App) {
        Self::stop_if(cx, |_| true);
    }

    /// Prod-Lock turned on in a browser on `connection`.
    pub(crate) fn stop_connection(connection: &str, cx: &mut gpui::App) {
        Self::stop_if(cx, |r| r.connection == connection);
    }

    /// The pane of the log is Production now.
    pub(crate) fn stop_pane_turned_prod(pane: PaneId, cx: &mut gpui::App) {
        Self::stop_if(cx, |r| r.pane == pane && !r.pane_was_prod);
    }
}

async fn item_stamp(client: &SftpClient, path: &RemotePath) -> Result<ItemStamp, SftpError> {
    let attrs = client.lstat(path.clone()).await?;
    Ok(ItemStamp {
        kind: attrs.file_type(),
        size: attrs.size,
        mtime: attrs.mtime,
    })
}

/// Rename, then note what arrived under the new name. A failed look leaves `item` empty: the
/// rename stands and has no undo.
pub(crate) async fn rename_and_stamp(
    client: SftpClient,
    from: RemotePath,
    to: RemotePath,
    item: Arc<std::sync::OnceLock<ItemStamp>>,
) -> Result<(), SftpError> {
    client.rename(from, to.clone(), false).await?;
    if let Ok(stamp) = item_stamp(&client, &to).await {
        let _ = item.set(stamp);
    }
    Ok(())
}

fn stop_check(stop: &AtomicBool) -> Result<(), SftpError> {
    if stop.load(Ordering::Acquire) {
        Err(SftpError::Cancelled)
    } else {
        Ok(())
    }
}

/// The file at `path` is still a regular file holding exactly what the edit wrote.
async fn still_as_written(
    client: &SftpClient,
    path: &RemotePath,
    sha256: &[u8; 32],
    size: u64,
) -> Result<bool, SftpError> {
    let attrs = client.lstat(path.clone()).await?;
    if attrs.file_type() != FileType::File || attrs.size.is_some_and(|s| s != size) {
        return Ok(false);
    }
    let bytes = read_remote_inline_file(client, path).await?;
    Ok(bytes.len() as u64 == size && &sha256_bytes(&bytes) == sha256)
}

pub(crate) async fn run_undo(
    client: SftpClient,
    hook: UndoHook,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    run_undo_with(client, hook, stop, || {}).await
}

/// `uploading` runs while an edit's earlier content is on its way (the tests change the file
/// there).
async fn run_undo_with(
    client: SftpClient,
    hook: UndoHook,
    stop: Arc<AtomicBool>,
    uploading: impl Fn() + Send,
) -> Result<(), String> {
    let failed = |e: SftpError| {
        if matches!(e, SftpError::Cancelled) {
            STOPPED.to_string()
        } else {
            format!("Could not undo: {}", super::board::plain_error(&e))
        }
    };
    match hook {
        UndoHook::Rename { from, to, item } => {
            if client.try_lstat(&to).await.map_err(failed)?.is_none() {
                return Err("The renamed item is not there any more.".into());
            }
            let now = item_stamp(&client, &to).await.map_err(failed)?;
            if !item.get().is_some_and(|then| same_item(then, &now)) {
                return Err(REPLACED.into());
            }
            if client.try_lstat(&from).await.map_err(failed)?.is_some() {
                return Err("The old name is taken. Nothing was renamed.".into());
            }
            stop_check(&stop).map_err(failed)?;
            // Never replaces: the server refuses when the old name appeared meanwhile.
            client.rename(to, from, false).await.map_err(failed)
        }
        UndoHook::Edit {
            path,
            prior,
            post_sha256,
            post_size,
        } => {
            if !still_as_written(&client, &path, &post_sha256, post_size)
                .await
                .map_err(failed)?
            {
                return Err(CHANGED.into());
            }
            let changed = Arc::new(AtomicBool::new(false));
            let (seen, check_client, check_path) = (changed.clone(), client.clone(), path.clone());
            let check_stop = stop.clone();
            let result = write_file_atomic_checked(
                &client,
                path,
                prior.0.as_slice(),
                true,
                move || {
                    uploading();
                    stop_check(&check_stop)
                },
                // Read again once the new content is uploaded, just before it is published.
                move || async move {
                    if still_as_written(&check_client, &check_path, &post_sha256, post_size).await?
                    {
                        Ok(())
                    } else {
                        seen.store(true, Ordering::Release);
                        Err(SftpError::Cancelled)
                    }
                },
            )
            .await;
            match result {
                Ok(_) => Ok(()),
                Err(_) if changed.load(Ordering::Acquire) => Err(CHANGED.into()),
                Err(e) => Err(failed(e)),
            }
        }
    }
}

// Against OpenSSH's `sftp-server` on this machine's file system, like the tests of `ops`.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::files::server_tests::server;
    use crate::flight_recorder::UndoBytes;
    use zeroize::Zeroizing;

    fn rp(p: &std::path::Path) -> RemotePath {
        RemotePath::from(p.to_str().unwrap_or_default())
    }

    fn go() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    fn edit_hook(path: &std::path::Path, prior: &str, written: &str) -> UndoHook {
        UndoHook::Edit {
            path: rp(path),
            prior: UndoBytes(Arc::new(Zeroizing::new(prior.as_bytes().to_vec()))),
            post_sha256: sha256_bytes(written.as_bytes()),
            post_size: written.len() as u64,
        }
    }

    fn read(p: &std::path::Path) -> String {
        std::fs::read_to_string(p).unwrap_or_default()
    }

    #[tokio::test]
    async fn a_rename_is_undone_only_while_the_new_name_is_there_and_the_old_one_free() {
        let Some((c, _s)) = server().await else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        let item = Arc::new(std::sync::OnceLock::new());
        let hook = || UndoHook::Rename {
            from: rp(&old),
            to: rp(&new),
            item: item.clone(),
        };
        // The renamed item is gone.
        assert!(run_undo(c.clone(), hook(), go()).await.is_err());
        // The old name is taken: neither file is touched.
        std::fs::write(&old, "renamed").unwrap();
        rename_and_stamp(c.clone(), rp(&old), rp(&new), item.clone())
            .await
            .unwrap();
        std::fs::write(&old, "another").unwrap();
        assert!(run_undo(c.clone(), hook(), go()).await.is_err());
        assert_eq!(
            (read(&old), read(&new)),
            ("another".into(), "renamed".into())
        );
        std::fs::remove_file(&old).unwrap();
        // Something else sits under the new name: it is not moved.
        std::fs::rename(&new, dir.path().join("kept")).unwrap();
        std::fs::write(&new, "a different file").unwrap();
        assert_eq!(
            run_undo(c.clone(), hook(), go()).await,
            Err(REPLACED.to_string())
        );
        assert!(new.exists() && !old.exists());
        std::fs::rename(dir.path().join("kept"), &new).unwrap();
        // Stopped (Watch only, Prod-Lock): nothing moves.
        let stopped = Arc::new(AtomicBool::new(true));
        assert_eq!(
            run_undo(c.clone(), hook(), stopped).await,
            Err(STOPPED.to_string())
        );
        assert!(new.exists() && !old.exists());
        assert_eq!(run_undo(c, hook(), go()).await, Ok(()));
        assert_eq!(read(&old), "renamed");
        assert!(!new.exists());
    }

    #[tokio::test]
    async fn an_edit_is_undone_only_while_the_file_still_holds_what_was_written() {
        let Some((c, _s)) = server().await else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.conf");
        // Changed since the edit (same size, other content): nothing is written.
        std::fs::write(&file, "AFTER").unwrap();
        let hook = || edit_hook(&file, "before", "after");
        assert_eq!(
            run_undo(c.clone(), hook(), go()).await,
            Err(CHANGED.to_string())
        );
        assert_eq!(read(&file), "AFTER");
        std::fs::write(&file, "after").unwrap();
        let stopped = Arc::new(AtomicBool::new(true));
        assert_eq!(
            run_undo(c.clone(), hook(), stopped).await,
            Err(STOPPED.to_string())
        );
        assert_eq!(read(&file), "after");
        assert_eq!(run_undo(c, hook(), go()).await, Ok(()));
        assert_eq!(read(&file), "before");
    }

    /// The file changes while the earlier content is uploading: the check just before publishing
    /// refuses, the other writer's content stays and no temporary file is left.
    #[tokio::test]
    async fn a_refused_last_check_leaves_the_file_and_no_temporary() {
        let Some((c, _s)) = server().await else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.conf");
        std::fs::write(&file, "theirs").unwrap();
        let result = write_file_atomic_checked(
            &c,
            rp(&file),
            b"before",
            true,
            || Ok(()),
            || async { Err(SftpError::Cancelled) },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(read(&file), "theirs");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Another writer changes the file while the earlier content is uploading.
    #[tokio::test]
    async fn an_edit_undo_keeps_a_change_made_while_it_uploads() {
        let Some((c, _s)) = server().await else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.conf");
        std::fs::write(&file, "after").unwrap();
        let theirs = file.clone();
        let result = run_undo_with(c, edit_hook(&file, "before", "after"), go(), move || {
            std::fs::write(&theirs, "theirs").unwrap();
        })
        .await;
        assert_eq!(result, Err(CHANGED.to_string()));
        assert_eq!(read(&file), "theirs");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_renamed_folder_is_moved_back_after_things_changed_inside_it() {
        let Some((c, _s)) = server().await else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("old"), dir.path().join("new"));
        std::fs::create_dir(&old).unwrap();
        let item = Arc::new(std::sync::OnceLock::new());
        rename_and_stamp(c.clone(), rp(&old), rp(&new), item.clone())
            .await
            .unwrap();
        std::fs::write(new.join("added"), "x").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::open(&new)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let hook = UndoHook::Rename {
            from: rp(&old),
            to: rp(&new),
            item,
        };
        assert_eq!(run_undo(c, hook, go()).await, Ok(()));
        assert!(old.join("added").exists() && !new.exists());
    }

    #[test]
    fn an_undo_stopped_by_closing_the_browser_says_so() {
        assert_eq!(
            stop_reason(Err(STOPPED.into()), true),
            Err(CLOSED.to_string())
        );
        assert_eq!(
            stop_reason(Err(STOPPED.into()), false),
            Err(STOPPED.to_string())
        );
        assert_eq!(stop_reason(Ok(()), true), Ok(()));
        assert_eq!(
            stop_reason(Err(CHANGED.into()), true),
            Err(CHANGED.to_string())
        );
    }
}
