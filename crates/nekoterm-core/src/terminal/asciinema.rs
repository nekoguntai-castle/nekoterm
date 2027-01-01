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
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Maximum serialized `.cast` size per recording/export (64 MiB).
pub const MAX_CAST_BYTES: usize = 64 * 1024 * 1024;
/// Maximum `.cast` file size accepted by the replay parser (32 MiB).
pub const MAX_REPLAY_CAST_BYTES: usize = 32 * 1024 * 1024;
/// Maximum number of events accepted in one `.cast` replay file.
pub const MAX_CAST_EVENTS: usize = 500_000;
/// Maximum byte length of a single line in a `.cast` file (4 MiB).
pub const MAX_CAST_LINE_BYTES: usize = 4 * 1024 * 1024;
/// Clamped terminal dimensions for `.cast` replay.
pub const MIN_CAST_COLS: u16 = 1;
pub const MAX_CAST_COLS: u16 = 500;
pub const MIN_CAST_ROWS: u16 = 1;
pub const MAX_CAST_ROWS: u16 = 200;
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

/// Parsed asciinema v2 header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CastHeader {
    pub width: u16,
    pub height: u16,
    pub timestamp: Option<u64>,
    pub title: Option<String>,
}

/// Supported event payload in an asciinema v2 recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CastEventKind {
    Output(String),
    Resize(u16, u16),
}

/// One timed event in an asciinema v2 recording.
#[derive(Clone, Debug, PartialEq)]
pub struct CastEvent {
    pub time_secs: f64,
    pub kind: CastEventKind,
}

/// A validated, bounded asciinema v2 recording ready for offline replay.
#[derive(Clone, Debug, PartialEq)]
pub struct CastRecording {
    pub header: CastHeader,
    pub events: Vec<CastEvent>,
    pub duration_secs: f64,
}

/// Parse an asciinema v2 `.cast` file from `path` with strict untrusted-input guards:
/// refuses symlinks and non-regular files, caps total size at [`MAX_REPLAY_CAST_BYTES`],
/// caps single-line length at [`MAX_CAST_LINE_BYTES`], and caps event count at [`MAX_CAST_EVENTS`].
pub fn parse_cast_file(path: &Path) -> Result<CastRecording, String> {
    if crate::platform::is_unc_or_device_path(path) {
        return Err("Refusing to open a network or device path.".to_string());
    }
    let file = crate::platform::open_regular_nofollow(path)
        .map_err(|e| format!("Could not open recording file: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Could not inspect recording file: {e}"))?;
    if meta.len() > MAX_REPLAY_CAST_BYTES as u64 {
        return Err(format!(
            "Recording is too large (limit is {} MiB).",
            MAX_REPLAY_CAST_BYTES / (1024 * 1024)
        ));
    }
    parse_cast_reader(file)
}

/// Parse an asciinema v2 `.cast` stream up to [`MAX_REPLAY_CAST_BYTES`].
pub fn parse_cast_reader<R: Read>(reader: R) -> Result<CastRecording, String> {
    parse_cast_reader_with_limit(reader, MAX_REPLAY_CAST_BYTES)
}

