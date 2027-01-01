//! Running one undo from the flight recorder against the server: each check is made again here,
//! as late as the protocol allows.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nekoterm_core::ssh::sftp::{
    FileType, RemotePath, SftpClient, SftpError, write_file_atomic_checked,
};

use super::inline_edit::{read_remote_inline_file, sha256_bytes};
use crate::flight_recorder::UndoHook;

pub(crate) const STOPPED: &str = "The undo was stopped: Watch only or Prod-Lock turned on.";
pub(crate) const CHANGED: &str =
    "The file changed on the server after the edit. Nothing was written.";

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
    let failed = |e: SftpError| {
        if matches!(e, SftpError::Cancelled) {
            STOPPED.to_string()
        } else {
            format!("Could not undo: {}", super::board::plain_error(&e))
        }
    };
    match hook {
        UndoHook::Rename { from, to } => {
            if client.try_lstat(&to).await.map_err(failed)?.is_none() {
                return Err("The renamed item is not there any more.".into());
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
                move || stop_check(&check_stop),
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
        let hook = || UndoHook::Rename {
            from: rp(&old),
            to: rp(&new),
        };
        // The renamed item is gone.
        assert!(run_undo(c.clone(), hook(), go()).await.is_err());
        // The old name is taken: neither file is touched.
        std::fs::write(&new, "renamed").unwrap();
        std::fs::write(&old, "another").unwrap();
        assert!(run_undo(c.clone(), hook(), go()).await.is_err());
        assert_eq!(
            (read(&old), read(&new)),
            ("another".into(), "renamed".into())
        );
        std::fs::remove_file(&old).unwrap();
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
}
