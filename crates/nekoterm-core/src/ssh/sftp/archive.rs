//! Pure-SFTP remote `.tar.gz` / `.tar` archive creation and extraction (zero extra crates:
//! uses `flate2` + a clean, strict POSIX ustar reader/writer).
//!
//! # Security guards on extraction
//!
//! Archive contents from a remote server are untrusted:
//! - Rejects absolute paths, leading `/` or `\`, drive-letter prefixes, `..` traversal components,
//!   backslashes, NUL bytes, and ASCII control characters.
//! - Rejects symlinks (`'2'`), hardlinks (`'1'`), character/block devices (`'3'`/`'4'`), FIFOs
//!   (`'6'`), and any other non-regular/non-directory entry type.
//! - Enforces hard caps [`MAX_ARCHIVE_ENTRIES`] (10,000) and [`MAX_ARCHIVE_UNCOMPRESSED_BYTES`]
//!   (256 MiB) during streaming decompression to neutralize zip/tar bombs before writing anything.

use super::client::SftpClient;
use super::compare::CancellationToken;
use super::error::SftpError;
use super::fsops::write_file_atomic;
use super::path::RemotePath;
use super::wire::FileType;
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use std::collections::VecDeque;
use std::io::{Read, Write};

/// Maximum entries permitted in one archive create or extract operation.
pub const MAX_ARCHIVE_ENTRIES: usize = 10_000;
/// Maximum total uncompressed bytes permitted during archive create or extract (256 MiB).
pub const MAX_ARCHIVE_UNCOMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum compressed archive download size for remote extraction (128 MiB).
pub const MAX_ARCHIVE_COMPRESSED_BYTES: u64 = 128 * 1024 * 1024;

const TAR_BLOCK: usize = 512;

/// Entry kind permitted in NekoTerm's safe ustar subset (regular files and directories only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveEntryKind {
    File,
    Dir,
}

/// One validated archive entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Clean relative POSIX path (`a/b/c.txt`, no leading `/`, no `..`).
    pub path: String,
    pub kind: ArchiveEntryKind,
    pub mode: u32,
    pub mtime: u64,
    pub data: Vec<u8>,
}

/// Summary of an SFTP archive create or extract operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveReport {
    pub files: usize,
    pub dirs: usize,
    pub skipped_symlinks: usize,
    pub total_bytes: u64,
}

/// Whether a filename looks like a supported tar archive (`.tar.gz`, `.tgz`, or `.tar`).
pub fn is_archive_name(raw: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(raw).to_ascii_lowercase();
    lower.ends_with(".tar.gz") || lower.ends_with(".tgz") || lower.ends_with(".tar")
}

/// Whether a filename is gzip-compressed (`.tar.gz` or `.tgz`).
pub fn is_gzip_archive_name(raw: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(raw).to_ascii_lowercase();
    lower.ends_with(".tar.gz") || lower.ends_with(".tgz")
}

/// Validate a relative archive path and return its clean path components.
///
/// Refuses empty paths, leading `/` or `\`, Windows drive prefixes (`C:`), `..` traversal,
/// backslashes, NUL bytes, and ASCII control characters.
pub fn validate_archive_rel_path(raw: &str) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Err("archive entry has an empty path".into());
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err("archive entry uses an absolute path".into());
    }
    if raw
        .bytes()
        .any(|b| b == 0 || b < 0x20 || b == 0x7f || b == b'\\')
    {
        return Err("archive entry path contains forbidden characters".into());
    }
    let trimmed = raw.trim_end_matches('/');
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err("archive entry attempts path traversal (..)".into());
        }
        if seg.len() >= 2 && seg.as_bytes()[0].is_ascii_alphabetic() && seg.as_bytes()[1] == b':' {
            return Err("archive entry contains a drive prefix".into());
        }
        parts.push(seg.to_string());
    }
    if parts.is_empty() {
        return Err("archive entry resolves to an empty path".into());
    }
    Ok(parts)
}

