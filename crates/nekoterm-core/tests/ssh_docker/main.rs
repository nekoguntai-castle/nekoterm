//! Consolidated SSH Docker fixture integration tests (without process-wide RSS/FD assertions).

#[cfg(feature = "ssh")]
#[macro_use]
#[path = "../common/mod.rs"]
mod common;

mod session_unified;
#[cfg(feature = "ssh")]
mod sftp;
#[cfg(feature = "ssh")]
mod ssh_auth;
#[cfg(feature = "ssh")]
mod ssh_network;
