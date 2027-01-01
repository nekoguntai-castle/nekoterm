//! SFTP (protocol v3) over an SSH channel, and a transfer queue on top.
//!
//! * [`SftpClient`]: the protocol client. Open one per connection channel
//!   ([`SftpClient::open`]); several sessions and shells share one [`SshConnection`](crate::ssh::SshConnection).
//!   Directory listing ([`SftpClient::read_dir`]), `stat`, `mkdir -p`, rename, recursive
//!   removal ([`remove_all`]), links, `chmod`/`chown`/times, `statvfs`, `fsync`, ranged file
//!   reads and writes.
//! * [`run_transfer`]: upload, download or remote-to-remote copy of a file or a tree, with
//!   pipelining, pause/resume of its own temporary files, conflict policy, atomic replace, progress and pause/cancel.
//! * [`TransferQueue`]: ordering, concurrency limits, retry with backoff, one state machine
//!   per transfer and an event stream.
//!
//! Everything a server says is untrusted: names are checked and sanitised before they reach
//! the local disk ([`path`]), text for display is an [`Untrusted`](crate::ssh::Untrusted),
//! sizes are bounds not allocations, and a server that breaks the protocol or stops answering
//! ends the session with a typed [`SftpError`].

pub mod archive;
mod client;
mod compare;
mod engine;
mod error;
mod fsops;
mod localfs;
mod partial;
pub mod path;
pub mod preview;
mod progress;
mod pump;
mod queue;
pub mod search;
mod transfer;
mod tree;
mod wire;

pub use archive::{
    ArchiveEntry, ArchiveEntryKind, ArchiveReport, MAX_ARCHIVE_COMPRESSED_BYTES,
    MAX_ARCHIVE_ENTRIES, MAX_ARCHIVE_UNCOMPRESSED_BYTES, compress_tar_gz, create_remote_tar_gz,
    decompress_archive, decompress_tar_gz, extract_remote_archive, is_archive_name,
    is_gzip_archive_name, read_ustar, read_ustar_from, validate_archive_rel_path, write_ustar,
};
pub use client::{
    DirEntry, DirReader, Extensions, Limits, LinkTarget, SftpClient, SftpFile, SftpOptions,
    VfsStat, mask_permission_bits,
};
pub use compare::{
    CancellationToken, CompareOptions, CompareResult, DiffEntry, DiffStatus, EntryMeta,
    KeptTracker, LocalRemoveBatch, NowKind, PlannedAction, RemoveOutcome, ScannedEntry,
    SyncDirection, SyncOp, build_mkdir_targets, build_transfer_specs, changed_since_scan,
    compare_dirs, diff_maps, is_safe_local_rel_path, local_mkdir_rel, local_remove_batch,
    local_remove_rel, local_remove_rel_checked, plan_sync, plan_sync_result, remote_delete_scans,
    validate_rel_path,
};
pub use engine::{CANCEL_GRACE, TransferHooks, TransferResult, run_transfer, run_transfer_with};
pub use error::{NoSpace, SftpError};
pub use fsops::{
    AtomicWriteOutcome, RemoveReport, delete_regular_file, remove_all, write_file_atomic,
    write_file_atomic_checked,
};
pub use partial::{
    CleanupReport, Orphan, PARTIAL_SUFFIX, ResumeCheckpoint, TempFiles, find_orphans,
    find_orphans_in_tree, is_partial_name,
};
pub use path::{
    LocalName, LocalNameRules, NameSet, RemoteName, RemotePath, check_remote_name,
    sanitize_component,
};
pub use preview::{
    MAX_IMAGE_PREVIEW_BYTES, MAX_TEXT_PREVIEW_BYTES, PREVIEW_PROBE_BYTES, PREVIEW_TIMEOUT,
    PreviewFetch, PreviewReadOptions, RasterImageFormat, read_preview, sniff_raster_image,
};
pub use progress::{ProgressSnapshot, RateEstimator};
pub use queue::{
    ClientProvider, ConflictAnswer, ConflictClosed, ConflictRequest, EndpointId, FixedClient,
    Location, QueueConfig, QueueEvent, QueueEvents, RetryPolicy, TransferId, TransferInfo,
    TransferQueue, TransferSpec, TransferState, backoff_delay, transition_allowed,
};
pub use search::{
    DEFAULT_MAX_DEPTH, DEFAULT_MAX_ENTRIES, DEFAULT_MAX_MATCHES, HARD_MAX_DEPTH,
    MAX_CONTENT_FILE_BYTES, MAX_TOTAL_CONTENT_READ_BYTES, SearchHit, SearchOptions, SearchReport,
    find_content_match, is_likely_binary, name_matches, search_remote,
};
pub use transfer::{
    Conflict, ConflictAction, ConflictDecision, ConflictPolicy, ConflictResolver, ControlToken,
    DestExpect, FileControl, FileEvent, FileOutcome, Info, LocalChild, Place, RemoteNames, Signal,
    SkipReason, SymlinkPolicy, TransferOptions,
};
pub use tree::TreeReport;
pub use wire::{Attrs, FileType, OpenFlags, StatusCode};

#[cfg(test)]
mod hostile_tests;