/// Split a clean POSIX path into ustar `(prefix[<=155], name[<=100])`.
fn split_ustar_path(path: &str) -> Result<(&str, &str), String> {
    if path.len() <= 100 {
        return Ok(("", path));
    }
    if path.len() > 256 {
        return Err("archive entry path exceeds POSIX ustar 256-byte limit".into());
    }
    // Find a '/' split point where prefix <= 155 and name <= 100.
    for (idx, b) in path.bytes().enumerate() {
        if b == b'/' {
            let prefix = &path[..idx];
            let name = &path[idx + 1..];
            if prefix.len() <= 155 && !name.is_empty() && name.len() <= 100 {
                return Ok((prefix, name));
            }
        }
    }
    Err("archive entry path cannot be represented in POSIX ustar format".into())
}

fn write_octal(dst: &mut [u8], value: u64) -> Result<(), String> {
    let width = dst.len().saturating_sub(1);
    let formatted = format!("{value:0width$o}");
    if formatted.len() > width {
        return Err("archive header numeric field overflow".into());
    }
    dst[..width].copy_from_slice(formatted.as_bytes());
    dst[width] = 0;
    Ok(())
}

fn parse_octal(field: &[u8]) -> Result<u64, String> {
    let nul_pos = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    // Reject non-padding trailing junk after the first NUL byte.
    if field[nul_pos..].iter().any(|&b| b != 0 && b != b' ') {
        return Err("archive header has trailing garbage after NUL".into());
    }
    let slice = &field[..nul_pos];
    let start = slice.iter().position(|&b| b != b' ').unwrap_or(slice.len());
    let end = slice
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(start, |i| i + 1);
    let digits = &slice[start..end];
    if digits.is_empty() {
        return Ok(0);
    }
    if !digits.iter().all(|&b| (b'0'..=b'7').contains(&b)) {
        return Err("archive header has invalid octal field".into());
    }
    let mut val = 0u64;
    for &b in digits {
        val = val
            .checked_mul(8)
            .and_then(|v| v.checked_add(u64::from(b - b'0')))
            .ok_or_else(|| "archive header octal field overflow".to_string())?;
    }
    Ok(val)
}

/// True if a tar directory entry path is a benign archive root (`"."`, `"./"`, `"./."`, etc.).
fn is_benign_root_dir(raw: &str) -> bool {
    if raw.is_empty() || raw.starts_with('/') || raw.starts_with('\\') {
        return false;
    }
    if raw
        .bytes()
        .any(|b| b == 0 || b < 0x20 || b == 0x7f || b == b'\\')
    {
        return false;
    }
    let trimmed = raw.trim_end_matches('/');
    !trimmed.is_empty() && trimmed.split('/').all(|seg| seg.is_empty() || seg == ".")
}

fn read_cstr(field: &[u8]) -> Result<&str, String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end])
        .map_err(|_| "archive header contains non-UTF-8 path".to_string())
}

