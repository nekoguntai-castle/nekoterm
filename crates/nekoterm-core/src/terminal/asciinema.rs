//! Pure, bounded asciinema v2 (`.cast`) recorder and snapshot exporter.
//!
//! Format: Newline-delimited JSON (NDJSON):
//! * Line 1: `{"version":2,"width":<cols>,"height":<rows>,"timestamp":<unix_secs>}`
//! * Events: `[<elapsed_secs>, "o", <utf8_output>]` and `[<elapsed_secs>, "r", "<cols>x<rows>"]`
//!
//! Security & privacy invariants:
//! * **Output-only**: stdin (`"i"`) events are never recorded.
//! * **Secret suppression**: output is paused/redacted while terminal echo is off (`echo_off`) or
//!   a password/passphrase/passcode prompt is detected on the current unfinished output line.
//! * **Bounded**: total `.cast` buffer is capped at [`MAX_CAST_BYTES`] (64 MiB).
//! * **Private atomic writes**: [`write_cast_atomic`] creates an owner-only (`0600` on Unix /
//!   protected DACL on Windows) temp file without following symlinks and renames atomically.

use crate::log::strip::Utf8Clean;
use std::collections::hash_map::RandomState;
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Maximum serialized `.cast` size per recording/export (64 MiB).
pub const MAX_CAST_BYTES: usize = 64 * 1024 * 1024;
/// Marker emitted once per redacted stretch.
pub const REDACTED_NOTICE: &str = "[redacted]\r\n";

const PROMPT_TAIL_MAX: usize = 160;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PromptEsc {
    #[default]
    Ground,
    Escape,
    Csi,
    Str,
    StrEsc,
}

/// Lightweight ANSI-stripping tail tracker for detecting password prompts in output streams.
#[derive(Debug, Default)]
struct PromptTail {
    line: Vec<u8>,
    esc: PromptEsc,
    prompt_active: bool,
}

impl PromptTail {
    /// Feed bytes up to a line boundary or password-prompt detection.
    /// Returns `(saw_prompt_now, ends_line)` helper info per segment.
    fn feed_byte(&mut self, b: u8) -> (bool, bool) {
        match self.esc {
            PromptEsc::Ground => match b {
                0x1b => {
                    self.esc = PromptEsc::Escape;
                    (false, false)
                }
                b'\r' | b'\n' => {
                    self.line.clear();
                    self.prompt_active = false;
                    (false, true)
                }
                0x08 => {
                    self.line.pop();
                    (false, false)
                }
                b if b < 0x20 && b != b'\t' => (false, false),
                0x7f => (false, false),
                b => {
                    if self.line.len() >= PROMPT_TAIL_MAX {
                        let drop_n = self.line.len() - PROMPT_TAIL_MAX / 2;
                        self.line.drain(..drop_n);
                    }
                    self.line.push(b);
                    let just_triggered = !self.prompt_active && has_secret_word(&self.line);
                    if just_triggered {
                        self.prompt_active = true;
                    }
                    (just_triggered, false)
                }
            },
            PromptEsc::Escape => {
                self.esc = match b {
                    b'[' => PromptEsc::Csi,
                    b']' | b'P' | b'X' | b'^' | b'_' => PromptEsc::Str,
                    0x1b => PromptEsc::Escape,
                    _ => PromptEsc::Ground,
                };
                (false, false)
            }
            PromptEsc::Csi => {
                if (0x40..=0x7e).contains(&b) {
                    self.esc = PromptEsc::Ground;
                } else if b == 0x1b {
                    self.esc = PromptEsc::Escape;
                }
                (false, false)
            }
            PromptEsc::Str => {
                match b {
                    0x07 | 0x18 | 0x1a => self.esc = PromptEsc::Ground,
                    0x1b => self.esc = PromptEsc::StrEsc,
                    _ => {}
                }
                (false, false)
            }
            PromptEsc::StrEsc => {
                if b == b'\\' {
                    self.esc = PromptEsc::Ground;
                } else if b == 0x1b {
                    self.esc = PromptEsc::Escape;
                } else {
                    self.esc = PromptEsc::Ground;
                }
                (false, false)
            }
        }
    }
}

