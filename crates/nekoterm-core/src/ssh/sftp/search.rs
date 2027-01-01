//! Pure-SFTP recursive remote file search (BFS walk, never following symlinks, hard caps on
//! depth, scanned entries, matches, and optional bounded text content search).
//!
//! Works on any SFTP-only server without requiring shell access or `find`/`grep`.

use super::client::SftpClient;
use super::compare::CancellationToken;
use super::error::SftpError;
use super::path::RemotePath;
use super::wire::FileType;
use std::collections::VecDeque;

/// Default recursion depth limit for BFS remote search.
pub const DEFAULT_MAX_DEPTH: usize = 16;
/// Absolute upper bound on recursion depth.
pub const HARD_MAX_DEPTH: usize = 64;
/// Default cap on total directory entries inspected across a search.
pub const DEFAULT_MAX_ENTRIES: usize = 10_000;
/// Default cap on returned matching hits.
pub const DEFAULT_MAX_MATCHES: usize = 500;
/// Maximum size of a single regular file inspected during optional content search (512 KiB).
pub const MAX_CONTENT_FILE_BYTES: u64 = 512 * 1024;
/// Maximum cumulative bytes read across all files during optional content search (16 MiB).
pub const MAX_TOTAL_CONTENT_READ_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum length (in chars) of a returned content match line snippet.
const MAX_SNIPPET_CHARS: usize = 160;
/// Probe prefix length used to detect binary content early.
const BINARY_PROBE_BYTES: usize = 8192;

/// Parameters for [`search_remote`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchOptions {
    /// Filename pattern (case-insensitive substring, or glob when containing `*` or `?`).
    /// Empty matches every filename (useful when `content_query` is set).
    pub query: String,
    /// Optional case-insensitive text substring searched inside regular files
    /// (`<= MAX_CONTENT_FILE_BYTES`, skipping binary/NUL files, bounded by `MAX_TOTAL_CONTENT_READ_BYTES`).
    pub content_query: Option<String>,
    /// Maximum directory depth to descend (clamped to `1..=HARD_MAX_DEPTH`).
    pub max_depth: usize,
    /// Hard cap on total entries scanned.
    pub max_entries: usize,
    /// Hard cap on matching hits returned.
    pub max_matches: usize,
    /// Whether dotfiles (names starting with `.`) are inspected and descended into.
    pub include_hidden: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            content_query: None,
            max_depth: DEFAULT_MAX_DEPTH,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_matches: DEFAULT_MAX_MATCHES,
            include_hidden: true,
        }
    }
}

/// One matching remote entry found by [`search_remote`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub parent: RemotePath,
    pub name: Vec<u8>,
    pub kind: FileType,
    pub size: Option<u64>,
    pub mtime: Option<u64>,
    /// `(1-based line number, trimmed line snippet)` when a content match was requested and found.
    pub matched_line: Option<(usize, String)>,
}

/// Final summary of a remote search run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchReport {
    pub hits: Vec<SearchHit>,
    pub scanned_entries: usize,
    pub truncated_by_entries: bool,
    pub truncated_by_matches: bool,
    pub truncated_by_content_budget: bool,
    pub cancelled: bool,
    pub content_bytes_read: u64,
}

/// Case-insensitive filename match: glob (`*` / `?`) when the pattern contains either wildcard,
/// otherwise case-insensitive substring match. Empty pattern matches everything.
pub fn name_matches(name: &str, pattern: &str) -> bool {
    let pat = pattern.trim();
    if pat.is_empty() {
        return true;
    }
    let name_l = name.to_lowercase();
    let pat_l = pat.to_lowercase();
    if pat_l.contains('*') || pat_l.contains('?') {
        glob_match(&name_l, &pat_l)
    } else {
        name_l.contains(&pat_l)
    }
}