/// Encode `entries` into a valid POSIX ustar tar stream.
pub fn write_ustar(entries: &[ArchiveEntry]) -> Result<Vec<u8>, String> {
    if entries.len() > MAX_ARCHIVE_ENTRIES {
        return Err(format!(
            "archive exceeds maximum of {MAX_ARCHIVE_ENTRIES} entries"
        ));
    }
    let mut out = Vec::new();
    let mut total_bytes = 0u64;

    for e in entries {
        let parts = validate_archive_rel_path(&e.path)?;
        let mut clean_path = parts.join("/");
        if e.kind == ArchiveEntryKind::Dir {
            clean_path.push('/');
        }
        let (prefix, name) = split_ustar_path(&clean_path)?;

        let data_len = match e.kind {
            ArchiveEntryKind::Dir => 0u64,
            ArchiveEntryKind::File => e.data.len() as u64,
        };
        total_bytes = total_bytes.saturating_add(data_len);
        if total_bytes > MAX_ARCHIVE_UNCOMPRESSED_BYTES {
            return Err("archive exceeds maximum uncompressed size".into());
        }

        let mut hdr = [0u8; TAR_BLOCK];
        hdr[..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut hdr[100..108], u64::from(e.mode & 0o7777))?;
        write_octal(&mut hdr[108..116], 0)?;
        write_octal(&mut hdr[116..124], 0)?;
        write_octal(&mut hdr[124..136], data_len)?;
        write_octal(&mut hdr[136..148], e.mtime)?;
        // Checksum field filled with spaces while computing checksum.
        hdr[148..156].fill(b' ');
        hdr[156] = match e.kind {
            ArchiveEntryKind::File => b'0',
            ArchiveEntryKind::Dir => b'5',
        };
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        if !prefix.is_empty() {
            hdr[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
        }

        let cksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let cksum_str = format!("{cksum:06o}\0 ");
        hdr[148..156].copy_from_slice(cksum_str.as_bytes());

        out.extend_from_slice(&hdr);
        if e.kind == ArchiveEntryKind::File && !e.data.is_empty() {
            out.extend_from_slice(&e.data);
            let rem = e.data.len() % TAR_BLOCK;
            if rem != 0 {
                out.resize(out.len() + (TAR_BLOCK - rem), 0);
            }
        }
    }

    // Two 512-byte zero blocks mark end-of-archive.
    out.resize(out.len() + TAR_BLOCK * 2, 0);
    Ok(out)
}

/// Strictly decode a POSIX ustar tar stream from `reader`, enforcing entry and uncompressed byte
/// caps and rejecting traversal paths, symlinks, hardlinks, devices, and FIFOs.
pub fn read_ustar_from<R: Read>(
    mut reader: R,
    max_entries: usize,
    max_total_bytes: u64,
) -> Result<Vec<ArchiveEntry>, String> {
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    let mut hdr = [0u8; TAR_BLOCK];

    loop {
        let mut read = 0usize;
        while read < TAR_BLOCK {
            let n = reader
                .read(&mut hdr[read..])
                .map_err(|e| format!("failed to read archive stream: {e}"))?;
            if n == 0 {
                break;
            }
            read += n;
        }
        if read == 0 {
            break;
        }
        if read < TAR_BLOCK {
            return Err("truncated tar header block".into());
        }
        if hdr.iter().all(|&b| b == 0) {
            break;
        }

        // Verify header checksum.
        let stored_cksum = parse_octal(&hdr[148..156])?;
        let computed_cksum: u64 = hdr
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                if (148..156).contains(&i) {
                    u64::from(b' ')
                } else {
                    u64::from(b)
                }
            })
            .sum();
        if stored_cksum != computed_cksum {
            return Err("archive header checksum mismatch".into());
        }

        let size = parse_octal(&hdr[124..136])?;
        let mode = parse_octal(&hdr[100..108])? as u32 & 0o7777;
        let mtime = parse_octal(&hdr[136..148])?;
        let typeflag = hdr[156];

        // Fail closed on PAX extended/global headers rather than silently ignoring long paths or
        // overriding attributes.
        if typeflag == b'x' || typeflag == b'g' {
            return Err("archive contains PAX extended headers, which are not supported".into());
        }

        let kind = match typeflag {
            b'0' | 0 => ArchiveEntryKind::File,
            b'5' => ArchiveEntryKind::Dir,
            b'1' => return Err("archive contains a hardlink, which is not permitted".into()),
            b'2' => return Err("archive contains a symlink, which is not permitted".into()),
            b'3' | b'4' => {
                return Err("archive contains a device node, which is not permitted".into());
            }
            b'6' => return Err("archive contains a FIFO, which is not permitted".into()),
            other => {
                return Err(format!(
                    "archive contains unsupported entry type 0x{other:02x}"
                ));
            }
        };

        let name = read_cstr(&hdr[0..100])?;
        // Strict POSIX ustar magic ("ustar\0"): never treat GNU tar ("ustar  \0") atime/ctime
        // bytes at 345..500 as a path prefix.
        let prefix = if &hdr[257..263] == b"ustar\0" {
            read_cstr(&hdr[345..500])?
        } else {
            ""
        };
        let raw_path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };

        // Benign root directory entry ("." or "./" emitted by `tar -czf out.tar.gz .`): skip cleanly.
        if kind == ArchiveEntryKind::Dir && is_benign_root_dir(&raw_path) {
            if size > 0 {
                return Err("directory entry in archive has non-zero payload size".into());
            }
            continue;
        }

        let clean_parts = validate_archive_rel_path(&raw_path)?;
        let clean_path = clean_parts.join("/");

        if entries.len() >= max_entries {
            return Err(format!(
                "archive exceeds safety cap of {max_entries} entries"
            ));
        }

        if kind == ArchiveEntryKind::Dir && size > 0 {
            return Err("directory entry in archive has non-zero payload size".into());
        }

        let next_total = total_bytes
            .checked_add(size)
            .ok_or_else(|| "archive uncompressed size overflow".to_string())?;
        if next_total > max_total_bytes {
            return Err(format!(
                "archive exceeds safety cap of {max_total_bytes} uncompressed bytes"
            ));
        }
        total_bytes = next_total;

        // Incremental bounded read: never pre-allocate `size` bytes from an untrusted header.
        let mut data = Vec::with_capacity((size as usize).min(64 * 1024));
        if size > 0 {
            let n = reader
                .by_ref()
                .take(size)
                .read_to_end(&mut data)
                .map_err(|_| "truncated archive file data".to_string())?;
            if n as u64 != size {
                return Err("truncated archive file data".into());
            }
            let rem = (size as usize) % TAR_BLOCK;
            if rem != 0 {
                let mut pad = [0u8; TAR_BLOCK];
                reader
                    .read_exact(&mut pad[..TAR_BLOCK - rem])
                    .map_err(|_| "truncated archive padding".to_string())?;
            }
        }

        entries.push(ArchiveEntry {
            path: clean_path,
            kind,
            mode,
            mtime,
            data,
        });
    }

    Ok(entries)
}