fn has_secret_word(line: &[u8]) -> bool {
    let lower = line.to_ascii_lowercase();
    ["password", "passphrase", "passcode", "passwd"]
        .iter()
        .any(|w| lower.windows(w.len()).any(|win| win == w.as_bytes()))
}

/// Bounded in-memory asciinema v2 `.cast` recorder.
pub struct AsciinemaRecorder {
    started_at: Instant,
    last_elapsed: Duration,
    buf: Vec<u8>,
    utf8: Utf8Clean,
    tail: PromptTail,
    in_hidden_stretch: bool,
    capped: bool,
    cols: u16,
    rows: u16,
}

impl AsciinemaRecorder {
    /// Start a new recording for a terminal of `cols` x `rows`.
    pub fn start(cols: u16, rows: u16, title: Option<&str>) -> Self {
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self::start_at(cols, rows, unix_secs, title, Instant::now())
    }

    /// Start a new recording with explicit timestamp and monotonic start (for deterministic tests).
    pub fn start_at(
        cols: u16,
        rows: u16,
        unix_secs: u64,
        title: Option<&str>,
        started_at: Instant,
    ) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut buf = Vec::with_capacity(4096);
        append_header(&mut buf, cols, rows, unix_secs, title);
        Self {
            started_at,
            last_elapsed: Duration::ZERO,
            buf,
            utf8: Utf8Clean::new(),
            tail: PromptTail::default(),
            in_hidden_stretch: false,
            capped: false,
            cols,
            rows,
        }
    }

    pub fn byte_len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_capped(&self) -> bool {
        self.capped
    }

    fn elapsed(&mut self, now: Instant) -> Duration {
        let e = now.saturating_duration_since(self.started_at);
        if e > self.last_elapsed {
            self.last_elapsed = e;
        }
        self.last_elapsed
    }

    /// Record an output chunk at `now`.
    /// When `echo_off` is true or a password prompt was seen on the current unfinished line,
    /// output is suppressed and a single `[redacted]` marker is recorded per stretch.
    /// Returns `true` if this call hit the [`MAX_CAST_BYTES`] cap for the first time.
    pub fn record_output(&mut self, data: &[u8], echo_off: bool, now: Instant) -> bool {
        if self.capped || data.is_empty() {
            return false;
        }
        let elapsed = self.elapsed(now);
        // Fast path: when echo is on, no password prompt is active, we're in ground state, neither
        // the buffered line tail nor the chunk contains 'p'/'P', and the chunk contains no ESC,
        // CR, LF, backspace, or control chars, it cannot change prompt state.
        let fast_clean = !echo_off
            && !self.tail.prompt_active
            && self.tail.esc == PromptEsc::Ground
            && !self.tail.line.iter().any(|&b| b == b'p' || b == b'P')
            && memchr::memchr3(0x1b, b'\r', b'\n', data).is_none()
            && memchr::memchr3(b'p', b'P', 0x08, data).is_none()
            && !data.iter().any(|&b| b < 0x20 || b == 0x7f);
        if fast_clean {
            self.in_hidden_stretch = false;
            if data.len() >= PROMPT_TAIL_MAX {
                let tail_start = data.len() - PROMPT_TAIL_MAX;
                self.tail.line.clear();
                self.tail.line.extend_from_slice(&data[tail_start..]);
            } else {
                let total = self.tail.line.len() + data.len();
                if total > PROMPT_TAIL_MAX {
                    let drop_n = total - PROMPT_TAIL_MAX;
                    let keep = self.tail.line.len().saturating_sub(drop_n);
                    if keep == 0 {
                        self.tail.line.clear();
                    } else {
                        let start = self.tail.line.len() - keep;
                        self.tail.line.drain(..start);
                    }
                }
                self.tail.line.extend_from_slice(data);
            }
            let mut clean = Vec::with_capacity(data.len());
            self.utf8.feed(data, &mut clean);
            if !clean.is_empty() {
                let text = String::from_utf8_lossy(&clean);
                if !self.push_event(elapsed, "o", &text) {
                    return true;
                }
            }
            return false;
        }

        let mut visible = Vec::with_capacity(data.len());

        for &b in data {
            let was_prompt = self.tail.prompt_active;
            let (just_triggered, ended_line) = self.tail.feed_byte(b);
            if echo_off {
                if !self.in_hidden_stretch {
                    self.in_hidden_stretch = true;
                    if self.flush_visible(&mut visible, elapsed)
                        || !self.push_event(elapsed, "o", REDACTED_NOTICE)
                    {
                        return true;
                    }
                }
                continue;
            }
            if ended_line {
                self.in_hidden_stretch = false;
                visible.push(b);
                continue;
            }
            if was_prompt && !just_triggered {
                if !self.in_hidden_stretch {
                    self.in_hidden_stretch = true;
                    if self.flush_visible(&mut visible, elapsed)
                        || !self.push_event(elapsed, "o", REDACTED_NOTICE)
                    {
                        return true;
                    }
                }
                continue;
            }
            self.in_hidden_stretch = false;
            visible.push(b);
        }

        self.flush_visible(&mut visible, elapsed)
    }

    fn flush_visible(&mut self, visible: &mut Vec<u8>, elapsed: Duration) -> bool {
        if visible.is_empty() {
            return false;
        }
        let mut clean = Vec::with_capacity(visible.len());
        self.utf8.feed(visible, &mut clean);
        visible.clear();
        if !clean.is_empty() {
            let text = String::from_utf8_lossy(&clean);
            if !self.push_event(elapsed, "o", &text) {
                return true;
            }
        }
        false
    }

    /// Record a terminal resize event (`"r"`, `"WxH"`).
    pub fn record_resize(&mut self, cols: u16, rows: u16, now: Instant) -> bool {
        let (cols, rows) = (cols.max(1), rows.max(1));
        if (cols, rows) == (self.cols, self.rows) || self.capped {
            return false;
        }
        self.cols = cols;
        self.rows = rows;
        let elapsed = self.elapsed(now);
        let dim = format!("{cols}x{rows}");
        !self.push_event(elapsed, "r", &dim)
    }

    fn push_event(&mut self, elapsed: Duration, kind: &str, payload: &str) -> bool {
        let mut line = Vec::with_capacity(payload.len() + 32);
        append_event(&mut line, elapsed, kind, payload);
        if self.buf.len().saturating_add(line.len()) > MAX_CAST_BYTES {
            self.capped = true;
            return false;
        }
        self.buf.extend_from_slice(&line);
        true
    }

    /// Finalize the recording and return the complete `.cast` v2 NDJSON bytes.
    pub fn finish(mut self) -> Vec<u8> {
        if !self.capped {
            let mut trailing = Vec::new();
            self.utf8.finish(&mut trailing);
            if !trailing.is_empty() {
                let text = String::from_utf8_lossy(&trailing);
                let _ = self.push_event(self.last_elapsed, "o", &text);
            }
        }
        self.buf
    }
}