/// Parse an asciinema v2 `.cast` stream with an explicit total byte limit.
pub fn parse_cast_reader_with_limit<R: Read>(
    reader: R,
    max_bytes: usize,
) -> Result<CastRecording, String> {
    let mut br = BufReader::new(reader.take(max_bytes.saturating_add(1) as u64));
    let mut total_bytes = 0usize;
    let mut line_buf = Vec::new();
    let mut header: Option<CastHeader> = None;
    let mut events = Vec::new();
    let mut prev_t = 0.0f64;
    let mut line_no = 0usize;

    loop {
        line_buf.clear();
        let n = read_line_bounded(&mut br, &mut line_buf, MAX_CAST_LINE_BYTES)?;
        if n == 0 {
            break;
        }
        line_no += 1;
        total_bytes = total_bytes.saturating_add(n);
        if total_bytes > max_bytes {
            return Err("Recording exceeds maximum allowed size.".to_string());
        }
        let mut line = std::str::from_utf8(&line_buf)
            .map_err(|_| format!("Line {line_no} is not valid UTF-8."))?;
        if line_no == 1 {
            line = line.strip_prefix('\u{FEFF}').unwrap_or(line);
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if header.is_none() {
            header = Some(parse_header_line(line)?);
            continue;
        }
        if events.len() >= MAX_CAST_EVENTS {
            return Err(format!(
                "Recording exceeds maximum of {MAX_CAST_EVENTS} events."
            ));
        }
        if let Some(ev) = parse_event_line(line, line_no, &mut prev_t)? {
            events.push(ev);
        }
    }

    let header = header.ok_or_else(|| "Recording file is empty.".to_string())?;
    let duration_secs = events.last().map_or(0.0, |e| e.time_secs);
    Ok(CastRecording {
        header,
        events,
        duration_secs,
    })
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_line: usize,
) -> Result<usize, String> {
    let mut total = 0usize;
    loop {
        let avail = reader
            .fill_buf()
            .map_err(|e| format!("Failed to read recording: {e}"))?;
        if avail.is_empty() {
            return Ok(total);
        }
        let (take, done) = match memchr::memchr(b'\n', avail) {
            Some(pos) => (pos + 1, true),
            None => (avail.len(), false),
        };
        if total.saturating_add(take) > max_line {
            return Err("A line in the recording exceeds the maximum allowed length.".to_string());
        }
        out.extend_from_slice(&avail[..take]);
        reader.consume(take);
        total += take;
        if done {
            return Ok(total);
        }
    }
}

fn sanitize_cast_title(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len().min(120));
    let mut chars = 0usize;
    let mut prev_space = true;
    for c in raw.chars() {
        if matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
        ) {
            continue;
        }
        let ch = if c.is_control() || c.is_whitespace() {
            ' '
        } else {
            c
        };
        if ch == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if chars >= 120 {
            break;
        }
        out.push(ch);
        chars += 1;
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn parse_header_line(line: &str) -> Result<CastHeader, String> {
    let val = JsonVal::parse(line).map_err(|e| format!("Invalid header JSON: {e}"))?;
    let JsonVal::Object(entries) = val else {
        return Err("Recording header must be a JSON object.".to_string());
    };
    let find = |key: &str| entries.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    let version = find("version")
        .and_then(JsonVal::as_u64)
        .ok_or_else(|| "Recording header is missing an integer \"version\".".to_string())?;
    if version != 2 {
        return Err(format!(
            "Unsupported asciinema version {version} (expected version 2)."
        ));
    }
    let raw_w = find("width")
        .and_then(JsonVal::as_u64)
        .filter(|&w| w >= 1)
        .ok_or_else(|| "Recording header is missing a valid \"width\".".to_string())?;
    let raw_h = find("height")
        .and_then(JsonVal::as_u64)
        .filter(|&h| h >= 1)
        .ok_or_else(|| "Recording header is missing a valid \"height\".".to_string())?;
    let width = raw_w.min(u64::from(MAX_CAST_COLS)) as u16;
    let height = raw_h.min(u64::from(MAX_CAST_ROWS)) as u16;
    let timestamp = find("timestamp").and_then(JsonVal::as_u64);
    let title = find("title")
        .and_then(JsonVal::as_str)
        .and_then(sanitize_cast_title);
    Ok(CastHeader {
        width: width.clamp(MIN_CAST_COLS, MAX_CAST_COLS),
        height: height.clamp(MIN_CAST_ROWS, MAX_CAST_ROWS),
        timestamp,
        title,
    })
}

fn parse_event_line(
    line: &str,
    line_no: usize,
    prev_t: &mut f64,
) -> Result<Option<CastEvent>, String> {
    let val = JsonVal::parse(line).map_err(|e| format!("Line {line_no}: invalid JSON: {e}"))?;
    let JsonVal::Array(items) = val else {
        return Err(format!("Line {line_no}: event must be a JSON array."));
    };
    if items.len() < 3 {
        return Err(format!(
            "Line {line_no}: event array must have at least 3 elements."
        ));
    }
    let t = items[0]
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .ok_or_else(|| format!("Line {line_no}: invalid event timestamp."))?;
    let code = items[1]
        .as_str()
        .ok_or_else(|| format!("Line {line_no}: event type must be a string."))?;
    let data = items[2]
        .as_str()
        .ok_or_else(|| format!("Line {line_no}: event payload must be a string."))?;

    let time_secs = t.max(*prev_t);
    *prev_t = time_secs;

    let kind = match code {
        "o" => CastEventKind::Output(data.to_string()),
        "r" => {
            let (w_str, h_str) = data
                .split_once('x')
                .ok_or_else(|| format!("Line {line_no}: invalid resize dimensions."))?;
            let w = w_str
                .parse::<u64>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| format!("Line {line_no}: invalid resize width."))?;
            let h = h_str
                .parse::<u64>()
                .ok()
                .filter(|&n| n >= 1)
                .ok_or_else(|| format!("Line {line_no}: invalid resize height."))?;
            CastEventKind::Resize(
                (w.min(u64::from(MAX_CAST_COLS)) as u16).clamp(MIN_CAST_COLS, MAX_CAST_COLS),
                (h.min(u64::from(MAX_CAST_ROWS)) as u16).clamp(MIN_CAST_ROWS, MAX_CAST_ROWS),
            )
        }
        // Cleanly ignore stdin ("i"), markers ("m"), and any future event codes.
        _ => return Ok(None),
    };
    Ok(Some(CastEvent { time_secs, kind }))
}