/// Convenience wrapper decoding a tar byte slice.
pub fn read_ustar(
    tar_bytes: &[u8],
    max_entries: usize,
    max_total_bytes: u64,
) -> Result<Vec<ArchiveEntry>, String> {
    read_ustar_from(tar_bytes, max_entries, max_total_bytes)
}

/// Encode `entries` into a gzip-compressed `.tar.gz` byte vector.
pub fn compress_tar_gz(entries: &[ArchiveEntry]) -> Result<Vec<u8>, String> {
    let tar = write_ustar(entries)?;
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&tar)
        .map_err(|e| format!("gzip compression failed: {e}"))?;
    enc.finish()
        .map_err(|e| format!("gzip finalization failed: {e}"))
}

/// Decode a `.tar.gz` (or plain `.tar` when `gzip == false`) byte slice with streaming
/// decompression-bomb protection (`take` bounded to `max_total_bytes` + tar header overhead).
pub fn decompress_archive(
    bytes: &[u8],
    gzip: bool,
    max_entries: usize,
    max_total_bytes: u64,
) -> Result<Vec<ArchiveEntry>, String> {
    // Allow tar header/padding overhead proportional to max_entries while strictly bounding total
    // decompressed bytes so a zip-bomb stream can never exhaust RAM.
    let stream_cap = max_total_bytes
        .saturating_add((max_entries as u64 + 4).saturating_mul(TAR_BLOCK as u64 * 2));
    if gzip {
        let dec = GzDecoder::new(bytes).take(stream_cap);
        read_ustar_from(dec, max_entries, max_total_bytes)
    } else {
        read_ustar_from(bytes.take(stream_cap), max_entries, max_total_bytes)
    }
}

/// Convenience wrapper for `.tar.gz` decompression.
pub fn decompress_tar_gz(
    gz_bytes: &[u8],
    max_entries: usize,
    max_total_bytes: u64,
) -> Result<Vec<ArchiveEntry>, String> {
    decompress_archive(gz_bytes, true, max_entries, max_total_bytes)
}