/// Streaming `.cast` v2 snapshot builder that JSON-escapes lines directly into a bounded buffer.
pub struct SnapshotWriter {
    buf: Vec<u8>,
    end_limit: usize,
    started_event: bool,
    full: bool,
}

impl SnapshotWriter {
    /// Start a `.cast` snapshot writer capped at [`MAX_CAST_BYTES`].
    pub fn new(
        cols: u16,
        rows: u16,
        unix_secs: u64,
        title: Option<&str>,
        est_bytes: usize,
    ) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let mut buf = Vec::with_capacity(est_bytes.saturating_add(256).min(MAX_CAST_BYTES));
        append_header(&mut buf, cols, rows, unix_secs, title);
        let end_limit = MAX_CAST_BYTES.saturating_sub(3);
        Self {
            buf,
            end_limit,
            started_event: false,
            full: false,
        }
    }

    fn ensure_event_started(&mut self) -> bool {
        if self.started_event {
            return !self.full;
        }
        const PREFIX: &[u8] = b"[0.000000,\"o\",\"";
        if self.buf.len().saturating_add(PREFIX.len()) > self.end_limit {
            self.full = true;
            return false;
        }
        self.buf.extend_from_slice(PREFIX);
        self.started_event = true;
        true
    }

    /// Append one line (normalizing LF/CRLF to `\r\n`) up to the remaining budget.
    /// Returns `false` if the budget was reached.
    pub fn push_line(&mut self, line: &str, trailing_crlf: bool) -> bool {
        if self.full || !self.ensure_event_started() {
            return false;
        }
        let mut chars = line.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
                if !self.push_crlf() {
                    return false;
                }
            } else if ch == '\n' {
                if !self.push_crlf() {
                    return false;
                }
            } else if !append_json_char_bounded(&mut self.buf, ch, self.end_limit) {
                self.full = true;
                return false;
            }
        }
        if trailing_crlf && !self.push_crlf() {
            return false;
        }
        true
    }

    fn push_crlf(&mut self) -> bool {
        const CRLF_ESC: &[u8] = b"\\r\\n";
        if self.buf.len().saturating_add(CRLF_ESC.len()) > self.end_limit {
            self.full = true;
            return false;
        }
        self.buf.extend_from_slice(CRLF_ESC);
        true
    }

    /// Finalize the snapshot `.cast` v2 NDJSON bytes.
    pub fn finish(mut self) -> Vec<u8> {
        if self.started_event {
            self.buf.extend_from_slice(b"\"]\n");
        }
        self.buf
    }
}