/// Minimal, zero-dependency, bounded-depth JSON parser for untrusted asciinema v2 lines.
#[derive(Debug)]
enum JsonVal {
    Null,
    Bool,
    Number(f64, Option<u64>),
    Str(String),
    Array(Vec<JsonVal>),
    Object(Vec<(String, JsonVal)>),
}

impl JsonVal {
    fn parse(input: &str) -> Result<Self, &'static str> {
        let mut p = JsonParser {
            bytes: input.as_bytes(),
            pos: 0,
        };
        let v = p.parse_value(0)?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err("trailing characters");
        }
        Ok(v)
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            JsonVal::Number(_, Some(u)) => Some(*u),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            JsonVal::Number(f, _) if f.is_finite() => Some(*f),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            JsonVal::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    const MAX_DEPTH: usize = 16;

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonVal, &'static str> {
        if depth > Self::MAX_DEPTH {
            return Err("nesting too deep");
        }
        self.skip_ws();
        match self.peek() {
            Some(b'"') => self.parse_string().map(JsonVal::Str),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'{') => self.parse_object(depth + 1),
            Some(b't') => self.eat_lit(b"true").map(|_| JsonVal::Bool),
            Some(b'f') => self.eat_lit(b"false").map(|_| JsonVal::Bool),
            Some(b'n') => self.eat_lit(b"null").map(|_| JsonVal::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err("unexpected token"),
        }
    }

    fn eat_lit(&mut self, lit: &[u8]) -> Result<(), &'static str> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err("invalid literal")
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonVal, &'static str> {
        self.pos += 1; // '['
        let mut out = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Array(out));
        }
        loop {
            out.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Array(out));
                }
                _ => return Err("expected ',' or ']'"),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonVal, &'static str> {
        self.pos += 1; // '{'
        let mut out = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Object(out));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("expected object key");
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':'");
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            out.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Object(out));
                }
                _ => return Err("expected ',' or '}'"),
            }
        }
    }

    fn parse_number(&mut self) -> Result<JsonVal, &'static str> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err("invalid number"),
        }
        let mut is_int = true;
        if self.peek() == Some(b'.') {
            is_int = false;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("invalid fraction");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_int = false;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err("invalid exponent");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let slice =
            std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| "invalid number utf8")?;
        let f = slice.parse::<f64>().map_err(|_| "invalid float")?;
        if !f.is_finite() {
            return Err("non-finite number");
        }
        let u = if is_int && !slice.starts_with('-') {
            slice.parse::<u64>().ok()
        } else {
            None
        };
        Ok(JsonVal::Number(f, u))
    }

    fn parse_hex4(&mut self) -> Result<u16, &'static str> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated unicode escape");
        }
        let mut val = 0u16;
        for &b in &self.bytes[self.pos..self.pos + 4] {
            let d = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return Err("invalid hex escape"),
            };
            val = (val << 4) | d;
        }
        self.pos += 4;
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, &'static str> {
        self.pos += 1; // opening '"'
        let mut out = String::new();
        let mut seg_start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                if self.pos > seg_start {
                    let s = std::str::from_utf8(&self.bytes[seg_start..self.pos])
                        .map_err(|_| "invalid utf8")?;
                    out.push_str(s);
                }
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err("unescaped control character");
            }
            if b == b'\\' {
                if self.pos > seg_start {
                    let s = std::str::from_utf8(&self.bytes[seg_start..self.pos])
                        .map_err(|_| "invalid utf8")?;
                    out.push_str(s);
                }
                self.pos += 1;
                let esc = self.peek().ok_or("truncated escape")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let first = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&first) {
                            if self.pos + 2 > self.bytes.len()
                                || self.bytes[self.pos] != b'\\'
                                || self.bytes[self.pos + 1] != b'u'
                            {
                                return Err("unpaired high surrogate");
                            }
                            self.pos += 2;
                            let second = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&second) {
                                return Err("invalid low surrogate");
                            }
                            let cp = 0x10000
                                + (((u32::from(first) - 0xD800) << 10)
                                    | (u32::from(second) - 0xDC00));
                            let ch = char::from_u32(cp).ok_or("invalid codepoint")?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&first) {
                            return Err("unpaired low surrogate");
                        } else {
                            let ch = char::from_u32(u32::from(first)).ok_or("invalid codepoint")?;
                            out.push(ch);
                        }
                    }
                    _ => return Err("unknown escape"),
                }
                seg_start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        Err("unterminated string")
    }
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

    #[test]
    fn parse_valid_v2_cast_with_resize_and_unknown_events() {
        let raw = concat!(
            r#"{"version":2,"width":100,"height":30,"timestamp":1700000000,"title":"demo \u202e\nbox","env":{"TERM":"xterm"}}"#,
            "\n",
            r#"[0.25,"o","hello\r\n"]"#,
            "\n",
            r#"[0.50,"i","secret-stdin"]"#,
            "\n",
            r#"[0.75,"m","marker"]"#,
            "\n",
            r#"[1.00,"r","120x40"]"#,
            "\n",
            r#"[0.80,"o","non-monotonic clamped"]"#,
            "\n",
            r#"[1.50,"o","\uD83D\uDE80"]"#,
            "\n",
        );
        let rec = parse_cast_reader(raw.as_bytes()).expect("valid cast");
        assert_eq!(rec.header.width, 100);
        assert_eq!(rec.header.height, 30);
        assert_eq!(rec.header.timestamp, Some(1_700_000_000));
        assert_eq!(rec.header.title.as_deref(), Some("demo box"));
        assert_eq!(rec.events.len(), 4);
        assert_eq!(
            rec.events[0],
            CastEvent {
                time_secs: 0.25,
                kind: CastEventKind::Output("hello\r\n".into()),
            }
        );
        assert_eq!(
            rec.events[1],
            CastEvent {
                time_secs: 1.0,
                kind: CastEventKind::Resize(120, 40),
            }
        );
        assert_eq!(
            rec.events[2],
            CastEvent {
                time_secs: 1.0,
                kind: CastEventKind::Output("non-monotonic clamped".into()),
            }
        );
        assert_eq!(
            rec.events[3],
            CastEvent {
                time_secs: 1.5,
                kind: CastEventKind::Output("🚀".into()),
            }
        );
        assert_eq!(rec.duration_secs, 1.5);
    }

    #[test]
    fn parse_cast_rejects_malformed_and_hostile_inputs() {
        // Empty file
        assert!(parse_cast_reader("".as_bytes()).is_err());
        // Wrong version
        assert!(parse_cast_reader(r#"{"version":1,"width":80,"height":24}"#.as_bytes()).is_err());
        // Zero dimensions
        assert!(parse_cast_reader(r#"{"version":2,"width":0,"height":24}"#.as_bytes()).is_err());
        // Negative timestamp
        let neg = "{\"version\":2,\"width\":80,\"height\":24}\n[-1.0,\"o\",\"x\"]\n";
        assert!(parse_cast_reader(neg.as_bytes()).is_err());
        // Non-finite / NaN / Infinity timestamp
        let nan = "{\"version\":2,\"width\":80,\"height\":24}\n[NaN,\"o\",\"x\"]\n";
        assert!(parse_cast_reader(nan.as_bytes()).is_err());
        let inf = "{\"version\":2,\"width\":80,\"height\":24}\n[1e500,\"o\",\"x\"]\n";
        assert!(parse_cast_reader(inf.as_bytes()).is_err());
        // Malformed JSON
        let bad = "{\"version\":2,\"width\":80,\"height\":24}\n[0.1,\"o\",\"unterminated]\n";
        assert!(parse_cast_reader(bad.as_bytes()).is_err());
        // Huge dimensions are clamped safely to 500x200
        let huge = "{\"version\":2,\"width\":99999,\"height\":99999}\n[0.1,\"r\",\"9999x8888\"]\n";
        let rec = parse_cast_reader(huge.as_bytes()).expect("clamped");
        assert_eq!((rec.header.width, rec.header.height), (500, 200));
        assert_eq!(rec.events[0].kind, CastEventKind::Resize(500, 200));
        // Byte cap enforced
        let ok = "{\"version\":2,\"width\":80,\"height\":24}\n[0.1,\"o\",\"abcdef\"]\n";
        assert!(parse_cast_reader_with_limit(ok.as_bytes(), 16).is_err());
    }

    #[test]
    fn parse_cast_file_refuses_symlinks_and_roundtrips_recorder() {
        let t0 = Instant::now();
        let mut rec = AsciinemaRecorder::start_at(80, 24, 1_700_000_000, Some("roundtrip"), t0);
        rec.record_output(b"hi\r\n", false, t0 + Duration::from_millis(100));
        let bytes = rec.finish();

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("ok.cast");
        write_cast_atomic(&target, &bytes).unwrap();
        let parsed = parse_cast_file(&target).expect("roundtrip parse");
        assert_eq!(parsed.header.title.as_deref(), Some("roundtrip"));
        assert_eq!(parsed.events.len(), 1);

        #[cfg(unix)]
        {
            let link = dir.path().join("link.cast");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(
                parse_cast_file(&link).is_err(),
                "symlinks must be refused by parse_cast_file"
            );
        }
    }

    #[test]
    fn parse_cast_strips_leading_utf8_bom_on_header_line() {
        let raw = "\u{FEFF}{\"version\":2,\"width\":80,\"height\":24,\"title\":\"bom-cast\"}\n[0.1,\"o\",\"ok\"]\n";
        let rec = parse_cast_reader(raw.as_bytes()).expect("BOM header must parse");
        assert_eq!(rec.header.title.as_deref(), Some("bom-cast"));
        assert_eq!(rec.events.len(), 1);
    }
}