/// Create a remote `.tar.gz` archive at `dest_archive` from `names` inside `base_dir` using pure
/// SFTP operations. Skips symlinks and enforces [`MAX_ARCHIVE_ENTRIES`] and
/// [`MAX_ARCHIVE_UNCOMPRESSED_BYTES`]. Never overwrites an existing destination file.
pub async fn create_remote_tar_gz(
    client: &SftpClient,
    base_dir: &RemotePath,
    names: &[Vec<u8>],
    dest_archive: RemotePath,
    cancel: CancellationToken,
) -> Result<ArchiveReport, SftpError> {
    let mut report = ArchiveReport::default();
    let mut entries = Vec::new();
    let mut queue: VecDeque<(RemotePath, String)> = VecDeque::new();

    for raw in names {
        let name = std::str::from_utf8(raw).map_err(|_| {
            SftpError::Protocol("selected entry name is not valid UTF-8 for archive".into())
        })?;
        let parts = validate_archive_rel_path(name).map_err(SftpError::Protocol)?;
        queue.push_back((base_dir.join(raw), parts.join("/")));
    }

    while let Some((remote_path, rel_path)) = queue.pop_front() {
        if cancel.is_cancelled() {
            return Err(SftpError::Cancelled);
        }
        let attrs = client.lstat(remote_path.clone()).await?;
        let kind = attrs.file_type();
        match kind {
            FileType::Symlink | FileType::Other | FileType::Unknown => {
                report.skipped_symlinks += 1;
                continue;
            }
            FileType::Dir => {
                if entries.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(SftpError::Limit("archive entry limit exceeded"));
                }
                entries.push(ArchiveEntry {
                    path: rel_path.clone(),
                    kind: ArchiveEntryKind::Dir,
                    mode: attrs.permissions.map_or(0o755, |m| m & 0o7777),
                    mtime: attrs.mtime.map_or(0, u64::from),
                    data: Vec::new(),
                });
                report.dirs += 1;

                let mut reader = client.read_dir(remote_path.clone()).await?;
                while let Some(batch) = reader.next_batch().await? {
                    if cancel.is_cancelled() {
                        reader.close().await;
                        return Err(SftpError::Cancelled);
                    }
                    for child in batch {
                        let cname = child.name.as_bytes();
                        if cname == b"." || cname == b".." || cname.is_empty() {
                            continue;
                        }
                        let Ok(cstr) = std::str::from_utf8(cname) else {
                            continue;
                        };
                        let child_rel = format!("{rel_path}/{cstr}");
                        if validate_archive_rel_path(&child_rel).is_err() {
                            continue;
                        }
                        queue.push_back((remote_path.join(cname), child_rel));
                    }
                }
                reader.close().await;
            }
            FileType::File => {
                if entries.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(SftpError::Limit("archive entry limit exceeded"));
                }
                let expected_size = attrs.size.unwrap_or(0);
                if report.total_bytes.saturating_add(expected_size) > MAX_ARCHIVE_UNCOMPRESSED_BYTES
                {
                    return Err(SftpError::Limit("archive size limit exceeded"));
                }
                let remaining = MAX_ARCHIVE_UNCOMPRESSED_BYTES - report.total_bytes;
                let data =
                    read_remote_bytes_capped(client, &remote_path, remaining, &cancel).await?;
                report.total_bytes = report.total_bytes.saturating_add(data.len() as u64);
                report.files += 1;
                entries.push(ArchiveEntry {
                    path: rel_path,
                    kind: ArchiveEntryKind::File,
                    mode: attrs.permissions.map_or(0o644, |m| m & 0o7777),
                    mtime: attrs.mtime.map_or(0, u64::from),
                    data,
                });
            }
        }
    }

    if cancel.is_cancelled() {
        return Err(SftpError::Cancelled);
    }
    let gz = compress_tar_gz(&entries).map_err(SftpError::Protocol)?;
    let cancel_check = cancel.clone();
    write_file_atomic(client, dest_archive, &gz, false, move || {
        if cancel_check.is_cancelled() {
            Err(SftpError::Cancelled)
        } else {
            Ok(())
        }
    })
    .await?;
    Ok(report)
}