/// Export a terminal text snapshot (scrollback + visible screen) as a valid `.cast` v2 file.
pub fn export_snapshot(
    text: &str,
    cols: u16,
    rows: u16,
    unix_secs: u64,
    title: Option<&str>,
) -> Vec<u8> {
    let mut w = SnapshotWriter::new(cols, rows, unix_secs, title, text.len());
    if !text.is_empty() {
        w.push_line(text, false);
    }
    w.finish()
}

fn append_json_char_bounded(buf: &mut Vec<u8>, ch: char, end_limit: usize) -> bool {
    let mut utf8_tmp = [0u8; 4];
    let escaped_tmp: [u8; 6];
    let bytes: &[u8] = match ch {
        '"' => b"\\\"",
        '\\' => b"\\\\",
        '\x08' => b"\\b",
        '\x0c' => b"\\f",
        '\n' => b"\\n",
        '\r' => b"\\r",
        '\t' => b"\\t",
        c if (c as u32) < 0x20 => {
            let b = c as u32;
            let hex = b"0123456789abcdef";
            escaped_tmp = [
                b'\\',
                b'u',
                b'0',
                b'0',
                hex[((b >> 4) & 0xf) as usize],
                hex[(b & 0xf) as usize],
            ];
            &escaped_tmp
        }
        c => c.encode_utf8(&mut utf8_tmp).as_bytes(),
    };
    if buf.len().saturating_add(bytes.len()) > end_limit {
        return false;
    }
    buf.extend_from_slice(bytes);
    true
}

fn append_header(buf: &mut Vec<u8>, cols: u16, rows: u16, unix_secs: u64, title: Option<&str>) {
    buf.extend_from_slice(
        format!("{{\"version\":2,\"width\":{cols},\"height\":{rows},\"timestamp\":{unix_secs}")
            .as_bytes(),
    );
    if let Some(t) = title.filter(|t| !t.is_empty()) {
        buf.extend_from_slice(b",\"title\":");
        append_json_str(buf, t);
    }
    buf.extend_from_slice(b"}\n");
}

fn append_event(buf: &mut Vec<u8>, elapsed: Duration, kind: &str, data: &str) {
    let secs = elapsed.as_secs_f64();
    buf.extend_from_slice(format!("[{secs:.6},").as_bytes());
    append_json_str(buf, kind);
    buf.push(b',');
    append_json_str(buf, data);
    buf.extend_from_slice(b"]\n");
}

