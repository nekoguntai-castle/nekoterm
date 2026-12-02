//! Names and bookkeeping of partial files.
//!
//! # The temporary name
//!
//! A file is written to `.{name}.{id}.nekopart` next to its final name, `id` being 16 hex digits
//! of a SHA-1 over the final name, the source's path, size and modification time, the
//! server's identity (see [`SftpClient::identity`](super::SftpClient::identity): the address, and
//! for a client opened on an SSH connection the host key's fingerprint) and, when the caller
//! supplies one, a secret key ([`TransferOptions::resume_key`](super::TransferOptions::resume_key)).
//! Consequences:
//!
//! * the name cannot be produced by a server by accident and does not collide with a user's
//!   `name.nekopart` (that name is never touched);
//! * it starts with a dot and ends in [`PARTIAL_SUFFIX`](super::PARTIAL_SUFFIX), so listings
//!   hide it and tools can recognise it ([`is_partial_name`], [`find_orphans`]);
//! * it is the same on every attempt, also after a restart of the program, so an interrupted
//!   transfer finds its partial file again;
//! * a partial file of a *different* source (another server, another size, another mtime) has
//!   another name and is never continued; it is left alone;
//! * without a `resume_key` another local user who can write to the directory can predict the
//!   name. A resumed temporary file is therefore opened without following links and refused
//!   unless it is a regular file with one link owned by us; the GUI layer should still keep a
//!   random key per installation and pass it in the options.
//!
//! Inside one directory the walker reserves every temporary name in the same case folded
//! `NameSet` as the final names, so `x` and `x.nekopart`, or a name a server chose to look like
//! a temporary, can never be the same file.
//!
//! # The ledger
//!
//! [`TempFiles`] is what one transfer remembers across its attempts (pause and resume, retry
//! after a lost connection, [`requeue`](super::TransferQueue::requeue)) and what its clean-up
//! after a cancel is allowed to touch. It is a small state machine **keyed by destination**: the
//! destination the transfer was asked for (directory plus requested name). Every destination is
//! in exactly one of these states:
//!
//! ```text
//!             begin_temp                 finish (published)
//!   Absent --------------> Temp ------------------------------------> Finished
//!     |                      |  discard / clean-up                        |
//!     |  keep                v                                            |
//!     +-----------------> Kept        (Finished, Kept --forget_done--> Absent: the destination
//!                                      no longer looks like we left it)
//! ```
//!
//! Every transfer writes a hidden temporary file beside the destination and publishes it by
//! rename. There is no other way a file gets written: the destination is never opened, truncated
//! or appended to, so the user's file is untouched until the new one is complete, and there is no
//! window in which it is half replaced. A directory or server that refuses the temporary name
//! fails that file ([`SftpError::AtomicUnavailable`](super::SftpError::AtomicUnavailable)).
//!
//! Everything the ledger *believes* about a file is a recorded fact that is checked again when
//! it is used:
//!
//! * **"this temporary file is ours"** (to continue it, to remove it): the file was created by this
//!   transfer (`create-new`, so it did not exist before) and what identifies it is recorded from
//!   the open handle (local: device and inode). It is continued only while the ledger still has
//!   the entry, the file still has that identity and its tail equals the source's; it is removed
//!   only while it still has that identity. A remote file has no identity in SFTP v3: the name
//!   (a hash of source and destination, see above), the entry and the tail check stand for it;
//! * **"this answer still applies"** ([`Decision`]): the answer is recorded with a [`Stamp`] of
//!   what it was about (kind, size, modification time, identity of the destination at that
//!   time) and, for "keep both", the name that was chosen. It is used again only while the
//!   destination still matches the stamp and the chosen name is still free; otherwise the
//!   question is asked again (or another name is picked);
//! * **"this file was copied / kept"** (`Finished`, `Kept`): the name actually written and a
//!   stamp of that file (size, modification time as the file system or the server reports it,
//!   identity). Honoured only while that file, at that name, still has the stamp. This is all a
//!   paused-and-resumed or retried tree remembers about files it is done with, and it is what
//!   keeps "keep both" from copying a file twice. Without it the resumed tree would have to
//!   decide again about every finished file (Overwrite: copy again; Rename: `x (1)`, `x (2)`;
//!   Ask: ask again).
//!
//! The states:
//!
//! * **Absent**: nothing is known. A file at the destination is the user's.
//! * **Temp** `{temp, final, decided, publishing}`: a hidden partial file of ours is (or may be)
//!   at `temp`; when complete it is published as `final` (the requested name, or the name a
//!   "keep both" answer chose). `decided` is the answer given, `publishing` what the file will
//!   look like under `final` once the rename that publishes it has run.
//! * **Finished** `{name, stamp}` and **Kept** `{about}`: see above. A user's *skip* of one file
//!   is `Kept` with no stamp.
//!
//! How a file reaches its final name:
//!
//! * a new name is published with the operating system's *no-replace* rename
//!   (`renameat2(RENAME_NOREPLACE)`, `renameatx_np(RENAME_EXCL)`, link-then-unlink; remote: a
//!   plain `SSH_FXP_RENAME`, which fails if the target exists). "Exists" at that moment means
//!   somebody put a file there since we looked: it is a **new conflict**, decided again;
//! * an existing file is replaced only when the answer was about *that* file: Linux swaps the
//!   two names (`RENAME_EXCHANGE`) and looks at what was displaced, giving it back if it is not
//!   the file decided about; remote, `posix-rename` after a fresh `lstat` of the target. A
//!   server without `posix-rename` cannot replace a file atomically, so replacing one there is
//!   refused (`SftpError::ReplaceUnavailable`) before anything is written: the file is never
//!   removed or moved aside first. The user's file is never removed before the new one is in place.
//!
//! Invariants (each has a unit test below, and the randomised queue test checks them from
//! outside):
//!
//! 1. One entry per destination. A destination in `Finished` or `Kept` is never removed by a
//!    clean-up, and a clean-up changes no entry but `Temp`.
//! 2. Ownership is a recorded fact, re-checked at use. A clean-up removes only the `temp` of a
//!    `Temp` entry, and only while it is still the file we made.
//! 3. A conflict answer is a recorded fact about a file. It is reused only while the
//!    destination still matches what it was about (existence, kind, size, modification time,
//!    identity) and a chosen "keep both" name is still free.
//! 4. A rename that publishes a file never replaces a file that was not there, or was
//!    different, when the decision was made. "Exists" at that moment is a new conflict.
//! 5. `Finished` and `Kept` record the name that was written and a stamp of the file, and are
//!    honoured only while that file has the stamp (a file replaced by another of the same size
//!    is another file).
//! 6. An entry is created *before* its file exists (a clean-up that races the creation finds
//!    nothing to remove, which is fine; a file with no entry is never left behind). A partial
//!    file whose entry is replaced by one for another file is removed too, not forgotten.
//! 7. `Finished` is entered only after the file was published and replaces any `Temp` of that
//!    destination.
//! 8. After [`TempFiles::remove_all`] no destination is in `Temp`, and the clean-up
//!    has waited for the transfer's own in-flight local file operations (they are counted, not
//!    guessed at with a sleep); when the bound ran out first, [`CleanupReport::may_leave_file`]
//!    says so.
//! 9. The ledger also carries what must not be per attempt: the cumulative report of a tree
//!    and the "apply to all" conflict answer.
//!
//! The ledger cannot be persisted; after a crash partial files can only be found by their
//! names: [`find_orphans`] lists them (and never deletes).

use super::client::SftpClient;
use super::error::SftpError;
use super::localfs::Inflight;
use super::transfer::{ConflictAction, Dest, Info, Place};
use super::tree::TreeReport;
use super::wire::FileType;
use crate::ssh::Untrusted;
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Suffix of the temporary name a file is written under before it is renamed into place.
pub const PARTIAL_SUFFIX: &str = ".nekopart";

/// Persisted checkpoint for resuming a single-file SFTP transfer across app restarts.
///
/// Supplying this in [`TransferOptions::resume_checkpoint`](super::TransferOptions::resume_checkpoint)
/// does not bypass any ownership check: `transfer_pass` still verifies that `partial_name`
/// matches `identity(...)` (including the profile's durable `resume_key`), that the file is a
/// regular non-symlink owned by us, that `local_id` matches the local file identity (when local),
/// that the file size does not exceed `acked` or the source size, and that the tail bytes match
/// the source before continuing. Any mismatch leaves the existing file untouched and falls back
/// to a fresh temporary file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeCheckpoint {
    /// Exact temporary filename (`.name.<16-hex>[-N].nekopart`).
    pub partial_name: Vec<u8>,
    /// Contiguous acknowledged bytes written before interruption.
    pub acked: u64,
    /// Local file identity (`(dev, ino)` on Unix; `(volume_serial, file_id)` on Windows) recorded
    /// when the partial file was created; `None` for remote destinations.
    pub local_id: Option<(u64, u64)>,
}

const MAX_LIST: usize = 100;

/// Is `name` exactly one of our temporary names: `.NAME.<16 lower-case hex digits>[-N].nekopart`
/// with `NAME` not empty? A user's `.foo.nekopart` is not.
pub fn is_partial_name(name: &[u8]) -> bool {
    let Some(rest) = name.strip_prefix(b".") else {
        return false;
    };
    let Some(rest) = rest.strip_suffix(PARTIAL_SUFFIX.as_bytes()) else {
        return false;
    };
    //  is `NAME.<16 hex>` or `NAME.<16 hex>-<digits>`.
    let rest = match rest.iter().rposition(|b| *b == b'-') {
        Some(i) if i + 1 == rest.len() => return false,
        Some(i) if rest[i + 1..].iter().all(u8::is_ascii_digit) => &rest[..i],
        _ => rest,
    };
    if rest.len() < 18 {
        return false;
    }
    let (stem, id) = rest.split_at(rest.len() - 17);
    id[0] == b'.'
        && id[1..]
            .iter()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && !stem.is_empty()
}

/// A partial file found by [`find_orphans`].
#[derive(Debug, Clone, PartialEq)]
pub struct Orphan {
    /// The name, safe to show.
    pub name: Untrusted,
    /// The directory it was found in (as shown, for a list that spans several).
    pub directory: Untrusted,
    pub size: Option<u64>,
    pub mtime: Option<u32>,
    /// The exact name bytes, to act on it.
    pub raw_name: Vec<u8>,
}