/// Extract a remote `.tar.gz`, `.tgz`, or `.tar` archive into `dest_dir` using pure SFTP
/// operations. Validates all entries and enforces size/count/traversal/symlink guards BEFORE
/// creating any remote directory or file.
pub async fn extract_remote_archive(
    client: &SftpClient,
    archive_path: &RemotePath,
    dest_dir: &RemotePath,
    cancel: CancellationToken,
) -> Result<ArchiveReport, SftpError> {
    if cancel.is_cancelled() {
        return Err(SftpError::Cancelled);
    }
    let attrs = client.lstat(archive_path.clone()).await?;
    if attrs.file_type() != FileType::File {
        return Err(SftpError::Protocol(
            "only regular archive files can be extracted".into(),
        ));
    }
    if let Some(sz) = attrs.size
        && sz > MAX_ARCHIVE_COMPRESSED_BYTES
    {
        return Err(SftpError::Limit("archive exceeds 128 MiB compressed limit"));
    }

    let raw = read_remote_bytes_capped(client, archive_path, MAX_ARCHIVE_COMPRESSED_BYTES, &cancel)
        .await?;
    if cancel.is_cancelled() {
        return Err(SftpError::Cancelled);
    }

    let gzip = is_gzip_archive_name(archive_path.as_bytes());
    let entries = decompress_archive(
        &raw,
        gzip,
        MAX_ARCHIVE_ENTRIES,
        MAX_ARCHIVE_UNCOMPRESSED_BYTES,
    )
    .map_err(SftpError::Protocol)?;

    let mut report = ArchiveReport::default();
    for entry in entries {
        if cancel.is_cancelled() {
            return Err(SftpError::Cancelled);
        }
        let parts = validate_archive_rel_path(&entry.path).map_err(SftpError::Protocol)?;
        // Refuse extracting through any pre-existing remote symlink along intermediate components
        // or at the target path itself.
        let mut walk = dest_dir.clone();
        for (idx, seg) in parts.iter().enumerate() {
            walk = walk.join(seg.as_bytes());
            let is_last = idx + 1 == parts.len();
            if let Some(existing) = client.try_lstat(walk.clone()).await? {
                match existing.file_type() {
                    FileType::Symlink => {
                        return Err(SftpError::Protocol(
                            "refusing to extract through an existing remote symlink".into(),
                        ));
                    }
                    FileType::Dir => {
                        if is_last && entry.kind == ArchiveEntryKind::File {
                            return Err(SftpError::Protocol(
                                "cannot overwrite an existing directory with a file".into(),
                            ));
                        }
                    }
                    FileType::File => {
                        if !is_last || entry.kind == ArchiveEntryKind::Dir {
                            return Err(SftpError::Protocol(
                                "cannot create directory over an existing file".into(),
                            ));
                        }
                    }
                    _ => {
                        return Err(SftpError::Protocol(
                            "refusing to extract over a special remote file".into(),
                        ));
                    }
                }
            }
        }
        let target = walk;
        match entry.kind {
            ArchiveEntryKind::Dir => {
                client.mkdir_all(target, Some(entry.mode & 0o777)).await?;
                report.dirs += 1;
            }
            ArchiveEntryKind::File => {
                if parts.len() > 1 {
                    let mut parent = dest_dir.clone();
                    for seg in &parts[..parts.len() - 1] {
                        parent = parent.join(seg.as_bytes());
                    }
                    client.mkdir_all(parent, None).await?;
                }
                let cancel_check = cancel.clone();
                write_file_atomic(client, target, &entry.data, true, move || {
                    if cancel_check.is_cancelled() {
                        Err(SftpError::Cancelled)
                    } else {
                        Ok(())
                    }
                })
                .await?;
                report.files += 1;
                report.total_bytes = report.total_bytes.saturating_add(entry.data.len() as u64);
            }
        }
    }
    Ok(report)
}