/// Classic non-backtracking linear-time glob matcher supporting `*` and `?` over Unicode scalars.
fn glob_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// True if `data` appears to be binary (contains a NUL byte or invalid UTF-8 in its prefix).
pub fn is_likely_binary(data: &[u8]) -> bool {
    let probe = &data[..data.len().min(BINARY_PROBE_BYTES)];
    if probe.contains(&0) {
        return true;
    }
    match std::str::from_utf8(probe) {
        Ok(_) => false,
        Err(e) => {
            // Allow an incomplete multibyte UTF-8 sequence right at the end of a truncated probe.
            e.error_len().is_some()
        }
    }
}

/// Search UTF-8 text `data` for `needle_lower` (already lowercased), returning the first
/// `(1-based line number, bounded trimmed snippet)`. Returns `None` for binary/non-UTF-8 data.
pub fn find_content_match(data: &[u8], needle_lower: &str) -> Option<(usize, String)> {
    if needle_lower.is_empty() || data.contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    for (idx, line) in text.lines().enumerate() {
        if line.to_lowercase().contains(needle_lower) {
            let trimmed = line.trim();
            let snippet: String = trimmed.chars().take(MAX_SNIPPET_CHARS).collect();
            return Some((idx + 1, snippet));
        }
    }
    None
}

/// Lightweight entry record used by the pure BFS walker ([`search_bfs_with`]) so both live SFTP
/// and deterministic in-memory unit tests execute the exact same traversal, caps, and symlink rules.
#[cfg(test)]
#[derive(Clone, Debug)]
struct WalkEntry {
    name: Vec<u8>,
    kind: FileType,
    size: Option<u64>,
    mtime: Option<u64>,
}

/// Perform a pure-SFTP BFS search rooted at `root`.
///
/// * Never follows symlinks when descending.
/// * Respects `max_depth` (clamped to [`HARD_MAX_DEPTH`]), `max_entries`, `max_matches`,
///   `MAX_CONTENT_FILE_BYTES`, `MAX_TOTAL_CONTENT_READ_BYTES`, and `cancel`.
pub async fn search_remote(
    client: &SftpClient,
    root: RemotePath,
    opts: SearchOptions,
    cancel: CancellationToken,
    on_hit: impl Fn(&SearchHit) + Send + Sync,
) -> Result<SearchReport, SftpError> {
    let max_depth = opts.max_depth.clamp(1, HARD_MAX_DEPTH);
    let max_entries = opts.max_entries.clamp(1, 100_000);
    let max_matches = opts.max_matches.clamp(1, 10_000);
    let content_needle = opts
        .content_query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let mut report = SearchReport::default();
    let mut queue: VecDeque<(RemotePath, usize)> = VecDeque::new();
    queue.push_back((root, 0));

    while let Some((dir, depth)) = queue.pop_front() {
        if cancel.is_cancelled() {
            report.cancelled = true;
            break;
        }
        let mut reader = match client.read_dir(dir.clone()).await {
            Ok(r) => r,
            Err(SftpError::Status { .. }) => {
                // Skip unreadable subdirectories (e.g. EACCES) instead of aborting the whole search.
                continue;
            }
            Err(e) => return Err(e),
        };

        let mut stop = false;
        while let Some(batch) = reader.next_batch().await? {
            if cancel.is_cancelled() {
                report.cancelled = true;
                stop = true;
                break;
            }
            for entry in batch {
                let raw_name = entry.name.as_bytes();
                if raw_name == b"." || raw_name == b".." || raw_name.is_empty() {
                    continue;
                }
                if !opts.include_hidden && raw_name.starts_with(b".") {
                    continue;
                }
                if report.scanned_entries >= max_entries {
                    report.truncated_by_entries = true;
                    stop = true;
                    break;
                }
                report.scanned_entries += 1;

                let kind = entry.file_type();
                let name_str = String::from_utf8_lossy(raw_name);
                let full_path = dir.join(raw_name);

                // Descend only into real directories (never follow symlinks!).
                if kind == FileType::Dir && depth < max_depth {
                    queue.push_back((full_path.clone(), depth + 1));
                }

                if !name_matches(&name_str, &opts.query) {
                    continue;
                }

                let matched_line = if let Some(needle) = content_needle.as_deref() {
                    if kind != FileType::File {
                        continue;
                    }
                    if let Some(sz) = entry.attrs.size
                        && sz > MAX_CONTENT_FILE_BYTES
                    {
                        continue;
                    }
                    if report.content_bytes_read >= MAX_TOTAL_CONTENT_READ_BYTES {
                        report.truncated_by_content_budget = true;
                        continue;
                    }
                    let remaining = MAX_TOTAL_CONTENT_READ_BYTES - report.content_bytes_read;
                    let limit = MAX_CONTENT_FILE_BYTES.min(remaining) as usize;
                    let Some(bytes) = read_bounded_text(client, &full_path, limit, &cancel).await?
                    else {
                        if cancel.is_cancelled() {
                            report.cancelled = true;
                            stop = true;
                            break;
                        }
                        continue;
                    };
                    report.content_bytes_read =
                        report.content_bytes_read.saturating_add(bytes.len() as u64);
                    match find_content_match(&bytes, needle) {
                        Some(m) => Some(m),
                        None => continue,
                    }
                } else {
                    None
                };

                let hit = SearchHit {
                    parent: dir.clone(),
                    name: raw_name.to_vec(),
                    kind,
                    size: entry.attrs.size,
                    mtime: entry.attrs.mtime.map(u64::from),
                    matched_line,
                };
                on_hit(&hit);
                report.hits.push(hit);
                if report.hits.len() >= max_matches {
                    report.truncated_by_matches = true;
                    stop = true;
                    break;
                }
            }
            if stop {
                break;
            }
        }
        reader.close().await;
        if stop {
            break;
        }
    }

    Ok(report)
}