/// List the leftover partial files of crashed or abandoned transfers in one directory (a local
/// directory, or a directory on an SFTP session). Only the exact form of our names is listed
/// ([`is_partial_name`]); nothing is deleted or touched. Whether one may be continued depends
/// on the transfer that made it (its name carries the source's identity), so the safe use is
/// to show the list and let the user delete.
pub async fn find_orphans(dir: &Place) -> Result<Vec<Orphan>, SftpError> {
    find_orphans_in_tree(dir, 0).await
}

/// [`find_orphans`] that also descends `max_depth` levels of subdirectories (never through
/// links; at most 100 000 entries are looked at).
pub async fn find_orphans_in_tree(dir: &Place, max_depth: usize) -> Result<Vec<Orphan>, SftpError> {
    let mut out = Vec::new();
    let mut budget = 100_000usize;
    let mut todo: Vec<(Place, usize)> = vec![(dir.clone(), 0)];
    while let Some((d, depth)) = todo.pop() {
        let d = if let Place::LocalIn(c) = &d {
            Place::Local(c.path())
        } else {
            d
        };
        match &d {
            Place::Local(p) => {
                let pp = p.clone();
                let rows = super::localfs::blocking(move || {
                    let mut rows = Vec::new();
                    for e in std::fs::read_dir(&pp)? {
                        let Ok(e) = e else { continue };
                        let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                            continue;
                        };
                        rows.push((
                            super::localfs::name_bytes(&e.file_name()),
                            Info::from_meta(&m),
                        ));
                        if rows.len() >= 100_000 {
                            break;
                        }
                    }
                    Ok(rows)
                })
                .await
                .map_err(|e| SftpError::local("list", p, &e))?;
                for (name, info) in rows {
                    budget = budget.saturating_sub(1);
                    if info.kind == FileType::Dir && depth < max_depth && budget > 0 {
                        todo.push((
                            Place::Local(p.join(super::localfs::os_name(&name))),
                            depth + 1,
                        ));
                    } else if info.kind == FileType::File && is_partial_name(&name) {
                        out.push(Orphan {
                            name: Untrusted::line(&String::from_utf8_lossy(&name), 300),
                            directory: d.display(),
                            size: info.size,
                            mtime: info.mtime,
                            raw_name: name,
                        });
                    }
                }
            }
            Place::LocalIn(_) => {}
            Place::Remote(c, p) => {
                let entries = c.list_dir(p.clone()).await?;
                for e in entries {
                    budget = budget.saturating_sub(1);
                    let info = Info::from_attrs(&e.attrs);
                    let name = e.name.as_bytes().to_vec();
                    if info.kind == FileType::Dir && depth < max_depth && budget > 0 {
                        todo.push((Place::Remote(c.clone(), p.join(&name)), depth + 1));
                    } else if info.kind != FileType::Dir
                        && info.kind != FileType::Symlink
                        && is_partial_name(&name)
                    {
                        out.push(Orphan {
                            name: Untrusted::line(&String::from_utf8_lossy(&name), 300),
                            directory: d.display(),
                            size: info.size,
                            mtime: info.mtime,
                            raw_name: name,
                        });
                    }
                }
            }
        }
        if budget == 0 {
            break;
        }
    }
    out.sort_by(|a, b| {
        (a.directory.to_string(), &a.raw_name).cmp(&(b.directory.to_string(), &b.raw_name))
    });
    Ok(out)
}

/// Everything that makes a source "the same" for resuming. `key` is the caller's secret (may be
/// empty): it makes the name unpredictable to others.
pub(crate) fn identity(
    dest_name: &[u8],
    src_path: &[u8],
    size: Option<u64>,
    mtime: Option<u32>,
    server: &str,
    key: &[u8],
) -> String {
    let mut h = Sha1::new();
    for part in [dest_name, src_path, server.as_bytes()] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part);
    }
    h.update(size.map_or([0xff; 9], |s| {
        let mut b = [0u8; 9];
        b[1..].copy_from_slice(&s.to_be_bytes());
        b
    }));
    h.update(mtime.map_or([0xff; 5], |m| {
        let mut b = [0u8; 5];
        b[1..].copy_from_slice(&m.to_be_bytes());
        b
    }));
    // Absent for an empty key, so the names of callers without one do not change.
    if !key.is_empty() {
        h.update(b"key");
        h.update((key.len() as u64).to_be_bytes());
        h.update(key);
    }
    let d = h.finalize();
    d.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The temporary name for `final_name`. `bump` (0 normally) is added when the name collided
/// with something else listed in the directory.
pub(crate) fn temp_name(final_name: &[u8], id: &str, bump: u32) -> Vec<u8> {
    let tail = if bump == 0 {
        format!(".{id}{PARTIAL_SUFFIX}")
    } else {
        format!(".{id}-{bump}{PARTIAL_SUFFIX}")
    };
    let budget = 255usize.saturating_sub(1 + tail.len());
    let mut stem = final_name;
    if stem.len() > budget {
        let mut cut = budget;
        if std::str::from_utf8(final_name).is_ok() {
            while cut > 0 && std::str::from_utf8(&final_name[..cut]).is_err() {
                cut -= 1;
            }
        }
        stem = &final_name[..cut];
    }
    let mut v = Vec::with_capacity(1 + stem.len() + tail.len());
    v.push(b'.');
    v.extend_from_slice(stem);
    v.extend_from_slice(tail.as_bytes());
    v
}

/// True when `partial_name` is an exact temporary filename produced by [`temp_name`] for
/// `(final_name, ident, bump)` with `bump <= max_bump`.
pub(crate) fn partial_matches_identity(
    partial_name: &[u8],
    final_name: &[u8],
    ident: &str,
    max_bump: u32,
) -> bool {
    if !is_partial_name(partial_name) {
        return false;
    }
    let Some(stem_and_id) = partial_name.strip_suffix(PARTIAL_SUFFIX.as_bytes()) else {
        return false;
    };
    let bump = match stem_and_id.iter().rposition(|b| *b == b'-') {
        Some(i)
            if i + 1 < stem_and_id.len() && stem_and_id[i + 1..].iter().all(u8::is_ascii_digit) =>
        {
            let Ok(s) = std::str::from_utf8(&stem_and_id[i + 1..]) else {
                return false;
            };
            match s.parse::<u32>() {
                Ok(n) if n >= 1 && n <= max_bump => n,
                _ => return false,
            }
        }
        _ => 0,
    };
    partial_name == temp_name(final_name, ident, bump)
}

/// What a file looked like at the moment something was decided or recorded about it. Compared
/// again at use: a file that no longer matches is another file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub kind: FileType,
    pub size: Option<u64>,
    pub mtime: Option<u32>,
    /// Device and inode where the file system has them (local files).
    pub id: Option<(u64, u64)>,
    /// The part of the modification time below one second (local files).
    pub nanos: Option<u32>,
}

impl Stamp {
    pub(crate) fn of(i: &Info) -> Stamp {
        Stamp {
            kind: i.kind,
            size: i.size,
            mtime: i.mtime,
            id: i.id,
            nanos: i.nanos,
        }
    }
    pub(crate) fn matches(&self, i: &Info) -> bool {
        self.kind == i.kind
            && self.size == i.size
            && self.mtime == i.mtime
            && self.nanos == i.nanos
            && (self.id.is_none() || i.id.is_none() || self.id == i.id)
    }
}

/// Does `now` (what is there) match `stamp` (what the decision was about)? "Nothing" matches only nothing.
pub(crate) fn stamp_matches(stamp: &Option<Stamp>, now: Option<&Info>) -> bool {
    match (stamp, now) {
        (None, None) => true,
        (Some(s), Some(i)) => s.matches(i),
        _ => false,
    }
}

/// A conflict answer and what it was about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Decision {
    pub action: ConflictAction,
    /// The destination (at the requested name) when the question was answered; `None`: nothing was there.
    pub about: Option<Stamp>,
    /// "Keep both": the name that was chosen.
    pub chosen: Option<Vec<u8>>,
}

/// The state of one destination (see the module notes).
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)] // a handful per transfer, cloned rarely: not worth a box
pub(crate) enum FileState {
    /// `id`: device and inode of the temporary file once it is created (local files).
    Temp {
        ident: String,
        temp: Dest,
        final_: Dest,
        decided: Option<Decision>,
        id: Option<(u64, u64)>,
        publishing: Option<Stamp>,
        /// The contiguous end of what was acknowledged as written to the temporary file: every byte
        /// below it was written and confirmed, whatever the size of the file says (pipelined writes
        /// leave holes above it after a failed write or a lost connection). A resume starts at the
        /// smaller of this and the file's size, and only because the ledger has this record.
        acked: u64,
        /// Live contiguous acknowledged byte offset updated atomically while `pump` is running
        /// so periodic ledger checkpoints reflect real progress even before pause/stop.
        live_acked: Arc<AtomicU64>,
        /// The largest size this engine itself writes to the name (the source's size, or the limit for a
        /// source of unknown size). A **remote** file is removed only while it is no larger than this: a
        /// larger file at the name is somebody else's. Unknown: nothing is removed.
        bound: Option<u64>,
    },
    /// Not stored: what a clean-up found out about a `Temp` entry whose file had been published
    /// (it is entered as finished by [`TempFiles::adopt`]).
    Finished {
        ident: String,
        name: Vec<u8>,
        stamp: Stamp,
    },
}

// ---- finished and kept files, compactly -------------------------------------------------------
//
// A tree remembers every file it is done with for its whole run (a resumed tree must not copy them
// again, and "keep both" must not make `x (1)`, `x (2)`). A million of them as `FileState` values
// took 816 bytes each (measured: `ledger_memory_for_a_million_finished_files`), so `Finished` and
// `Kept` are stored packed: the destination's 64-bit hash, the identity's 64 bits, and the stamp in
// 40 bytes; the written name only when it differs from the requested one. The hash is a
// lookup key, never trusted alone: an entry is honoured only while its identity (a SHA-1 over name,
// source, size, time, server) and the file's own stamp match what is there.

const P_SIZE: u16 = 1;
const P_MTIME: u16 = 2;
const P_NANOS: u16 = 4;
const P_ID: u16 = 8;
const P_STAMP: u16 = 16;
const P_KEPT: u16 = 32;
const P_NAMED: u16 = 64;

#[derive(Clone, Copy)]
struct Done {
    ident: u64,
    size: u64,
    dev: u64,
    ino: u64,
    mtime: u32,
    nanos: u32,
    /// `P_*` bits, and the stamp's file type in bits 8 and up.
    flags: u16,
}

