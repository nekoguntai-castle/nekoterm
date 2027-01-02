//! nekoterm-core: UI-agnostic local PTY sessions.
//!
//! [`Session::spawn`] starts a shell on a PTY and returns the session plus a
//! bounded channel of [`Event`]s (output bytes, then one final `Exit` event with the lifecycle [`State`]). Input is
//! written with [`Session::try_write`] / [`Session::write_blocking`] (or the
//! `input_tx` sender directly) and the window size is changed with
//! [`Session::resize`]. The library has no UI or network dependencies.

#[cfg(feature = "ai")]
pub mod ai;
pub mod containers;
#[cfg(feature = "ext-secrets")]
pub mod ext_secrets;
#[cfg(feature = "discovery")]
pub mod host_discovery;
#[cfg(feature = "inband")]
pub mod inband;
pub mod log;
#[cfg(feature = "mcp")]
pub mod mcp;
#[cfg(feature = "mcp-http")]
pub mod mcp_http;
pub mod platform;
mod pty;
pub use pty::{CwdFallback, DirCheck, answer_within, is_dir_bounded, stuck_checks_full};
#[cfg(feature = "remote-desktop")]
pub mod remote_desktop;
#[cfg(feature = "resilient")]
pub mod resilient;
#[cfg(feature = "serial")]
pub mod serial;
pub mod shell;
pub mod shell_integration;
mod spec;
#[cfg(feature = "ssh")]
pub mod ssh;
pub mod stream;
#[cfg(feature = "telnet")]
pub mod telnet;
pub mod terminal;
pub mod tmux_cc;
#[cfg(any(feature = "discovery", feature = "ext-secrets"))]
mod tool_io;
#[cfg(feature = "update")]
pub mod update;
pub mod utf8;
#[cfg(windows)]
mod winjob;

pub use pty::{CLOSE_GRACE, Event, Session, SpawnOptions, State};
#[cfg(windows)]
pub use pty::{ConptySource, conpty_source};
pub use spec::{
    AI_API_KEY_ENV, SpawnSpec, default_shell, scrub_terminal_env, scrub_terminal_env_with,
};

/// Reduced stack size (256 KiB) for simple, non-recursive I/O worker threads.
pub const IO_THREAD_STACK: usize = 256 * 1024;

/// Shared TLS crypto provider for `ureq` and `tokio-rustls`.
///
/// `rustls` 0.23.48 deprecated the `ring` provider in favour of `aws-lc-rs` (for post-quantum
/// key exchange), but `aws-lc-sys` needs CMake/Go tooling absent from the Windows cross-check
/// CI image. Keeping a single seam makes a future switch to `aws-lc-rs` a one-line change.
#[cfg(any(
    feature = "ai",
    feature = "discovery",
    feature = "ext-secrets",
    feature = "mcp-http",
    feature = "remote-desktop",
    feature = "update"
))]
pub(crate) fn tls_crypto_provider() -> rustls::crypto::CryptoProvider {
    #[allow(deprecated)]
    {
        rustls::crypto::ring::default_provider()
    }
}