fn append_json_str(buf: &mut Vec<u8>, s: &str) {
    buf.push(b'"');
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: Option<&[u8]> = match b {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            0x08 => Some(b"\\b"),
            0x0c => Some(b"\\f"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            0..=0x1f => None,
            _ => continue,
        };
        if i > start {
            buf.extend_from_slice(&bytes[start..i]);
        }
        if let Some(seq) = esc {
            buf.extend_from_slice(seq);
        } else {
            buf.extend_from_slice(format!("\\u{b:04x}").as_bytes());
        }
        start = i + 1;
    }
    if start < bytes.len() {
        buf.extend_from_slice(&bytes[start..]);
    }
    buf.push(b'"');
}

/// Atomically write `.cast` bytes to `path` with owner-only permissions (`0600` on Unix,
/// protected DACL on Windows). Refuses symlinks and non-regular destinations.
pub fn write_cast_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            if m.file_type().is_symlink() || !m.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to write to a symlink or non-regular file",
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid target path"))?;

    let (mut tmp, tmp_path) = create_unique_private_temp(parent, file_name)?;
    let res = (|| -> io::Result<()> {
        crate::platform::restrict_file(&tmp_path)?;
        tmp.write_all(bytes)?;
        tmp.flush()?;
        tmp.sync_all()?;
        drop(tmp);
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    res
}

fn create_unique_private_temp(dir: &Path, base: &str) -> io::Result<(File, std::path::PathBuf)> {
    for _ in 0..32 {
        let mut h = RandomState::new().build_hasher();
        h.write_u32(std::process::id());
        let token = format!("{:08x}", h.finish() & 0xffff_ffff);
        let tmp_path = dir.join(format!(".{base}.{token}.tmp"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        crate::platform::private_file(&mut opts);
        match opts.open(&tmp_path) {
            Ok(f) => return Ok((f, tmp_path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create temporary cast file",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cast_header_output_and_resize_events_are_valid_ndjson() {
        let t0 = Instant::now();
        let mut rec = AsciinemaRecorder::start_at(80, 24, 1_700_000_000, Some("demo \"box\""), t0);
        rec.record_output(b"hello\r\n", false, t0 + Duration::from_millis(500));
        rec.record_resize(100, 30, t0 + Duration::from_millis(1200));
        // Duplicate resize is ignored.
        rec.record_resize(100, 30, t0 + Duration::from_millis(1300));
        let cast = String::from_utf8(rec.finish()).unwrap();
        let lines: Vec<&str> = cast.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            r#"{"version":2,"width":80,"height":24,"timestamp":1700000000,"title":"demo \"box\""}"#
        );
        assert_eq!(lines[1], r#"[0.500000,"o","hello\r\n"]"#);
        assert_eq!(lines[2], r#"[1.200000,"r","100x30"]"#);
        // Never emits "i" input events.
        assert!(!cast.contains(",\"i\","));
    }

    #[test]
    fn password_prompt_and_echo_off_output_are_redacted() {
        let t0 = Instant::now();
        let mut rec = AsciinemaRecorder::start_at(80, 24, 100, None, t0);
        rec.record_output(b"$ sudo id\r\n", false, t0 + Duration::from_millis(10));
        rec.record_output(b"Password: ", false, t0 + Duration::from_millis(20));
        // Even if a server echoes typed bytes after "Password: ", they are redacted.
        rec.record_output(b"hunter2", false, t0 + Duration::from_millis(30));
        rec.record_output(b"\r\n", false, t0 + Duration::from_millis(40));
        // Explicit echo_off suppresses echoed secrets too.
        rec.record_output(b"secret-token", true, t0 + Duration::from_millis(50));
        rec.record_output(b"uid=0(root)\r\n", false, t0 + Duration::from_millis(60));

        let cast = String::from_utf8(rec.finish()).unwrap();
        assert!(!cast.contains("hunter2"), "password echo leaked: {cast}");
        assert!(
            !cast.contains("secret-token"),
            "echo_off text leaked: {cast}"
        );
        assert!(
            cast.contains("[redacted]"),
            "redacted marker missing: {cast}"
        );
        assert!(
            cast.contains("uid=0(root)"),
            "subsequent output should resume: {cast}"
        );
    }

    #[test]
    fn split_utf8_across_chunks_is_preserved() {
        let t0 = Instant::now();
        let mut rec = AsciinemaRecorder::start_at(80, 24, 1, None, t0);
        let rocket = "🚀".as_bytes();
        rec.record_output(&rocket[..2], false, t0);
        rec.record_output(&rocket[2..], false, t0 + Duration::from_millis(10));
        let cast = String::from_utf8(rec.finish()).unwrap();
        assert!(cast.contains("🚀"), "{cast}");
        assert!(!cast.contains('\u{FFFD}'), "{cast}");
    }

    #[test]
    fn recording_stops_at_max_cast_bytes_cap() {
        let t0 = Instant::now();
        let mut rec = AsciinemaRecorder::start_at(80, 24, 1, None, t0);
        let chunk = vec![b'a'; 1024 * 1024];
        let mut capped_hit = false;
        for i in 0..70 {
            if rec.record_output(&chunk, false, t0 + Duration::from_millis(i)) {
                capped_hit = true;
                break;
            }
        }
        assert!(capped_hit);
        assert!(rec.is_capped());
        let bytes = rec.finish();
        assert!(bytes.len() <= MAX_CAST_BYTES);
    }

    #[test]
    fn snapshot_export_and_atomic_owner_only_write() {
        let data = export_snapshot("line1\nline2", 80, 24, 42, None);
        let text = String::from_utf8(data.clone()).unwrap();
        assert!(text.starts_with(r#"{"version":2,"width":80,"height":24,"timestamp":42}"#));
        assert!(text.contains(r#"[0.000000,"o","line1\r\nline2"]"#));

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("demo.cast");
        write_cast_atomic(&target, &data).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), data);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "cast file must be owner-only 0600");

            let link = dir.path().join("link.cast");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(
                write_cast_atomic(&link, b"x").is_err(),
                "symlinks must be refused"
            );
        }
    }

    #[test]
    fn split_chunk_password_prompt_and_redacted_marker_ordering() {
        // Finding 5a: split chunk "Pass" + "word: hunter2" must never leak hunter2.
        let t0 = Instant::now();
        let mut rec = AsciinemaRecorder::start_at(80, 24, 100, None, t0);
        rec.record_output(b"Pass", false, t0 + Duration::from_millis(10));
        rec.record_output(b"word: hunter2\r\n", false, t0 + Duration::from_millis(20));
        let cast = String::from_utf8(rec.finish()).unwrap();
        assert!(
            !cast.contains("hunter2"),
            "split-chunk password leaked via fast_clean: {cast}"
        );
        assert!(cast.contains("[redacted]"), "{cast}");

        // Finding 5b: single-chunk "Password: secret\r\nok\r\n" emits [redacted] BEFORE "ok\r\n".
        let mut rec2 = AsciinemaRecorder::start_at(80, 24, 100, None, t0);
        rec2.record_output(
            b"Password: secret\r\nok\r\n",
            false,
            t0 + Duration::from_millis(10),
        );
        let cast2 = String::from_utf8(rec2.finish()).unwrap();
        assert!(!cast2.contains("secret"), "{cast2}");
        let red_idx = cast2.find("[redacted]").expect("missing [redacted]");
        let ok_idx = cast2.find("ok").expect("missing ok");
        assert!(
            red_idx < ok_idx,
            "[redacted] must appear before ok: {cast2}"
        );
    }

    #[test]
    fn oversized_escaped_snapshot_truncates_into_valid_nonempty_cast() {
        // Finding 6: snapshot > MAX_CAST_BYTES full of JSON-escaped chars produces a valid non-empty
        // .cast file <= MAX_CAST_BYTES.
        let pattern = "\"\n";
        let big = pattern.repeat(MAX_CAST_BYTES / 2 + 10_000);
        let data = export_snapshot(&big, 80, 24, 42, None);
        assert!(data.len() <= MAX_CAST_BYTES);
        let text = String::from_utf8(data).expect("valid utf-8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "must contain header + truncated output event"
        );
        assert!(lines[0].starts_with(r#"{"version":2,"#));
        assert!(lines[1].starts_with(r#"[0.000000,"o",""#));
        assert!(lines[1].ends_with(r#""]"#));
        assert!(lines[1].len() > 1_000_000, "output event must not be empty");
    }
}
