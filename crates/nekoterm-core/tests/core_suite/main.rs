//! Consolidated non-Docker core PTY, serial, telnet, shell and session log tests.

#[cfg(any(feature = "telnet", all(feature = "serial", target_os = "linux")))]
#[path = "../stream_common/mod.rs"]
mod stream_common;

#[cfg(unix)]
mod pty;
mod pwsh_snippet;
#[cfg(all(feature = "serial", target_os = "linux"))]
mod serial_pty;
mod session_log;
mod session_log_files;
#[cfg(windows)]
mod session_log_held;
mod session_log_review;
#[cfg(feature = "telnet")]
mod telnet_session;
