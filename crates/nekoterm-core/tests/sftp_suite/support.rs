//! Helpers shared by the scripted-server SFTP test modules (each used to carry its own copy).
#![allow(dead_code)]

use super::common::scripted_sftp::*;
use nekoterm_core::ssh::sftp::*;
use std::path::Path;
use std::time::Duration;

/// Transfer options with Unix name rules (so tests behave the same on every host) and fast progress.
pub fn opts() -> TransferOptions {
    TransferOptions {
        name_rules: LocalNameRules::UNIX,
        progress_interval: Duration::from_millis(10),
        ..TransferOptions::default()
    }
}

/// `n` bytes of a deterministic pattern that depends on `seed`.
pub fn pat(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| {
            (i as u8)
                .wrapping_mul(31)
                .wrapping_add(seed)
                .wrapping_add((i >> 8) as u8)
        })
        .collect()
}

/// Default hooks that only collect the temporary files the engine creates.
pub fn hooks(temps: &TempFiles) -> TransferHooks {
    TransferHooks {
        temps: temps.clone(),
        ..TransferHooks::default()
    }
}

/// A server that supports `posix-rename`.
pub fn posix() -> ServerCfg {
    ServerCfg {
        posix_rename: true,
        ..ServerCfg::default()
    }
}

/// Sorted names in a local directory (empty when it cannot be read).
pub fn ls(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d)
        .map(|r| {
            r.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// A queue job at priority 0.
pub fn job(source: Location, destination: Location, options: TransferOptions) -> TransferSpec {
    TransferSpec {
        source,
        destination,
        options,
        priority: 0,
    }
}

/// `run_transfer` with a fresh control token and no progress callback.
pub async fn xfer(
    src: &Place,
    dst: &Place,
    options: TransferOptions,
) -> Result<TransferResult, SftpError> {
    run_transfer(src, dst, options, ControlToken::new(), |_| {}).await
}
