//! Update check and verified download (feature `update`). UI-free.
//!
//! Two rules everything here follows (the full text is in the crate README, "Updates"):
//!
//! 1. **Nothing is installed or run that the built-in key did not sign for exactly this file name
//!    and exactly this version.** Not HTTPS, not a checksum, not anything the server says takes
//!    the place of the signature ([`verify`]).
//! 2. **Nothing is downloaded until the user clicks**, and the check sends nothing about the user:
//!    one `GET` with a `User-Agent: NekoTerm/<version>` header ([`check`]).
//!
//! The pieces: [`version`] (strict `vX.Y.Z` or `vX.Y.Z-rc.N`), [`release`] (strict JSON, asset choice by exact
//! name), [`http`] (https only, host list, bounded redirects and bodies), [`verify`] (minisign and
//! the trusted comment), [`download`] (bounded, cancellable, verified before it gets its name) and
//! [`platform`] (what differs per OS: how the file is opened, whether and how the installer runs).

mod background;
mod check;
mod config;
mod download;
mod error;
mod http;
pub mod platform;
mod release;
pub mod text;
mod verify;
mod version;

pub use background::{MAX_BACKGROUND_BYTES, background_asset_name, download_background};
#[cfg(feature = "update-test-hooks")]
pub use check::check_with_timeout;
pub use check::{Channel, CheckOutcome, NoUpdate, check, check_on};
pub use config::Config;
#[cfg(feature = "update-test-hooks")]
pub use download::download_and_verify_hooked;
pub use download::{
    Progress, VerifiedFile, clean_updates_dir, download_and_verify, prepare_updates_dir,
};
pub use error::UpdateError;
pub use release::{Arch, Installer, Offer, Os, Target};
pub use verify::{expected_trusted_comment, verify_reader};
pub use version::Version;

/// The repository releases are published in (owner decision, 2026-11-27).
pub const REPO: &str = "nekoguntai-castle/nekoterm";
/// The page people are sent to on platforms with no installer. Fixed: never a URL from the server.
pub const RELEASES_PAGE_URL: &str = "https://github.com/nekoguntai-castle/nekoterm/releases";
/// The project's minisign public key (Ed25519), key id EA8BA53E8E3CAB99. The private key is a CI
/// secret. This constant is the only key a normal build trusts.
pub const PUBLIC_KEY: &str = "RWSZqzyOPqWL6jIWkeehARYgs9tILzDRBo41KKANQ7gKVuxwb78s3LxY";

/// Biggest single-release document read (the `releases/latest` API answer), in bytes.
pub const MAX_API_BYTES: u64 = 1024 * 1024;
/// Biggest release-list document read (the `releases?per_page=10` API answer), in bytes.
/// Recent releases carry many assets, so a list of releases can exceed 1 MiB.
pub const MAX_API_LIST_BYTES: u64 = 4 * 1024 * 1024;
/// Biggest installer downloaded, in bytes (declared size and actual bytes).
pub const MAX_DOWNLOAD_BYTES: u64 = 400 * 1024 * 1024;
/// Biggest signature file read, in bytes.
pub const MAX_SIGNATURE_BYTES: u64 = 4 * 1024;
/// Redirects followed per request, at most.
pub const MAX_REDIRECTS: u32 = 5;
/// Longest the lookup takes, connect included.
pub const CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Longest wait for a connection (every hop).
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Longest a download takes in all, the signature and every redirect hop included. Cancel is looked
/// at between reads, so it takes effect within one read: at most [`READ_TIMEOUT`] on a stalled
/// connection.
pub const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// Longest a read waits for the next bytes during a download.
pub const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Is this build one with the test overrides? Release builds are not. The app says so in
/// `--version` and in its log when it is.
pub const TEST_HOOKS: bool = cfg!(feature = "update-test-hooks");