fn kind_code(k: FileType) -> u16 {
    match k {
        FileType::File => 0,
        FileType::Dir => 1,
        FileType::Symlink => 2,
        FileType::Other => 3,
        FileType::Unknown => 4,
    }
}

fn kind_of(c: u16) -> FileType {
    match c {
        0 => FileType::File,
        1 => FileType::Dir,
        2 => FileType::Symlink,
        3 => FileType::Other,
        _ => FileType::Unknown,
    }
}

fn hash64(b: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    h.write(b);
    h.finish()
}

/// The identity string as 64 bits (it is 16 hex digits; anything else is hashed).
fn ident64(i: &str) -> u64 {
    if i.len() == 16
        && let Ok(v) = u64::from_str_radix(i, 16)
    {
        return v;
    }
    hash64(i.as_bytes())
}

impl Done {
    fn pack(ident: &str, stamp: Option<&Stamp>, kept: bool, named: bool) -> Done {
        let mut d = Done {
            ident: ident64(ident),
            size: 0,
            dev: 0,
            ino: 0,
            mtime: 0,
            nanos: 0,
            flags: 0,
        };
        if kept {
            d.flags |= P_KEPT;
        }
        if named {
            d.flags |= P_NAMED;
        }
        if let Some(s) = stamp {
            d.flags |= P_STAMP | (kind_code(s.kind) << 8);
            if let Some(v) = s.size {
                d.size = v;
                d.flags |= P_SIZE;
            }
            if let Some(v) = s.mtime {
                d.mtime = v;
                d.flags |= P_MTIME;
            }
            if let Some(v) = s.nanos {
                d.nanos = v;
                d.flags |= P_NANOS;
            }
            if let Some((a, b)) = s.id {
                (d.dev, d.ino) = (a, b);
                d.flags |= P_ID;
            }
        }
        d
    }

    fn stamp(&self) -> Option<Stamp> {
        (self.flags & P_STAMP != 0).then(|| Stamp {
            kind: kind_of(self.flags >> 8),
            size: (self.flags & P_SIZE != 0).then_some(self.size),
            mtime: (self.flags & P_MTIME != 0).then_some(self.mtime),
            id: (self.flags & P_ID != 0).then_some((self.dev, self.ino)),
            nanos: (self.flags & P_NANOS != 0).then_some(self.nanos),
        })
    }
}

/// What a finished or kept entry says.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Recorded {
    Nothing,
    /// Copied: the name written and the file's stamp.
    Finished {
        name: Vec<u8>,
        stamp: Stamp,
    },
    /// Kept: what the existing file looked like (`None`: the user skipped the file).
    Kept {
        about: Option<Stamp>,
    },
}

/// Is `info` still the temporary file we made (a regular file, and the same inode where both are known)?
pub(crate) fn is_ours(id: Option<(u64, u64)>, info: &Info) -> bool {
    info.kind == FileType::File && (id.is_none() || info.id.is_none() || id == info.id)
}

/// Is `info` the temporary file this ledger made at `target`? A remote file has no identity to compare
/// (the entry, the name and the checks of the transfer stand for it); a **local** file is ours only with a
/// recorded identity that matches, never when none was recorded (the entry was made, the file not yet
/// opened, or the open failed: whatever is at the name then is somebody else's).
pub(crate) fn owned(target: &Dest, id: Option<(u64, u64)>, info: &Info) -> bool {
    match target {
        Dest::Remote(..) => is_ours(id, info),
        Dest::Local { .. } => {
            info.kind == FileType::File
                && match (id, info.id) {
                    (Some(a), Some(b)) => a == b,
                    (None, Some(_)) => false,
                    // (A platform that gives no identity at all.)
                    (_, None) => true,
                }
        }
    }
}

/// The remote ownership rule, in one place: a remote file has no identity to compare, so it is the ledger's
/// only if (1) the ledger records the name and the name is not marked not ours, (2) it is a regular file, and (3)
/// its size is no larger than the largest size the engine itself writes to that name (`bound`; unknown, or a
/// size the server does not report: not ours). A file of that kind and of the same or a smaller size can still
/// be somebody else's; nothing over SFTP v3 can tell.
fn within_bound(target: &Dest, bound: Option<u64>, info: &Info) -> bool {
    match target {
        Dest::Local { .. } => true,
        Dest::Remote(..) => size_within(bound, info.size),
    }
}

/// A size is within the bound only when both are known and it is not larger.
fn size_within(bound: Option<u64>, size: Option<u64>) -> bool {
    matches!((size, bound), (Some(s), Some(b)) if s <= b)
}

/// What [`TempFiles::remove_all`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanupReport {
    /// Partial files removed.
    pub removed: usize,
    /// Already gone.
    pub missing: usize,
    /// Could not be removed (an error from the file system or the server).
    pub failed: usize,
    /// On a session that is closed: left where they are (findable with [`find_orphans`]).
    pub unreachable: usize,
    /// The time bound ran out before the rest could be done.
    pub timed_out: bool,
    /// File operations of the dropped transfer were still running when the bound ran out: one of
    /// them may still create a file the clean-up did not see.
    pub may_leave_file: bool,
    /// Names where a file of somebody else sits since a failed exchange put it there (our temporary
    /// name, no longer ours): never removed, never used again; the user may want to look at them.
    pub foreign: usize,
}

/// What the carried report keeps between attempts.
#[derive(Clone, Default)]
struct Carry {
    files_completed: u64,
    files_skipped: u64,
    bytes: u64,
    dirs_created: u64,
    links_created: u64,
    walk_skipped: u64,
    failures: Vec<(Untrusted, SftpError)>,
    failed: HashSet<String>,
    failures_total: u64,
    renamed: Vec<(Untrusted, String)>,
    warnings: Vec<Untrusted>,
}

#[derive(Clone, Default)]
struct Inner {
    /// Destinations with a temporary file of ours (`FileState::Temp` only).
    files: HashMap<Vec<u8>, FileState>,
    /// Destinations finished or kept, packed (see above), by the hash of the destination's key.
    done: HashMap<u64, Done>,
    /// The name written, for the finished entries where it is not the requested one ("keep both").
    done_names: HashMap<u64, Box<[u8]>>,
    /// Entries replaced by the entry of another file: their partial files are still ours to remove.
    superseded: Vec<FileState>,
    sticky: Option<ConflictAction>,
    carry: Carry,
    /// What a remote temporary file looked like (size, modification time) when a pause left it: the
    /// next open must find that, or it is not continued.
    remote_seen: HashMap<Vec<u8>, (u64, Option<u32>)>,
    /// Temporary names with somebody else's file at them (see [`CleanupReport::foreign`]).
    not_ours: HashSet<Vec<u8>>,
    /// Probe files (the rename probe, the case probe) that exist or may exist on a server: removed when the
    /// probe ends, and by the next probe or the clean-up when a lost connection ended it half way.
    probes: Vec<Dest>,
    /// See [`TempFiles::displaced_files`].
    displaced: Vec<(Untrusted, Untrusted)>,
}

/// What one transfer remembers across attempts (see the module notes). Cheap to clone; clones
/// share the ledger.
#[derive(Clone, Default)]
pub struct TempFiles {
    inner: Arc<Mutex<Inner>>,
    /// The blocking local work of the transfers that use this ledger.
    inflight: Arc<Inflight>,
    /// Something was put on the `superseded` list since the last sweep (so the common case needs no lock).
    dirty: Arc<std::sync::atomic::AtomicBool>,
}

impl TempFiles {
    /// Detached copy of this ledger for a requeued transfer entry so two queue entries never
    /// alias live `Mutex<Inner>` or `Inflight` state. When `keep_live` is `false` (the previous
    /// entry's cancel clean-up is actively removing its partial files), only the completed/kept
    /// file records are carried over.
    pub(crate) fn fork_ledger(&self, keep_live: bool) -> TempFiles {
        let g = self.lock();
        let inner = if keep_live {
            g.clone()
        } else {
            Inner {
                done: g.done.clone(),
                done_names: g.done_names.clone(),
                sticky: g.sticky,
                carry: g.carry.clone(),
                not_ours: g.not_ours.clone(),
                ..Inner::default()
            }
        };
        let has_superseded = !inner.superseded.is_empty();
        TempFiles {
            inner: Arc::new(Mutex::new(inner)),
            inflight: Arc::new(Inflight::default()),
            dirty: Arc::new(std::sync::atomic::AtomicBool::new(has_superseded)),
        }
    }
}

impl std::fmt::Debug for TempFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.lock();
        f.debug_struct("TempFiles")
            .field("destinations", &(g.files.len() + g.done.len()))
            .field("states", &g.files.values().collect::<Vec<_>>())
            .finish()
    }
}

fn key_of(dest: &Dest) -> Vec<u8> {
    dest.key_bytes()
}

fn hk(dest: &Dest) -> u64 {
    hash64(&dest.key_bytes())
}

impl Inner {
    fn drop_done(&mut self, h: u64) {
        if self.done.remove(&h).is_some() {
            self.done_names.remove(&h);
        }
    }

    fn recorded_of(&self, h: u64, dst: &Dest, ident: &str) -> Recorded {
        let Some(d) = self.done.get(&h) else {
            return Recorded::Nothing;
        };
        if d.ident != ident64(ident) {
            return Recorded::Nothing;
        }
        if d.flags & P_KEPT != 0 {
            return Recorded::Kept { about: d.stamp() };
        }
        let name = if d.flags & P_NAMED != 0 {
            self.done_names
                .get(&h)
                .map_or_else(|| dst.name_bytes(), |n| n.to_vec())
        } else {
            dst.name_bytes()
        };
        match d.stamp() {
            Some(stamp) => Recorded::Finished { name, stamp },
            None => Recorded::Nothing,
        }
    }
}

