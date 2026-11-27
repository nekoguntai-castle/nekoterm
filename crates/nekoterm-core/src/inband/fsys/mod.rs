//! The operating-system seam of the filesystem sink: a rename that never replaces, and the
//! identity of an open file. One backend module per platform; everything else is portable.
//!
//! `rename_noreplace(from, to)` fails with `ErrorKind::AlreadyExists` when `to` exists, with
//! `ErrorKind::Unsupported` when the platform or the filesystem cannot do it atomically (the
//! caller then fails the file: it never falls back to a replacing rename), and otherwise moves
//! the file.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(super) use linux::rename_noreplace;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(super) use macos::rename_noreplace;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::{id_of_file, id_of_path, rename_noreplace};

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod other;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(super) use other::rename_noreplace;

#[cfg(unix)]
mod unix;
#[cfg(not(any(unix, windows)))]
pub(super) use other::{id_of_file, id_of_path};
#[cfg(unix)]
pub(super) use unix::{id_of_file, id_of_path};

/// Identifies one file on one filesystem: what the open handle saw when the file was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileId(pub u64, pub u128);