async fn read_remote_bytes_capped(
    client: &SftpClient,
    path: &RemotePath,
    cap: u64,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, SftpError> {
    let file = client.open_read(path.clone()).await?;
    let step = (client.limits().read_len as usize).clamp(4096, 64 * 1024);
    let mut out = Vec::new();
    let mut off = 0u64;
    let res: Result<Vec<u8>, SftpError> = async {
        loop {
            if cancel.is_cancelled() {
                return Err(SftpError::Cancelled);
            }
            let chunk = file.read_at(off, step as u32).await?;
            if chunk.is_empty() {
                break;
            }
            if (out.len() as u64).saturating_add(chunk.len() as u64) > cap {
                return Err(SftpError::Limit("archive size limit exceeded"));
            }
            out.extend_from_slice(&chunk);
            off += chunk.len() as u64;
        }
        Ok(out)
    }
    .await;
    let _ = file.close().await;
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_tar_entry_with_type(path: &str, typeflag: u8, payload: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; TAR_BLOCK];
        hdr[..path.len()].copy_from_slice(path.as_bytes());
        write_octal(&mut hdr[100..108], 0o644).unwrap();
        write_octal(&mut hdr[108..116], 0).unwrap();
        write_octal(&mut hdr[116..124], 0).unwrap();
        write_octal(&mut hdr[124..136], payload.len() as u64).unwrap();
        write_octal(&mut hdr[136..148], 0).unwrap();
        hdr[148..156].fill(b' ');
        hdr[156] = typeflag;
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let cksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        hdr[148..156].copy_from_slice(format!("{cksum:06o}\0 ").as_bytes());

        let mut out = hdr.to_vec();
        if !payload.is_empty() {
            out.extend_from_slice(payload);
            let rem = payload.len() % TAR_BLOCK;
            if rem != 0 {
                out.resize(out.len() + (TAR_BLOCK - rem), 0);
            }
        }
        out.resize(out.len() + TAR_BLOCK * 2, 0);
        out
    }

    #[test]
    fn ustar_and_tar_gz_round_trip_preserves_dirs_files_and_modes() {
        let entries = vec![
            ArchiveEntry {
                path: "proj".into(),
                kind: ArchiveEntryKind::Dir,
                mode: 0o755,
                mtime: 1_700_000_000,
                data: Vec::new(),
            },
            ArchiveEntry {
                path: "proj/hello.txt".into(),
                kind: ArchiveEntryKind::File,
                mode: 0o644,
                mtime: 1_700_000_001,
                data: b"Hello NekoTerm SFTP archive!\n".to_vec(),
            },
            ArchiveEntry {
                path: "proj/empty.bin".into(),
                kind: ArchiveEntryKind::File,
                mode: 0o600,
                mtime: 1_700_000_002,
                data: Vec::new(),
            },
        ];

        let tar = write_ustar(&entries).expect("write ustar");
        let back = read_ustar(&tar, MAX_ARCHIVE_ENTRIES, MAX_ARCHIVE_UNCOMPRESSED_BYTES)
            .expect("read ustar");
        assert_eq!(back, entries);

        let gz = compress_tar_gz(&entries).expect("compress");
        let back_gz = decompress_tar_gz(&gz, MAX_ARCHIVE_ENTRIES, MAX_ARCHIVE_UNCOMPRESSED_BYTES)
            .expect("decompress");
        assert_eq!(back_gz, entries);
    }

    #[test]
    fn rejects_path_traversal_absolute_paths_and_control_bytes() {
        for bad in [
            "../evil",
            "a/../../etc/passwd",
            "/etc/passwd",
            "\\windows\\system32",
            "a\\b",
            "C:/evil.txt",
            "bad\0name",
            "bad\nname",
            "",
            ".",
            "/",
        ] {
            assert!(
                validate_archive_rel_path(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }

        // Also rejected when embedded directly in a raw tar header.
        for bad in ["../escape.txt", "/etc/shadow", "a/../../b"] {
            let tar = raw_tar_entry_with_type(bad, b'0', b"x");
            assert!(
                read_ustar(&tar, 100, 1024 * 1024).is_err(),
                "tar with {bad:?} must fail"
            );
        }
    }

    #[test]
    fn rejects_symlinks_hardlinks_devices_and_fifos() {
        for (name, flag) in [
            ("hardlink", b'1'),
            ("symlink", b'2'),
            ("char_dev", b'3'),
            ("block_dev", b'4'),
            ("fifo", b'6'),
        ] {
            let tar = raw_tar_entry_with_type("safe/name", flag, b"");
            let err =
                read_ustar(&tar, 100, 1024 * 1024).expect_err(&format!("{name} must be rejected"));
            assert!(err.contains("not permitted"), "{name}: {err}");
        }
    }

    #[test]
    fn rejects_decompression_bomb_and_excess_entries() {
        // Build a 1 MiB zero-filled file inside a tiny .tar.gz and enforce a 64 KiB cap.
        let bomb_entry = ArchiveEntry {
            path: "zeros.bin".into(),
            kind: ArchiveEntryKind::File,
            mode: 0o644,
            mtime: 0,
            data: vec![0u8; 1024 * 1024],
        };
        let gz = compress_tar_gz(&[bomb_entry]).expect("compress bomb");
        assert!(gz.len() < 4096, "gzip of 1 MiB zeros is tiny: {}", gz.len());
        let err = decompress_tar_gz(&gz, 100, 64 * 1024).expect_err("must reject over cap");
        assert!(err.contains("safety cap"), "{err}");

        // Entry count cap.
        let many: Vec<ArchiveEntry> = (0..5)
            .map(|i| ArchiveEntry {
                path: format!("f{i}.txt"),
                kind: ArchiveEntryKind::File,
                mode: 0o644,
                mtime: 0,
                data: b"x".to_vec(),
            })
            .collect();
        let tar = write_ustar(&many).expect("write");
        let err = read_ustar(&tar, 3, 1024 * 1024).expect_err("entry cap");
        assert!(err.contains("safety cap"), "{err}");
    }

    #[test]
    fn recognizes_supported_archive_extensions() {
        assert!(is_archive_name(b"backup.tar.gz"));
        assert!(is_archive_name(b"BACKUP.TGZ"));
        assert!(is_archive_name(b"data.tar"));
        assert!(!is_archive_name(b"notes.txt"));
        assert!(!is_archive_name(b"archive.zip"));
    }

    #[test]
    fn truncated_200mib_claim_fails_without_preallocation_dos() {
        let mut hdr = [0u8; TAR_BLOCK];
        hdr[..8].copy_from_slice(b"huge.bin");
        write_octal(&mut hdr[100..108], 0o644).unwrap();
        write_octal(&mut hdr[108..116], 0).unwrap();
        write_octal(&mut hdr[116..124], 0).unwrap();
        write_octal(&mut hdr[124..136], 200 * 1024 * 1024).unwrap();
        write_octal(&mut hdr[136..148], 0).unwrap();
        hdr[148..156].fill(b' ');
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let cksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        hdr[148..156].copy_from_slice(format!("{cksum:06o}\0 ").as_bytes());

        let err = read_ustar(&hdr, MAX_ARCHIVE_ENTRIES, MAX_ARCHIVE_UNCOMPRESSED_BYTES)
            .expect_err("truncated 200 MiB claim must fail cleanly");
        assert!(err.contains("truncated"), "{err}");
    }

    #[test]
    fn gnu_ustar_magic_ignores_prefix_pax_rejected_root_dot_skipped_and_octal_strict() {
        // 1. GNU tar magic ("ustar  \0") with non-zero bytes in 345..500 must NOT treat them as prefix.
        let mut hdr = [0u8; TAR_BLOCK];
        hdr[..9].copy_from_slice(b"plain.txt");
        write_octal(&mut hdr[100..108], 0o644).unwrap();
        write_octal(&mut hdr[108..116], 0).unwrap();
        write_octal(&mut hdr[116..124], 0).unwrap();
        write_octal(&mut hdr[124..136], 0).unwrap();
        write_octal(&mut hdr[136..148], 0).unwrap();
        hdr[148..156].fill(b' ');
        hdr[156] = b'0';
        hdr[257..265].copy_from_slice(b"ustar  \0");
        hdr[345..357].copy_from_slice(b"14567012345\0");
        let cksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        hdr[148..156].copy_from_slice(format!("{cksum:06o}\0 ").as_bytes());
        let mut tar = hdr.to_vec();
        tar.resize(tar.len() + TAR_BLOCK * 2, 0);
        let entries = read_ustar(&tar, 100, 1024 * 1024).expect("gnu tar header");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "plain.txt");

        // 2. PAX extended headers ('x' and 'g') fail closed.
        for flag in *b"xg" {
            let pax = raw_tar_entry_with_type("PaxHeader/file", flag, b"12 path=a\n");
            let err = read_ustar(&pax, 100, 1024 * 1024).expect_err("PAX rejected");
            assert!(err.contains("PAX"), "{err}");
        }

        // 3. Benign root directory "./" (from `tar -czf out.tar.gz .`) is skipped without error.
        let mut dot_and_file = raw_tar_entry_with_type("./", b'5', b"");
        dot_and_file.truncate(TAR_BLOCK);
        dot_and_file.extend_from_slice(&raw_tar_entry_with_type("./hello.txt", b'0', b"hi"));
        let entries = read_ustar(&dot_and_file, 100, 1024 * 1024).expect("dot dir skipped");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "hello.txt");
        assert_eq!(entries[0].data, b"hi");

        // 4. Strict octal parsing rejects "+10" and post-NUL junk.
        assert_eq!(parse_octal(b"0000644\0").unwrap(), 0o644);
        assert_eq!(parse_octal(b"  755 \0 ").unwrap(), 0o755);
        assert!(parse_octal(b"+10\0").is_err());
        assert!(parse_octal(b"-10\0").is_err());
        assert!(parse_octal(b"00010\0junk").is_err());
        assert!(parse_octal(b"00088\0").is_err());
    }
}
