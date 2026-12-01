//! One tokio runtime shared by every SSH connection in the process.

use super::error::SshError;
use std::future::Future;
use std::sync::{Mutex, OnceLock};
use tokio::runtime::{Builder, Handle, Runtime};

static RUNTIME: OnceLock<Runtime> = OnceLock::new();
static INIT: Mutex<()> = Mutex::new(());

/// The shared runtime, created on first use (two to four worker threads).
pub fn runtime() -> Result<&'static Runtime, SshError> {
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt);
    }
    let _guard = INIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt);
    }
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    let rt = Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(32)
        .thread_keep_alive(std::time::Duration::from_secs(10))
        .thread_name("nekoterm-ssh")
        .enable_all()
        .build()
        .map_err(|e| SshError::Io(format!("could not start the SSH runtime: {e}")))?;
    // Only this function sets it and it holds INIT, so the set cannot lose a race.
    let _ = RUNTIME.set(rt);
    RUNTIME
        .get()
        .ok_or_else(|| SshError::Io("SSH runtime missing after init".into()))
}

/// A handle for spawning onto the shared runtime.
pub fn handle() -> Result<Handle, SshError> {
    Ok(runtime()?.handle().clone())
}

/// Spawn a future on the shared runtime.
pub fn spawn<F>(fut: F) -> Result<tokio::task::JoinHandle<F::Output>, SshError>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    Ok(runtime()?.spawn(fut))
}