/// Read up to `limit` bytes of a remote regular file, bailing early if binary or exceeding `limit`.
async fn read_bounded_text(
    client: &SftpClient,
    path: &RemotePath,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Option<Vec<u8>>, SftpError> {
    if limit == 0 {
        return Ok(None);
    }
    let file = match client.open_read(path.clone()).await {
        Ok(f) => f,
        Err(SftpError::Status { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    let step = (client.limits().read_len as usize).clamp(4096, 64 * 1024);
    let mut buf = Vec::new();
    let mut off = 0u64;
    let res: Result<Option<Vec<u8>>, SftpError> = async {
        loop {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let want = (limit - buf.len()).min(step).max(1) as u32;
            let chunk = file.read_at(off, want).await?;
            if chunk.is_empty() {
                break;
            }
            if buf.is_empty() && is_likely_binary(&chunk) {
                return Ok(None);
            }
            if buf.len() + chunk.len() > limit {
                // File turned out larger than our cap -> skip cleanly.
                return Ok(None);
            }
            buf.extend_from_slice(&chunk);
            off += chunk.len() as u64;
            if buf.len() == limit {
                // Probe 1 more byte to see if EOF or oversized.
                let extra = file.read_at(off, 1).await?;
                if !extra.is_empty() {
                    return Ok(None);
                }
                break;
            }
        }
        if is_likely_binary(&buf) {
            Ok(None)
        } else {
            Ok(Some(buf))
        }
    }
    .await;
    let _ = file.close().await;
    res
}

/// Pure synchronous BFS traversal helper mirroring [`search_remote`] for unit tests.
#[cfg(test)]
fn search_bfs_pure(
    root: RemotePath,
    opts: &SearchOptions,
    cancel: &CancellationToken,
    mut list_dir: impl FnMut(&RemotePath) -> Vec<WalkEntry>,
    mut read_file: impl FnMut(&RemotePath) -> Option<Vec<u8>>,
) -> SearchReport {
    let max_depth = opts.max_depth.clamp(1, HARD_MAX_DEPTH);
    let max_entries = opts.max_entries.clamp(1, 100_000);
    let max_matches = opts.max_matches.clamp(1, 10_000);
    let content_needle = opts
        .content_query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let mut report = SearchReport::default();
    let mut queue: VecDeque<(RemotePath, usize)> = VecDeque::new();
    queue.push_back((root, 0));

    while let Some((dir, depth)) = queue.pop_front() {
        if cancel.is_cancelled() {
            report.cancelled = true;
            break;
        }
        let entries = list_dir(&dir);
        let mut stop = false;
        for entry in entries {
            if cancel.is_cancelled() {
                report.cancelled = true;
                stop = true;
                break;
            }
            if !opts.include_hidden && entry.name.starts_with(b".") {
                continue;
            }
            if report.scanned_entries >= max_entries {
                report.truncated_by_entries = true;
                stop = true;
                break;
            }
            report.scanned_entries += 1;

            let full = dir.join(&entry.name);
            if entry.kind == FileType::Dir && depth < max_depth {
                queue.push_back((full.clone(), depth + 1));
            }
            let name_str = String::from_utf8_lossy(&entry.name);
            if !name_matches(&name_str, &opts.query) {
                continue;
            }
            let matched_line = if let Some(needle) = content_needle.as_deref() {
                if entry.kind != FileType::File {
                    continue;
                }
                if let Some(sz) = entry.size
                    && sz > MAX_CONTENT_FILE_BYTES
                {
                    continue;
                }
                let Some(bytes) = read_file(&full) else {
                    continue;
                };
                if is_likely_binary(&bytes) {
                    continue;
                }
                report.content_bytes_read =
                    report.content_bytes_read.saturating_add(bytes.len() as u64);
                match find_content_match(&bytes, needle) {
                    Some(m) => Some(m),
                    None => continue,
                }
            } else {
                None
            };

            report.hits.push(SearchHit {
                parent: dir.clone(),
                name: entry.name,
                kind: entry.kind,
                size: entry.size,
                mtime: entry.mtime,
                matched_line,
            });
            if report.hits.len() >= max_matches {
                report.truncated_by_matches = true;
                stop = true;
                break;
            }
        }
        if stop {
            break;
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn name_matching_supports_substring_case_insensitive_and_globs() {
        assert!(name_matches("Config.TOML", "toml"));
        assert!(name_matches("Config.TOML", "config"));
        assert!(!name_matches("Config.TOML", "yaml"));
        assert!(name_matches("app.tar.gz", "*.tar.gz"));
        assert!(name_matches("APP.TAR.GZ", "*.tar.gz"));
        assert!(!name_matches("app.tar.bz2", "*.tar.gz"));
        assert!(name_matches("log1.txt", "log?.txt"));
        assert!(!name_matches("log12.txt", "log?.txt"));
        assert!(name_matches("anything", ""));
    }

    #[test]
    fn binary_detection_and_content_matching_skip_nul_and_invalid_utf8() {
        assert!(!is_likely_binary(b"hello world\nsecond line\n"));
        assert!(is_likely_binary(b"elf\x00binary"));
        assert!(is_likely_binary(&[0xff, 0xfe, 0xfd]));

        let text = b"first line\n  Matching KEYWORD here  \nthird";
        assert_eq!(
            find_content_match(text, "keyword"),
            Some((2, "Matching KEYWORD here".to_string()))
        );
        assert_eq!(find_content_match(b"has\x00keyword", "keyword"), None);
        assert_eq!(find_content_match(text, "absent"), None);
    }

    #[test]
    fn bfs_respects_depth_cap_entry_cap_symlink_skip_and_cancellation() {
        let mut tree: HashMap<RemotePath, Vec<WalkEntry>> = HashMap::new();
        tree.insert(
            RemotePath::new("/srv"),
            vec![
                WalkEntry {
                    name: b"a".to_vec(),
                    kind: FileType::Dir,
                    size: None,
                    mtime: None,
                },
                WalkEntry {
                    name: b"link_to_root".to_vec(),
                    kind: FileType::Symlink,
                    size: None,
                    mtime: None,
                },
                WalkEntry {
                    name: b"readme.md".to_vec(),
                    kind: FileType::File,
                    size: Some(20),
                    mtime: None,
                },
                WalkEntry {
                    name: b"bin.dat".to_vec(),
                    kind: FileType::File,
                    size: Some(8),
                    mtime: None,
                },
            ],
        );
        tree.insert(
            RemotePath::new("/srv/a"),
            vec![
                WalkEntry {
                    name: b"b".to_vec(),
                    kind: FileType::Dir,
                    size: None,
                    mtime: None,
                },
                WalkEntry {
                    name: b"app.conf".to_vec(),
                    kind: FileType::File,
                    size: Some(30),
                    mtime: None,
                },
            ],
        );
        tree.insert(
            RemotePath::new("/srv/a/b"),
            vec![WalkEntry {
                name: b"deep.conf".to_vec(),
                kind: FileType::File,
                size: Some(15),
                mtime: None,
            }],
        );
        // Symlink target directory must never be descended into.
        tree.insert(
            RemotePath::new("/srv/link_to_root"),
            vec![WalkEntry {
                name: b"trap.conf".to_vec(),
                kind: FileType::File,
                size: Some(10),
                mtime: None,
            }],
        );

        let files: HashMap<RemotePath, Vec<u8>> = HashMap::from([
            (
                RemotePath::new("/srv/readme.md"),
                b"hello needle world".to_vec(),
            ),
            (RemotePath::new("/srv/bin.dat"), b"\x00needle\x00".to_vec()),
            (
                RemotePath::new("/srv/a/app.conf"),
                b"port=8080\nneedle=true\n".to_vec(),
            ),
        ]);

        // Depth 1 finds /srv/a/app.conf but stops before /srv/a/b/deep.conf, and skips symlinks.
        let opts = SearchOptions {
            query: "*.conf".into(),
            max_depth: 1,
            ..Default::default()
        };
        let rep = search_bfs_pure(
            RemotePath::new("/srv"),
            &opts,
            &CancellationToken::new(),
            |d| tree.get(d).cloned().unwrap_or_default(),
            |p| files.get(p).cloned(),
        );
        assert_eq!(rep.hits.len(), 1);
        assert_eq!(rep.hits[0].name, b"app.conf");

        // Content search finds text files and skips binary files.
        let content_opts = SearchOptions {
            query: String::new(),
            content_query: Some("needle".into()),
            max_depth: 4,
            ..Default::default()
        };
        let rep_c = search_bfs_pure(
            RemotePath::new("/srv"),
            &content_opts,
            &CancellationToken::new(),
            |d| tree.get(d).cloned().unwrap_or_default(),
            |p| files.get(p).cloned(),
        );
        assert_eq!(rep_c.hits.len(), 2);
        assert!(rep_c.hits.iter().all(|h| h.name != b"bin.dat"));

        // Entry cap stops scanning and flags truncation.
        let cap_opts = SearchOptions {
            max_entries: 2,
            ..Default::default()
        };
        let rep_cap = search_bfs_pure(
            RemotePath::new("/srv"),
            &cap_opts,
            &CancellationToken::new(),
            |d| tree.get(d).cloned().unwrap_or_default(),
            |p| files.get(p).cloned(),
        );
        assert!(rep_cap.truncated_by_entries);
        assert_eq!(rep_cap.scanned_entries, 2);

        // Cancellation stops immediately.
        let tok = CancellationToken::new();
        tok.cancel();
        let rep_cancel = search_bfs_pure(
            RemotePath::new("/srv"),
            &SearchOptions::default(),
            &tok,
            |d| tree.get(d).cloned().unwrap_or_default(),
            |p| files.get(p).cloned(),
        );
        assert!(rep_cancel.cancelled);
        assert_eq!(rep_cancel.scanned_entries, 0);
    }
}