impl TempFiles {
    pub fn new() -> TempFiles {
        TempFiles::default()
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// The tracker of this transfer's blocking local work (see invariant 9).
    pub(crate) fn inflight(&self) -> &Arc<Inflight> {
        &self.inflight
    }

    /// Partial files the ledger would remove now: destinations in `Temp`, and what was superseded.
    pub fn live_count(&self) -> usize {
        let g = self.lock();
        g.files
            .values()
            .filter(|s| matches!(s, FileState::Temp { .. }))
            .count()
            + g.superseded.len()
    }

    // ---- the state machine ------------------------------------------------------------------

    #[cfg(all(test, unix))]
    pub(crate) fn state(&self, dst: &Dest) -> Option<FileState> {
        self.lock().files.get(&key_of(dst)).cloned()
    }

    /// Absent / anything -> Temp. Call *before* the temporary file is created. An entry of
    /// another file of ours that this replaces is kept as superseded (invariant 7).
    pub(crate) fn begin_temp(
        &self,
        dst: &Dest,
        ident: &str,
        temp: Dest,
        final_: Dest,
        decided: Option<Decision>,
    ) {
        let mut g = self.lock();
        let k = key_of(dst);
        g.drop_done(hk(dst));
        // (What identifies the file is recorded again once it is created, `set_id`. Until then the identity of
        // the same name's earlier file stays: a local file without a recorded identity is not ours, so whatever
        // else appears at the name while an open fails is never taken for it.)
        let (mut id, mut publishing, mut bound) = (None, None, None);
        match g.files.remove(&k) {
            Some(FileState::Temp {
                temp: old,
                publishing: p,
                id: old_id,
                bound: old_bound,
                ..
            }) if old.key_bytes() == temp.key_bytes() => {
                publishing = p;
                id = old_id;
                bound = old_bound;
            }
            Some(s @ FileState::Temp { .. }) => {
                g.superseded.push(s);
                self.dirty.store(true, Ordering::Relaxed);
            }
            _ => {}
        }
        g.files.insert(
            k,
            FileState::Temp {
                ident: ident.to_string(),
                temp,
                final_,
                decided,
                id,
                publishing,
                acked: 0,
                live_acked: Arc::new(AtomicU64::new(0)),
                bound,
            },
        );
    }

    /// The largest size the engine itself will write to the temporary file of `dst` (see `FileState::Temp::bound`).
    pub(crate) fn set_bound(&self, dst: &Dest, size: u64) {
        if let Some(FileState::Temp { bound, .. }) = self.lock().files.get_mut(&key_of(dst)) {
            *bound = Some(bound.map_or(size, |b| b.max(size)));
        }
    }

    /// The file at `name` is not what the engine wrote: the name is marked not ours (no removal path touches it
    /// again) and every record of it is dropped, the entry of `dst` and the superseded ones, so that nothing
    /// can later supersede or sweep it.
    pub(crate) fn disown_temp(&self, dst: &Dest, name: &Dest) {
        let mut g = self.lock();
        let n = name.key_bytes();
        g.not_ours.insert(n.clone());
        let k = key_of(dst);
        if matches!(g.files.get(&k), Some(FileState::Temp { temp, .. }) if temp.key_bytes() == n) {
            g.files.remove(&k);
        }
        g.superseded
            .retain(|s| !matches!(s, FileState::Temp { temp, .. } if temp.key_bytes() == n));
    }

    /// The contiguous acknowledged end of the temporary file of `dst` (see `FileState::Temp::acked`).
    pub(crate) fn set_acked(&self, dst: &Dest, end: u64) {
        if let Some(FileState::Temp {
            acked, live_acked, ..
        }) = self.lock().files.get_mut(&key_of(dst))
        {
            *acked = end;
            live_acked.store(end, Ordering::Relaxed);
        }
    }

    /// Live atomic handle for the contiguous acknowledged offset of `dst`, updated by `pump`.
    pub(crate) fn live_acked_handle(&self, dst: &Dest) -> Option<Arc<AtomicU64>> {
        match self.lock().files.get(&key_of(dst)) {
            Some(FileState::Temp { live_acked, .. }) => Some(live_acked.clone()),
            _ => None,
        }
    }

    /// Active partial-file checkpoint, if this transfer currently holds a single-file `.nekopart`
    /// entry. Returns `None` for multi-file/tree transfers or once the file is published or cleaned
    /// up.
    pub fn checkpoint(&self) -> Option<ResumeCheckpoint> {
        let g = self.lock();
        if g.files.len() != 1 || !g.done.is_empty() {
            return None;
        }
        g.files.values().find_map(|s| match s {
            FileState::Temp {
                temp,
                id,
                acked,
                live_acked,
                ..
            } => {
                let partial_name = temp.name_bytes();
                let live = live_acked.load(Ordering::Relaxed);
                is_partial_name(&partial_name).then(|| ResumeCheckpoint {
                    partial_name,
                    acked: (*acked).max(live),
                    local_id: *id,
                })
            }
            _ => None,
        })
    }

    /// Does the ledger (an entry, or a superseded one) record `name` as a temporary file of ours? The
    /// inner value is the identity recorded for it, when there is one.
    pub(crate) fn owns_temp(&self, name: &Dest) -> Option<Option<(u64, u64)>> {
        let g = self.lock();
        let k = name.key_bytes();
        g.files
            .values()
            .chain(g.superseded.iter())
            .find_map(|s| match s {
                FileState::Temp { temp, id, .. } if temp.key_bytes() == k => Some(*id),
                _ => None,
            })
    }

    /// A user's file that a failed exchange displaced was kept under `kept` (or, when even that failed, is
    /// still at `kept`, our temporary name).
    pub(crate) fn note_displaced(&self, final_name: Untrusted, kept: Untrusted) {
        let mut g = self.lock();
        if g.displaced.len() < MAX_LIST {
            g.displaced.push((final_name, kept));
        }
    }

    /// The user's files that were displaced by a publish and could not be put back: `(the name that
    /// was being published, where the displaced file is now)`. A UI must tell the user.
    pub fn displaced_files(&self) -> Vec<(Untrusted, Untrusted)> {
        self.lock().displaced.clone()
    }

    /// Record what identifies the temporary file just created. No effect in any other state.
    pub(crate) fn set_id(&self, dst: &Dest, new_id: Option<(u64, u64)>) {
        if let Some(FileState::Temp { id, .. }) = self.lock().files.get_mut(&key_of(dst)) {
            *id = new_id;
        }
    }

    /// The temporary file is about to be renamed into place and will look like `stamp` there. If
    /// the rename's answer is lost (a connection dropped, a cancel), the next attempt finds the
    /// temporary file gone and the final name looking like this: it was published.
    pub(crate) fn set_publishing(&self, dst: &Dest, stamp: Option<Stamp>) {
        if let Some(FileState::Temp { publishing, .. }) = self.lock().files.get_mut(&key_of(dst)) {
            *publishing = stamp;
        }
    }

    /// Temp / Absent -> Finished: the file is published as `name` and looked like `stamp`.
    pub(crate) fn finish(&self, dst: &Dest, ident: &str, name: Vec<u8>, stamp: Stamp) {
        let mut g = self.lock();
        g.files.remove(&key_of(dst));
        let h = hk(dst);
        let named = name != dst.name_bytes();
        g.drop_done(h);
        g.done
            .insert(h, Done::pack(ident, Some(&stamp), false, named));
        if named {
            g.done_names.insert(h, name.into_boxed_slice());
        }
    }

    /// A clean-up found that the file of a `Temp` entry had been published: enter it as finished unless
    /// the destination has an entry again meanwhile.
    fn adopt(&self, key: &[u8], st: FileState) {
        let FileState::Finished { ident, name, stamp } = st else {
            return;
        };
        let mut g = self.lock();
        let h = hash64(key);
        if g.done.contains_key(&h) || g.files.contains_key(key) {
            return;
        }
        // (The requested name is not known here, only the key; keep the written name whenever there is one.)
        g.done
            .insert(h, Done::pack(&ident, Some(&stamp), false, true));
        g.done_names.insert(h, name.into_boxed_slice());
    }

    /// -> Kept: the existing file (which looked like `about`) was kept on purpose.
    pub(crate) fn keep(&self, dst: &Dest, ident: &str, about: Option<Stamp>) {
        let mut g = self.lock();
        g.files.remove(&key_of(dst));
        let h = hk(dst);
        g.drop_done(h);
        g.done
            .insert(h, Done::pack(ident, about.as_ref(), true, false));
    }

    /// Temp -> Absent (the partial file is gone or given up). `Finished` and `Kept` are not touched.
    pub(crate) fn discard(&self, dst: &Dest) {
        let mut g = self.lock();
        let k = key_of(dst);
        if matches!(g.files.get(&k), Some(FileState::Temp { .. })) {
            g.files.remove(&k);
        }
    }

    /// Finished / Kept -> Absent: the destination no longer looks like we left it.
    pub(crate) fn forget_done(&self, dst: &Dest) {
        self.lock().drop_done(hk(dst));
    }

    /// `recorded` and `state` in one lock.
    pub(crate) fn lookup(&self, dst: &Dest, ident: &str) -> (Recorded, Option<FileState>) {
        let g = self.lock();
        if let Some(t @ FileState::Temp { .. }) = g.files.get(&key_of(dst)) {
            return (Recorded::Nothing, Some(t.clone()));
        }
        (g.recorded_of(hk(dst), dst, ident), None)
    }

    /// What a `Finished` or `Kept` entry of this source says about `dst` (nothing for another
    /// source or another state). The caller looks at the file it names (invariant 6).
    #[cfg(all(test, unix))]
    pub(crate) fn recorded(&self, dst: &Dest, ident: &str) -> Recorded {
        self.lock().recorded_of(hk(dst), dst, ident)
    }

    // ---- carried between attempts -----------------------------------------------------------

    pub(crate) fn sticky(&self) -> Option<ConflictAction> {
        self.lock().sticky
    }
    /// A sticky answer ("apply to all") lives for the attempt it was given in: it was an answer about the
    /// files the user saw then, not about what they will find after a pause, a retry or a requeue.
    pub(crate) fn clear_sticky(&self) {
        self.lock().sticky = None;
    }

    pub(crate) fn remote_seen(&self, dst: &Dest) -> Option<(u64, Option<u32>)> {
        self.lock().remote_seen.get(&key_of(dst)).copied()
    }
    pub(crate) fn set_remote_seen(&self, dst: &Dest, v: Option<(u64, Option<u32>)>) {
        let mut g = self.lock();
        match v {
            Some(v) => g.remote_seen.insert(key_of(dst), v),
            None => g.remote_seen.remove(&key_of(dst)),
        };
    }

    /// A probe file is about to be created at `d`.
    pub(crate) fn note_probe(&self, d: Dest) {
        self.lock().probes.push(d);
    }
    /// The probe file at `d` is removed (or was never made).
    pub(crate) fn forget_probe(&self, d: &Dest) {
        let k = d.key_bytes();
        self.lock().probes.retain(|p| p.key_bytes() != k);
    }
    /// Probe files left by a probe that a lost connection interrupted.
    pub(crate) fn take_probes(&self) -> Vec<Dest> {
        std::mem::take(&mut self.lock().probes)
    }

    /// The name `temp` holds somebody else's file now: it is not ours, and is never removed or reused.
    pub(crate) fn mark_not_ours(&self, temp: &Dest) {
        self.lock().not_ours.insert(temp.key_bytes());
    }
    pub(crate) fn is_not_ours(&self, temp: &Dest) -> bool {
        let g = self.lock();
        !g.not_ours.is_empty() && g.not_ours.contains(&temp.key_bytes())
    }
    pub(crate) fn set_sticky(&self, a: ConflictAction) {
        self.lock().sticky = Some(a);
    }

    /// Fold one attempt's report into the cumulative one and return the latter. `walk_skipped`
    /// is the part of `a.files_skipped` that comes from the walk (links, devices): it is seen
    /// again by every attempt, so it is not summed.
    pub(crate) fn absorb_report(&self, a: &TreeReport, walk_skipped: u64) -> TreeReport {
        let mut g = self.lock();
        let g = &mut *g;
        let c = &mut g.carry;
        c.files_completed += a.files_completed;
        c.bytes += a.bytes;
        c.dirs_created += a.dirs_created;
        c.files_skipped += a.files_skipped.saturating_sub(walk_skipped);
        c.walk_skipped = c.walk_skipped.max(walk_skipped);
        c.links_created = c.links_created.max(a.links_created);
        for (label, e) in &a.failures {
            let k = label.to_string();
            if c.failed.insert(k.clone()) {
                c.failures_total += 1;
                if c.failures.len() < MAX_LIST {
                    c.failures.push((label.clone(), e.clone()));
                }
            } else if let Some(slot) = c.failures.iter_mut().find(|(l, _)| l.to_string() == k) {
                slot.1 = e.clone();
            }
        }
        // Failures beyond the listed ones cannot be matched by name.
        c.failures_total += a.failures_total.saturating_sub(a.failures.len() as u64);
        for r in &a.renamed {
            if c.renamed.len() < MAX_LIST && !c.renamed.contains(r) {
                c.renamed.push(r.clone());
            }
        }
        for w in &a.warnings {
            if c.warnings.len() < MAX_LIST && !c.warnings.contains(w) {
                c.warnings.push(w.clone());
            }
        }
        TreeReport {
            files_completed: c.files_completed,
            files_skipped: c.files_skipped + c.walk_skipped,
            bytes: c.bytes,
            dirs_created: c.dirs_created,
            links_created: c.links_created,
            failures: c.failures.clone(),
            failures_total: c.failures_total,
            renamed: c.renamed.clone(),
            warnings: {
                let mut w = c.warnings.clone();
                for (name, kept) in &g.displaced {
                    w.push(Untrusted::line(
                        &format!(
                            "a file of yours at {name} was displaced and could not be put back: it is at {kept}"
                        ),
                        300,
                    ));
                }
                w
            },
        }
    }

    /// The file `label` (path relative to the transfer root) succeeded: an earlier failure of
    /// it no longer counts.
    pub(crate) fn clear_failure(&self, label: &str) {
        let mut g = self.lock();
        let c = &mut g.carry;
        if c.failed.remove(label) {
            c.failures_total = c.failures_total.saturating_sub(1);
            c.failures.retain(|(l, _)| l.to_string() != label);
        }
    }

    /// Remove the partial file of `dst`, if the ledger has one (a file that is being skipped
    /// must not leave its partial file behind), and forget it. `Finished` and `Kept` stay.
    /// `false`: the partial file could not be removed (it is still in the ledger).
    pub(crate) async fn remove_partial_of(&self, dst: &Dest) -> bool {
        let st = {
            let mut g = self.lock();
            let k = key_of(dst);
            if matches!(g.files.get(&k), Some(FileState::Temp { .. })) {
                g.files.remove(&k)
            } else {
                None
            }
        };
        if let Some(st) = st {
            // The caller's session replaces the one the file was made through, if that closed.
            let live: Vec<SftpClient> = match dst {
                Dest::Remote(c, _) => vec![c.clone()],
                Dest::Local { .. } => Vec::new(),
            };
            // A file that could not be reached or removed stays in the ledger: its partial file is
            // still there, and a later attempt or clean-up with a live session must find it.
            let in_use = self.temps_in_use();
            let (r, published) = remove_partial(st.clone(), &live, &in_use).await;
            if matches!(r, Removal::Failed | Removal::Unreachable) {
                let mut g = self.lock();
                if !g.done.contains_key(&hk(dst)) {
                    g.files.entry(key_of(dst)).or_insert(st);
                }
                return false;
            }
            // (A publishing rename whose answer was lost: the file is in place, and finished.)
            if let Some(done) = published {
                self.adopt(&key_of(dst), done);
            }
        }
        true
    }

    /// The temporary files current entries write to.
    /// The names no removal may touch: the temporary files current entries write to, and the names marked not ours.
    fn temps_in_use(&self) -> HashSet<Vec<u8>> {
        let g = self.lock();
        g.files
            .values()
            .filter_map(|s| {
                if let FileState::Temp { temp, .. } = s {
                    Some(temp.key_bytes())
                } else {
                    None
                }
            })
            .chain(g.not_ours.iter().cloned())
            .collect()
    }

    /// Remove what the ledger holds of files it no longer has an entry for (invariant 7).
    pub(crate) async fn sweep_superseded(&self, live: &[SftpClient]) {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let old: Vec<FileState> = std::mem::take(&mut self.lock().superseded);
        for s in old {
            let mut keep = false;
            match remove_partial(s.clone(), live, &self.temps_in_use())
                .await
                .0
            {
                Removal::Failed | Removal::Unreachable => keep = true,
                Removal::Removed | Removal::Missing | Removal::NotOurs => {}
            }
            if keep {
                self.lock().superseded.push(s);
                self.dirty.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Does a clean-up need a fresh session: is a partial file, or the final name it is published as,
    /// on a remote session that closed?
    pub(crate) fn needs_session(&self) -> bool {
        let gone = |d: &Dest| matches!(d, Dest::Remote(c, _) if c.is_closed());
        let closed = |s: &FileState| match s {
            FileState::Temp { temp, final_, .. } => gone(temp) || gone(final_),
            _ => false,
        };
        let g = self.lock();
        g.files.values().any(closed) || g.superseded.iter().any(closed) || g.probes.iter().any(gone)
    }

    // ---- clean-up ---------------------------------------------------------------------------

    /// Remove the partial files this transfer made, within `bound` as a whole, and leave every
    /// destination in `Temp` `Absent` (see invariants 1, 2 and 8). Remote ones are
    /// removed only through a session that is still alive: nothing here reconnects.
    pub async fn remove_all(&self, bound: Duration) -> CleanupReport {
        self.remove_all_with(bound, &[]).await
    }

    /// [`remove_all`](TempFiles::remove_all) that may use `live` sessions (the caller's fresh
    /// ones) for partial files whose own session has closed: a file is matched to a session of
    /// the same [`identity`](super::SftpClient::identity).
    pub async fn remove_all_with(&self, bound: Duration, live: &[SftpClient]) -> CleanupReport {
        self.clean_pass(bound, live, true).await
    }

    /// One clean-up pass. With `forget_leftovers` (the last pass) a file that could not be reached
    /// or removed is dropped from the ledger, as [`remove_all`](TempFiles::remove_all) does; without
    /// it such a file stays (`Temp`) for another pass with a fresher session.
    pub(crate) async fn clean_pass(
        &self,
        bound: Duration,
        live: &[SftpClient],
        forget_leftovers: bool,
    ) -> CleanupReport {
        // First, what the dropped run still has going on locally (a create on the blocking pool)
        // finishes, so its file is already there to remove. Waited for, not slept for.
        let started = tokio::time::Instant::now();
        let drained = self
            .inflight
            .drained(bound.min(Duration::from_secs(5)))
            .await;
        let bound = bound
            .saturating_sub(started.elapsed())
            .max(Duration::from_millis(50));
        // Probe files a lost connection left behind (ours, empty, hidden); after the wait, so a probe that
        // was still running has ended and noted what it left.
        let probes = self.take_probes();
        if !probes.is_empty() {
            let work = async {
                for d in probes {
                    let r = reach(d.clone(), live);
                    // (One that cannot be reached stays noted, for a later clean-up or probe.)
                    if !r.is_usable() || r.remove_file().await.is_err() {
                        self.note_probe(d);
                    }
                }
            };
            let _ = tokio::time::timeout(bound.min(Duration::from_secs(5)), work).await;
        }
        let items: Vec<(Vec<u8>, FileState)> = {
            let mut g = self.lock();
            let keys: Vec<Vec<u8>> = g
                .files
                .iter()
                .filter(|(_, s)| matches!(s, FileState::Temp { .. }))
                .map(|(k, _)| k.clone())
                .collect();
            let mut v: Vec<(Vec<u8>, FileState)> = keys
                .into_iter()
                .filter_map(|k| g.files.remove(&k).map(|s| (k, s)))
                .collect();
            for (n, s) in std::mem::take(&mut g.superseded).into_iter().enumerate() {
                v.push((format!("\0superseded {n}").into_bytes(), s));
            }
            v
        };
        if items.is_empty() {
            return CleanupReport {
                may_leave_file: !drained,
                foreign: self.lock().not_ours.len(),
                ..CleanupReport::default()
            };
        }
        let report = Arc::new(Mutex::new(CleanupReport::default()));
        // What was not dealt with (unreachable, failed, or past the time bound).
        let left: Leftovers = Arc::new(Mutex::new(items.clone()));
        let (r2, l2) = (report.clone(), left.clone());
        let me = self.clone();
        let live: Vec<SftpClient> = live.to_vec();
        let work = async move {
            let live = live;
            for (k, s) in items {
                let (o, published) = remove_partial(s, &live, &me.temps_in_use()).await;
                // A publishing rename whose answer was lost and then cancelled: the file is in place under
                // its final name. That is a finished file, which the next attempt must know (it would
                // otherwise find a conflict with its own copy and keep both).
                // (Only when the file is gone: otherwise the `Temp` entry goes back to the ledger below and is tried again.)
                if let Some(done) = published
                    && matches!(o, Removal::Removed | Removal::Missing)
                    && !k.starts_with(b"\0")
                {
                    me.adopt(&k, done);
                }
                let mut r = r2.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                match o {
                    Removal::Removed => r.removed += 1,
                    Removal::Missing => r.missing += 1,
                    Removal::Failed => r.failed += 1,
                    Removal::Unreachable => r.unreachable += 1,
                    Removal::NotOurs => {}
                }
                if matches!(o, Removal::Removed | Removal::Missing | Removal::NotOurs) {
                    l2.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .retain(|(lk, _)| *lk != k);
                }
            }
        };
        let timed_out = tokio::time::timeout(bound, work).await.is_err();
        let mut r = *report
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        r.timed_out = timed_out;
        r.may_leave_file = !drained;
        r.foreign = self.lock().not_ours.len();
        if !forget_leftovers {
            let left = std::mem::take(
                &mut *left
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            let mut g = self.lock();
            for (k, s) in left {
                if k.starts_with(b"\0superseded") {
                    g.superseded.push(s);
                } else {
                    if !g.done.contains_key(&hash64(&k)) {
                        g.files.entry(k).or_insert(s);
                    }
                }
            }
        }
        r
    }
}

type Leftovers = Arc<Mutex<Vec<(Vec<u8>, FileState)>>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Removal {
    Removed,
    Missing,
    Failed,
    Unreachable,
    /// Not a partial file of ours (any more): left alone.
    NotOurs,
}

/// A remote destination on a session that closed is looked up again in `live`.
fn reach(target: Dest, live: &[SftpClient]) -> Dest {
    match target {
        Dest::Remote(c, p) if c.is_closed() => match live
            .iter()
            .find(|n| !n.is_closed() && n.identity() == c.identity())
        {
            Some(n) => Dest::Remote(n.clone(), p),
            None => Dest::Remote(c, p),
        },
        t => t,
    }
}

/// Remove the file a `Temp` entry stands for (and nothing else). When the temporary file is gone because
/// it was renamed into place (the entry says what it would look like there, and the final name looks like
/// that), the file is finished, not lost: the second value is the `Finished` entry to record.
async fn remove_partial(
    s: FileState,
    live: &[SftpClient],
    in_use: &HashSet<Vec<u8>>,
) -> (Removal, Option<FileState>) {
    match s {
        FileState::Temp {
            ident,
            temp,
            final_,
            id,
            publishing,
            bound,
            ..
        } => {
            // (Not a temporary file that another entry uses now: an old entry of the same name, left over, must
            // not delete the file a later attempt is writing; and never a name marked not ours.)
            let r = if in_use.contains(&temp.key_bytes()) {
                Removal::NotOurs
            } else {
                remove_target(reach(temp, live), id, bound).await
            };
            let mut done = None;
            if r == Removal::Missing
                && let Some(st) = publishing
            {
                let f = reach(final_.clone(), live);
                if f.is_usable() && matches!(f.lstat().await, Ok(Some(i)) if st.matches(&i)) {
                    done = Some(FileState::Finished {
                        ident,
                        name: final_.name_bytes(),
                        stamp: st,
                    });
                }
            }
            (r, done)
        }
        _ => (Removal::NotOurs, None),
    }
}

async fn remove_target(target: Dest, id: Option<(u64, u64)>, bound: Option<u64>) -> Removal {
    if !target.is_usable() {
        return Removal::Unreachable;
    }
    match target.lstat().await {
        Ok(None) => return Removal::Missing,
        Err(_) => return Removal::Failed,
        // Not the file we made (invariant 2): somebody else touched it.
        Ok(Some(i)) if !owned(&target, id, &i) || !within_bound(&target, bound, &i) => {
            return Removal::NotOurs;
        }
        Ok(Some(_)) => {}
    }
    match target.remove_file().await {
        Ok(()) => Removal::Removed,
        Err(_) => Removal::Failed,
    }
}

/// The remote client behind a destination, for callers that want to know whether a clean-up
/// could reach it.
#[allow(dead_code)]
pub(crate) fn client_of(d: &Dest) -> Option<&SftpClient> {
    match d {
        Dest::Remote(c, _) => Some(c),
        Dest::Local { .. } => None,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ssh::sftp::localfs;
    use std::path::Path;

    fn dest(dir: &Arc<localfs::Dir>, name: &str) -> Dest {
        Dest::Local {
            dir: dir.clone(),
            name: name.into(),
        }
    }
    fn open(p: &Path) -> Arc<localfs::Dir> {
        Arc::new(localfs::Dir::open_root(p).unwrap())
    }
    const B: Duration = Duration::from_secs(5);

    fn info(size: u64, mtime: Option<u32>) -> Info {
        Info {
            kind: FileType::File,
            size: Some(size),
            mtime,
            mode: None,
            id: None,
            nanos: None,
        }
    }
    fn stamp(size: u64, mtime: Option<u32>) -> Stamp {
        Stamp::of(&info(size, mtime))
    }
    /// The identity of a real local file, as the engine records it from the open handle.
    fn id_of(p: &Path) -> Option<(u64, u64)> {
        localfs::file_id(&std::fs::File::open(p).unwrap())
    }

    #[test]
    fn temp_names_are_hidden_unique_per_source_and_bounded() {
        let a = identity(b"x", b"/src/x", Some(10), Some(5), "h", b"");
        let b = identity(b"x", b"/src/x", Some(11), Some(5), "h", b"");
        let c = identity(b"x", b"/src/x", Some(10), Some(6), "h", b"");
        let d = identity(b"x", b"/src/x", Some(10), Some(5), "other-host", b"");
        let k = identity(b"x", b"/src/x", Some(10), Some(5), "h", b"secret");
        assert_eq!(a.len(), 16);
        assert!([&b, &c, &d, &k].iter().all(|o| **o != a));
        let t = temp_name(b"x", &a, 0);
        assert!(is_partial_name(&t));
        assert!(is_partial_name(&temp_name(b"x", &a, 7)));
        assert_ne!(t, b"x.nekopart");
        assert_ne!(temp_name(b"x", &a, 1), t);
        let long = "é".repeat(200);
        let t = temp_name(long.as_bytes(), &a, 0);
        assert!(
            t.len() <= 255 && std::str::from_utf8(&t).is_ok(),
            "{}",
            t.len()
        );
        assert!(is_partial_name(&t));
        assert!(!is_partial_name(b"x.nekopart"));
        assert!(!is_partial_name(b".foo.nekopart"));
    }

    /// Invariants 1, 2 and 8: a clean-up removes the temp, nothing else.
    #[tokio::test]
    async fn cleanup_removes_only_what_the_ledger_made_and_nothing_finished() {
        let d = tempfile::tempdir().unwrap();
        let dir = open(d.path());
        let led = TempFiles::new();
        // a: Temp, c: Finished, e: Kept, g: the user's, a name that only looks like our temporary
        for n in ["c", "e", "g", ".z.0123456789abcdef.nekopart"] {
            std::fs::write(d.path().join(n), b"x").unwrap();
        }
        std::fs::write(d.path().join(".a.0123456789abcdef.nekopart"), b"t").unwrap();
        led.begin_temp(
            &dest(&dir, "a"),
            "i",
            dest(&dir, ".a.0123456789abcdef.nekopart"),
            dest(&dir, "a"),
            None,
        );
        // (A local file is the ledger's only with the identity recorded when it was made.)
        led.set_id(
            &dest(&dir, "a"),
            id_of(&d.path().join(".a.0123456789abcdef.nekopart")),
        );
        led.finish(&dest(&dir, "c"), "i", b"c".to_vec(), stamp(1, None));
        led.keep(&dest(&dir, "e"), "i", Some(stamp(1, None)));
        assert_eq!(led.live_count(), 1);
        let r = led.remove_all(B).await;
        assert_eq!((r.removed, r.failed, r.unreachable), (1, 0, 0), "{r:?}");
        let left: Vec<String> = {
            let mut v: Vec<String> = std::fs::read_dir(d.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        assert_eq!(
            left,
            [".z.0123456789abcdef.nekopart", "c", "e", "g"],
            "removed the wrong files"
        );
        assert_eq!(led.live_count(), 0, "invariant 8");
        // Finished and Kept survive a clean-up as states.
        assert!(matches!(
            led.recorded(&dest(&dir, "c"), "i"),
            Recorded::Finished { .. }
        ));
        assert!(matches!(
            led.recorded(&dest(&dir, "e"), "i"),
            Recorded::Kept { .. }
        ));
        // Idempotent.
        assert_eq!(led.remove_all(B).await, CleanupReport::default());
    }

    /// Invariant 2: ownership is a recorded fact. A temporary name that now holds another file (somebody
    /// replaced it) is not removed.
    #[tokio::test]
    async fn a_file_that_is_not_the_one_we_made_is_not_removed() {
        let d = tempfile::tempdir().unwrap();
        let dir = open(d.path());
        let led = TempFiles::new();
        let f = dest(&dir, "f");
        let t = ".f.0123456789abcdef.nekopart";
        std::fs::write(d.path().join(t), b"12345").unwrap();
        led.begin_temp(&f, "i", dest(&dir, t), f.clone(), None);
        led.set_id(&f, id_of(&d.path().join(t)));
        // Replaced by another file: another inode. (Renamed over it, so both files exist at once: a
        // file created after a removal can be given the removed file's inode number again.)
        std::fs::write(d.path().join("other"), b"USER!").unwrap();
        std::fs::rename(d.path().join("other"), d.path().join(t)).unwrap();
        let r = led.remove_all(B).await;
        assert_eq!((r.removed, r.failed), (0, 0), "{r:?}");
        assert_eq!(std::fs::read(d.path().join(t)).unwrap(), b"USER!");
        // The same entry over the file it describes does remove it.
        let g = dest(&dir, "g");
        let tg = ".g.0123456789abcdef.nekopart";
        std::fs::write(d.path().join(tg), b"12345").unwrap();
        led.begin_temp(&g, "i", dest(&dir, tg), g.clone(), None);
        led.set_id(&g, id_of(&d.path().join(tg)));
        assert_eq!(led.remove_all(B).await.removed, 1);
        assert!(!d.path().join(tg).exists());
        // A directory or a link at the name is not a file of ours either.
        assert!(!is_ours(
            None,
            &Info {
                kind: FileType::Dir,
                ..info(0, None)
            }
        ));
        assert!(
            !is_ours(
                Some((1, 2)),
                &Info {
                    id: Some((1, 3)),
                    ..info(5, None)
                }
            ),
            "another inode"
        );
        assert!(
            is_ours(None, &info(5, None)),
            "a remote file has no identity to compare"
        );
    }

    /// Review 7: a local entry that has no recorded identity (the file was never opened, or the open failed) owns
    /// nothing: the clean-up leaves whatever is at the name.
    #[tokio::test]
    async fn a_local_entry_without_a_recorded_identity_removes_nothing() {
        let d = tempfile::tempdir().unwrap();
        let dir = open(d.path());
        let led = TempFiles::new();
        let x = dest(&dir, "x");
        let t = ".x.0123456789abcdef.nekopart";
        led.begin_temp(&x, "i", dest(&dir, t), x.clone(), None);
        std::fs::write(d.path().join(t), b"THE USER'S FILE").unwrap();
        let r = led.remove_all(B).await;
        assert_eq!(r.removed, 0, "{r:?}");
        assert_eq!(std::fs::read(d.path().join(t)).unwrap(), b"THE USER'S FILE");
    }

    /// Review 7: the entry is made again for every attempt, before the open. When that open fails the file is still
    /// the ledger's own (same name, same identity): the clean-up removes it. (The identity used to be forgotten at
    /// that point.)
    #[tokio::test]
    async fn an_entry_made_again_for_the_same_name_keeps_the_identity_of_its_file() {
        let d = tempfile::tempdir().unwrap();
        let dir = open(d.path());
        let led = TempFiles::new();
        let x = dest(&dir, "x");
        let t = ".x.0123456789abcdef.nekopart";
        std::fs::write(d.path().join(t), b"partial").unwrap();
        led.begin_temp(&x, "i", dest(&dir, t), x.clone(), None);
        led.set_id(&x, id_of(&d.path().join(t)));
        // The next attempt registers the same file again; its open fails and nothing else happens.
        led.begin_temp(&x, "i", dest(&dir, t), x.clone(), None);
        let r = led.remove_all(B).await;
        assert_eq!(r.removed, 1, "{r:?}");
        assert!(!d.path().join(t).exists());
    }

    /// Review 8: every way of removing a partial file refuses a name that is marked not ours, even when an entry
    /// (or a superseded one) still records it: the removal of one destination, the sweep of superseded entries and
    /// the clean-up.
    #[tokio::test]
    async fn no_removal_path_touches_a_name_marked_not_ours() {
        for path in 0..3 {
            let d = tempfile::tempdir().unwrap();
            let dir = open(d.path());
            let led = TempFiles::new();
            let x = dest(&dir, "x");
            let t = ".x.0123456789abcdef.nekopart";
            std::fs::write(d.path().join(t), b"somebody's file").unwrap();
            led.begin_temp(&x, "i", dest(&dir, t), x.clone(), None);
            led.set_id(&x, id_of(&d.path().join(t)));
            led.mark_not_ours(&dest(&dir, t));
            match path {
                0 => {
                    led.remove_partial_of(&x).await;
                }
                1 => {
                    // Another name for the same destination supersedes the entry; the sweep must leave the file.
                    led.begin_temp(
                        &x,
                        "j",
                        dest(&dir, ".x.2222222222222222.nekopart"),
                        x.clone(),
                        None,
                    );
                    led.sweep_superseded(&[]).await;
                }
                _ => {
                    led.remove_all(B).await;
                }
            }
            assert_eq!(
                std::fs::read(d.path().join(t)).unwrap(),
                b"somebody's file",
                "removal path {path} removed a name marked not ours"
            );
        }
    }

    /// Review 8: the size bound of a remote removal (the largest size the engine writes to the name): unknown on
    /// either side means not ours.
    #[test]
    fn a_remote_removal_needs_a_known_size_within_the_bound() {
        assert!(size_within(Some(5), Some(5)));
        assert!(size_within(Some(5), Some(0)));
        assert!(!size_within(Some(5), Some(6)));
        assert!(!size_within(None, Some(1)));
        assert!(!size_within(Some(5), None));
    }

    /// Invariant 7: finishing replaces a temp, so a later clean-up cannot name the final file.
    #[tokio::test]
    async fn a_finished_destination_leaves_no_removable_entry() {
        let d = tempfile::tempdir().unwrap();
        let dir = open(d.path());
        let led = TempFiles::new();
        let f = dest(&dir, "f");
        let t = ".f.0123456789abcdef.nekopart";
        led.begin_temp(&f, "i", dest(&dir, t), f.clone(), None);
        std::fs::write(d.path().join("f"), b"complete").unwrap();
        led.finish(&f, "i", b"f".to_vec(), stamp(8, Some(5)));
        assert_eq!(led.live_count(), 0);
        let r = led.remove_all(B).await;
        assert_eq!(r, CleanupReport::default());
        assert_eq!(std::fs::read(d.path().join("f")).unwrap(), b"complete");
        // `discard` does not undo a finish.
        led.discard(&f);
        assert!(matches!(led.recorded(&f, "i"), Recorded::Finished { .. }));
    }

    /// Invariant 5: `Finished` records the name that was written and the file's stamp, and is
    /// honoured only while that file has it.
    #[test]
    fn finished_is_recorded_by_the_name_written_and_honoured_only_while_the_file_matches() {
        let d = tempfile::tempdir().unwrap();
        let dir = open(d.path());
        let led = TempFiles::new();
        let f = dest(&dir, "f");
        // "keep both": the file asked for is `f`, the one written is `f (1)`.
        led.finish(&f, "i", b"f (1)".to_vec(), stamp(8, Some(5)));
        let Recorded::Finished { name, stamp: st } = led.recorded(&f, "i") else {
            panic!("not recorded")
        };
        assert_eq!(name, b"f (1)");
        assert!(st.matches(&info(8, Some(5))));
        assert!(!st.matches(&info(7, Some(5))), "other size");
        assert!(
            !st.matches(&info(8, Some(6))),
            "other mtime: a different file of the same size"
        );
        assert!(!st.matches(&Info {
            kind: FileType::Dir,
            ..info(8, Some(5))
        }));
        let with_id = Stamp {
            id: Some((1, 2)),
            ..st.clone()
        };
        assert!(
            !with_id.matches(&Info {
                id: Some((1, 3)),
                ..info(8, Some(5))
            }),
            "same size and time, another inode"
        );
        assert!(
            with_id.matches(&Info {
                id: None,
                ..info(8, Some(5))
            }),
            "no identity to compare (remote)"
        );
        assert_eq!(led.recorded(&f, "other source"), Recorded::Nothing);
        // `Kept` with what it kept; `None` (the user skipped the file) matches whatever is there.
        led.keep(&f, "i", Some(stamp(1, None)));
        let Recorded::Kept { about } = led.recorded(&f, "i") else {
            panic!()
        };
        assert!(stamp_matches(&about, Some(&info(1, None))));
        assert!(!stamp_matches(&about, Some(&info(2, None))));
        assert!(!stamp_matches(&about, None));
        assert!(stamp_matches(&None, None));
        assert!(!stamp_matches(&None, Some(&info(1, None))));
        led.forget_done(&f);
        assert_eq!(led.recorded(&f, "i"), Recorded::Nothing);
    }

    /// Invariant 3: a conflict answer is a fact about a file (the stamp it carries is what the
    /// engine compares with what is there before it reuses the answer).
    #[test]
    fn a_decision_carries_what_it_was_about() {
        let led = TempFiles::new();
        let d = tempfile::tempdir().unwrap();
        let dir = open(d.path());
        let (x, t) = (dest(&dir, "x"), dest(&dir, ".x.0123456789abcdef.nekopart"));
        let dec = Decision {
            action: ConflictAction::Rename,
            about: Some(stamp(4, Some(9))),
            chosen: Some(b"x (1)".to_vec()),
        };
        led.begin_temp(&x, "i", t.clone(), dest(&dir, "x (1)"), Some(dec.clone()));
        let Some(FileState::Temp {
            decided: Some(got), ..
        }) = led.state(&x)
        else {
            panic!()
        };
        assert_eq!(got, dec);
        // About the file that was there: still valid. Another file there, or nothing: not.
        assert!(stamp_matches(&got.about, Some(&info(4, Some(9)))));
        assert!(
            !stamp_matches(&got.about, Some(&info(4, Some(10)))),
            "same size, another file"
        );
        assert!(!stamp_matches(&got.about, None), "the file was deleted");
        // A re-registered temp of the same file keeps its record of a publishing rename under way.
        led.set_publishing(&x, Some(stamp(9, None)));
        led.begin_temp(&x, "i", t, dest(&dir, "x (1)"), Some(dec));
        assert!(matches!(
            led.state(&x),
            Some(FileState::Temp {
                publishing: Some(_),
                ..
            })
        ));
    }

    /// Invariant 6: an entry replaced by the entry of another file leaves its partial file to the
    /// clean-up (it used to be forgotten, and the file leaked for ever).
    #[tokio::test]
    async fn a_replaced_entry_leaves_its_partial_file_to_the_cleanup() {
        let d = tempfile::tempdir().unwrap();
        let dir = open(d.path());
        let led = TempFiles::new();
        let x = dest(&dir, "x");
        let (t1, t2) = (
            ".x.1111111111111111.nekopart",
            ".x.2222222222222222.nekopart",
        );
        std::fs::write(d.path().join(t1), b"old source").unwrap();
        std::fs::write(d.path().join(t2), b"new source").unwrap();
        led.begin_temp(&x, "src one", dest(&dir, t1), x.clone(), None);
        led.set_id(&x, id_of(&d.path().join(t1)));
        led.begin_temp(&x, "src two", dest(&dir, t2), x.clone(), None);
        led.set_id(&x, id_of(&d.path().join(t2)));
        assert_eq!(led.live_count(), 2);
        // A sweep removes the first at once.
        led.sweep_superseded(&[]).await;
        assert!(!d.path().join(t1).exists());
        assert!(d.path().join(t2).exists());
        // And a superseded one nobody swept goes with the clean-up.
        let (t3, t4) = (
            ".x.3333333333333333.nekopart",
            ".x.4444444444444444.nekopart",
        );
        std::fs::write(d.path().join(t3), b"3").unwrap();
        std::fs::write(d.path().join(t4), b"4").unwrap();
        led.begin_temp(&x, "src three", dest(&dir, t3), x.clone(), None);
        led.set_id(&x, id_of(&d.path().join(t3)));
        led.begin_temp(&x, "src four", dest(&dir, t4), x.clone(), None);
        led.set_id(&x, id_of(&d.path().join(t4)));
        let r = led.remove_all(B).await;
        assert_eq!(r.removed, 3, "{r:?}");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }

    /// Invariant 8: the clean-up waits for the transfer's own in-flight local work (counted, not
    /// slept for), and says so when the bound ran out first.
    #[tokio::test]
    async fn cleanup_waits_for_inflight_local_work_and_reports_when_it_could_not() {
        let d = tempfile::tempdir().unwrap();
        let dir = open(d.path());
        let led = TempFiles::new();
        let f = dest(&dir, ".f.0123456789abcdef.nekopart");
        led.begin_temp(&dest(&dir, "f"), "i", f, dest(&dir, "f"), None);
        // A blocking operation of the dropped run that is still going: it creates the temp file after a while.
        let guard = led.inflight().enter();
        let path = d.path().join(".f.0123456789abcdef.nekopart");
        let (led2, fk) = (led.clone(), dest(&dir, "f"));
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            std::fs::write(&path, b"late").unwrap();
            // (The blocking work records the identity of what it made itself, as the engine's does.)
            led2.set_id(&fk, id_of(&path));
            drop(guard);
        });
        let t = std::time::Instant::now();
        let r = led.remove_all(B).await;
        assert!(
            t.elapsed() >= Duration::from_millis(350),
            "did not wait for the in-flight work: {:?}",
            t.elapsed()
        );
        assert_eq!(
            (r.removed, r.may_leave_file),
            (1, false),
            "the late file must be there to remove: {r:?}"
        );
        assert!(!d.path().join(".f.0123456789abcdef.nekopart").exists());
        worker.join().unwrap();
        // Work that outlasts the bound is reported, not hidden.
        let led = TempFiles::new();
        let _held = led.inflight().enter();
        led.begin_temp(
            &dest(&dir, "g"),
            "i",
            dest(&dir, ".g.0123456789abcdef.nekopart"),
            dest(&dir, "g"),
            None,
        );
        let r = led.remove_all(Duration::from_millis(200)).await;
        assert!(r.may_leave_file, "{r:?}");
    }

    /// The carried report: sums what is per file, takes the maximum of what the walk re-finds,
    /// and a file that failed and later succeeded stops counting as failed.
    #[test]
    fn the_carried_report_is_cumulative_and_dedupes_failures() {
        let led = TempFiles::new();
        let fail = |n: &str| (Untrusted::line(n, 50), SftpError::Cancelled);
        let a1 = TreeReport {
            files_completed: 3,
            files_skipped: 2,
            bytes: 30,
            dirs_created: 2,
            links_created: 1,
            failures: vec![fail("bad")],
            failures_total: 1,
            warnings: vec![Untrusted::line("w", 9)],
            ..TreeReport::default()
        };
        let r1 = led.absorb_report(&a1, 1);
        assert_eq!(
            (
                r1.files_completed,
                r1.files_skipped,
                r1.bytes,
                r1.failures_total
            ),
            (3, 2, 30, 1)
        );
        let a2 = TreeReport {
            files_completed: 4,
            files_skipped: 1,
            bytes: 40,
            dirs_created: 0,
            links_created: 1,
            failures: vec![fail("bad")],
            failures_total: 1,
            warnings: vec![Untrusted::line("w", 9)],
            ..TreeReport::default()
        };
        let r2 = led.absorb_report(&a2, 1);
        assert_eq!(
            (
                r2.files_completed,
                r2.files_skipped,
                r2.bytes,
                r2.dirs_created,
                r2.links_created
            ),
            (7, 2, 70, 2, 1),
            "{r2:?}"
        );
        assert_eq!(
            (r2.failures_total, r2.failures.len(), r2.warnings.len()),
            (1, 1, 1),
            "the same failure is counted once"
        );
        led.clear_failure("bad");
        let r3 = led.absorb_report(&TreeReport::default(), 0);
        assert_eq!((r3.failures_total, r3.failures.len()), (0, 0));
    }

    /// Review 6: the user's file that a failed give-back displaced is reported (and kept for a UI to ask for).
    #[test]
    fn a_displaced_file_is_reported_in_the_outcome() {
        let led = TempFiles::new();
        led.note_displaced(
            Untrusted::line("/d/final", 100),
            Untrusted::line("/d/final.displaced-0badcafe", 100),
        );
        let r = led.absorb_report(&TreeReport::default(), 0);
        assert!(
            r.warnings
                .iter()
                .any(|w| w.as_str().contains("/d/final.displaced-0badcafe")),
            "{:?}",
            r.warnings
        );
        assert_eq!(led.displaced_files().len(), 1);
    }

    /// Randomised: a ledger and real files, driven by a long random sequence of begin / finish /
    /// discard / user-writes / clean-up, checked against a model after every clean-up:
    /// finished files are intact, the user's files are untouched, no partial file is left.
    #[tokio::test]
    async fn random_sequences_never_touch_finished_or_foreign_files() {
        for seed in 1..=40u64 {
            let d = tempfile::tempdir().unwrap();
            let dir = open(d.path());
            let led = TempFiles::new();
            let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut next = move |n: u64| {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng % n
            };
            const N: usize = 5;
            #[derive(Clone, Copy, PartialEq, Debug)]
            enum M {
                None,
                User,
                Temp,
                Done,
            }
            let mut model = [M::None; N];
            let name = |i: usize| format!("f{i}");
            let tname = |i: usize| format!(".f{i}.0123456789abcdef.nekopart");
            for _ in 0..120 {
                let i = next(N as u64) as usize;
                let f = dest(&dir, &name(i));
                match next(7) {
                    0 if matches!(model[i], M::None | M::Temp) => {
                        led.begin_temp(&f, "i", dest(&dir, &tname(i)), f.clone(), None);
                        std::fs::write(d.path().join(tname(i)), b"partial").unwrap();
                        led.set_id(&f, id_of(&d.path().join(tname(i))));
                        model[i] = M::Temp;
                    }
                    2 if model[i] == M::Temp => {
                        std::fs::rename(d.path().join(tname(i)), d.path().join(name(i))).unwrap();
                        std::fs::write(d.path().join(name(i)), b"FINAL").unwrap();
                        led.finish(&f, "i", name(i).into_bytes(), stamp(5, None));
                        model[i] = M::Done;
                    }
                    4 if model[i] == M::None => {
                        std::fs::write(d.path().join(name(i)), b"USER").unwrap();
                        model[i] = M::User;
                    }
                    5 if matches!(model[i], M::Temp | M::Done) => {
                        // `discard` is only legal on a partial; on a finished one it must be a no-op.
                        led.discard(&f);
                        if matches!(model[i], M::Temp) {
                            let _ = std::fs::remove_file(d.path().join(tname(i)));
                            model[i] = M::None;
                        }
                    }
                    6 => {
                        led.remove_all(B).await;
                        for m in model.iter_mut() {
                            if matches!(m, M::Temp) {
                                *m = M::None;
                            }
                        }
                        for (j, m) in model.iter().enumerate() {
                            let (fp, tp) = (d.path().join(name(j)), d.path().join(tname(j)));
                            assert!(!tp.exists(), "seed {seed}: temp {j} left behind");
                            match m {
                                M::Done => assert_eq!(
                                    std::fs::read(&fp).unwrap(),
                                    b"FINAL",
                                    "seed {seed}: finished {j} damaged"
                                ),
                                M::User => assert_eq!(
                                    std::fs::read(&fp).unwrap(),
                                    b"USER",
                                    "seed {seed}: user file {j} damaged"
                                ),
                                M::None => assert!(
                                    !fp.exists(),
                                    "seed {seed}: file {j} appeared from nowhere"
                                ),
                                _ => unreachable!(),
                            }
                        }
                        assert_eq!(led.live_count(), 0);
                    }
                    _ => {}
                }
            }
        }
    }

    #[tokio::test]
    async fn find_orphans_lists_the_exact_form_only() {
        let d = tempfile::tempdir().unwrap();
        for n in [
            ".a.0123456789abcdef.nekopart",
            ".mine.nekopart",
            "x",
            ".b.0123456789abcdef-12.nekopart",
        ] {
            std::fs::write(d.path().join(n), b"1234").unwrap();
        }
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(
            d.path().join("sub").join(".c.0123456789abcdef.nekopart"),
            b"1",
        )
        .unwrap();
        let top = find_orphans(&Place::Local(d.path().into())).await.unwrap();
        assert_eq!(top.len(), 2, "{top:?}");
        let deep = find_orphans_in_tree(&Place::Local(d.path().into()), 3)
            .await
            .unwrap();
        assert_eq!(deep.len(), 3, "{deep:?}");
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 5);
    }

    /// Memory of the ledger for a tree of a million files, all finished (what a long tree keeps for its
    /// whole run). Resident set size before and after, on Linux; run with `--ignored --nocapture`.
    #[test]
    #[ignore = "measures memory; run by hand"]
    fn ledger_memory_for_a_million_finished_files() {
        fn rss() -> u64 {
            let s = std::fs::read_to_string("/proc/self/statm").unwrap();
            s.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() * 4096
        }
        let d = tempfile::tempdir().unwrap();
        let dir = open(d.path());
        let led = TempFiles::new();
        let before = rss();
        const N: u64 = 1_000_000;
        for i in 0..N {
            let n = format!("some-file-name-{i:07}.dat");
            let id = identity(n.as_bytes(), b"/src/dir/x", Some(i), Some(5), "h", b"");
            led.finish(
                &dest(&dir, &n),
                &id,
                n.clone().into_bytes(),
                stamp(1000 + i, Some(5)),
            );
        }
        let after = rss();
        let per = (after - before) / N;
        eprintln!(
            "ledger of {N} finished files: {} MB resident, {per} bytes per file",
            (after - before) / 1_000_000
        );
        // Still answers.
        let n = "some-file-name-0000042.dat";
        let id = identity(n.as_bytes(), b"/src/dir/x", Some(42), Some(5), "h", b"");
        assert!(matches!(
            led.recorded(&dest(&dir, n), &id),
            Recorded::Finished { .. }
        ));
        assert!(
            after - before < 150_000_000,
            "{} MB for {N} files",
            (after - before) / 1_000_000
        );
    }
}
