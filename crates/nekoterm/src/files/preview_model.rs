//! Pure-Rust classification, sanitization, hex dump, pretty JSON, and single-pass O(n) syntax
//! highlighting for the SFTP inline Quick-Preview.
//!
//! Zero GPUI types live here so every invariant can be tested deterministically on all platforms.

use nekoterm_core::ssh::sftp::{FileType, PreviewFetch, RasterImageFormat};
use std::ops::Range;

/// Maximum bytes included in a hex dump view.
pub const MAX_HEX_BYTES: usize = 8 * 1024;
/// Maximum probe bytes inspected for binary-vs-text heuristics.
const BINARY_PROBE_BYTES: usize = 8 * 1024;
/// Maximum displayed characters per sanitized line before truncation.
pub const MAX_LINE_CHARS: usize = 2_048;
/// Maximum displayed lines per preview.
pub const MAX_PREVIEW_LINES: usize = 8_000;

/// Lightweight syntax language detected from the remote filename (or JSON sniffing).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntaxLang {
    Plain,
    Json,
    Toml,
    Yaml,
    Shell,
    Ini,
    Rust,
    Python,
    JsTs,
    Go,
    C,
    Markdown,
    Log,
    Dockerfile,
    Makefile,
}

impl SyntaxLang {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Plain => "Plain text",
            Self::Json => "JSON",
            Self::Toml => "TOML",
            Self::Yaml => "YAML",
            Self::Shell => "Shell",
            Self::Ini => "Config",
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::JsTs => "JS / TS",
            Self::Go => "Go",
            Self::C => "C / C++",
            Self::Markdown => "Markdown",
            Self::Log => "Log",
            Self::Dockerfile => "Dockerfile",
            Self::Makefile => "Makefile",
        }
    }

    /// Detect language from the remote file's display/base name.
    pub fn from_filename(name: &str) -> Self {
        let base = name.rsplit('/').next().unwrap_or(name);
        let lower = base.to_ascii_lowercase();
        if lower == "dockerfile"
            || lower.starts_with("dockerfile.")
            || lower.ends_with(".dockerfile")
        {
            return Self::Dockerfile;
        }
        if lower == "makefile" || lower == "gnumakefile" || lower.ends_with(".mk") {
            return Self::Makefile;
        }
        if matches!(
            lower.as_str(),
            ".bashrc" | ".zshrc" | ".profile" | ".bash_profile" | ".zprofile"
        ) {
            return Self::Shell;
        }
        let Some((_, ext)) = lower.rsplit_once('.') else {
            return Self::Plain;
        };
        match ext {
            "json" | "jsonl" => Self::Json,
            "toml" => Self::Toml,
            "yaml" | "yml" => Self::Yaml,
            "sh" | "bash" | "zsh" => Self::Shell,
            "ini" | "conf" | "cfg" | "env" | "service" | "properties" => Self::Ini,
            "rs" => Self::Rust,
            "py" => Self::Python,
            "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" => Self::JsTs,
            "go" => Self::Go,
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" => Self::C,
            "md" | "markdown" => Self::Markdown,
            "log" => Self::Log,
            _ => Self::Plain,
        }
    }
}

/// Syntax highlight token class rendered via palette colors in `preview.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Keyword,
    String,
    Number,
    Comment,
    Key,
    Type,
    Warn,
    Error,
    Sanitized,
}

/// One byte-range highlight inside a sanitized preview line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenSpan {
    pub range: Range<usize>,
    pub kind: TokenKind,
}

/// One sanitized, line-length-capped display line with non-overlapping syntax spans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewLine {
    pub text: String,
    pub spans: Vec<TokenSpan>,
}

/// Sanitized text document ready for virtualized line rendering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextDocument {
    pub lines: Vec<PreviewLine>,
    pub lines_truncated: bool,
    pub sanitized_chars: usize,
}

impl TextDocument {
    /// Bounded, sanitized text suitable for copying to the clipboard.
    pub fn copy_text(&self) -> String {
        let cap: usize = self.lines.iter().map(|l| l.text.len() + 1).sum();
        let mut out = String::with_capacity(cap);
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&line.text);
        }
        out
    }
}

/// Classified text preview payload (with optional pretty JSON and bounded hex view).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextPreview {
    pub lang: SyntaxLang,
    pub doc: TextDocument,
    pub pretty_json: Option<TextDocument>,
    pub hex_lines: Vec<String>,
    pub hex_truncated: bool,
    pub truncated: bool,
    pub bytes_shown: usize,
    pub total_size: Option<u64>,
    pub is_symlink: bool,
}

/// Classified binary preview payload with format hint and bounded hex dump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryPreview {
    pub format_hint: Option<&'static str>,
    pub hex_lines: Vec<String>,
    pub hex_truncated: bool,
    pub bytes_shown: usize,
    pub total_size: Option<u64>,
    pub is_symlink: bool,
}

/// Result of classifying a [`PreviewFetch`] before GPUI image texture decoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClassifiedPreview {
    Text(TextPreview),
    Binary(BinaryPreview),
    Image {
        format: RasterImageFormat,
        bytes: Vec<u8>,
        total_size: u64,
        is_symlink: bool,
    },
    ImageTooLarge {
        format: RasterImageFormat,
        total_size: Option<u64>,
        limit: u64,
        is_symlink: bool,
    },
    NotRegular {
        file_type: FileType,
        is_symlink: bool,
    },
}

/// If `bytes` ends with 1–3 bytes of an incomplete UTF-8 codepoint (as happens when a file is
/// truncated at a fixed byte budget like 256 KiB), return the prefix before that incomplete
/// sequence so UTF-8 validation does not falsely classify the file as binary.
pub fn utf8_valid_prefix(bytes: &[u8]) -> &[u8] {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes,
        Err(e) => {
            if e.error_len().is_none() && bytes.len().saturating_sub(e.valid_up_to()) <= 3 {
                &bytes[..e.valid_up_to()]
            } else {
                bytes
            }
        }
    }
}

/// Detect common binary container/executable format hints from leading magic bytes.
pub fn detect_binary_hint(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x7FELF") {
        return Some("ELF");
    }
    if bytes.starts_with(b"MZ") {
        if bytes.len() >= 64 {
            let pe_off = u32::from_le_bytes([bytes[60], bytes[61], bytes[62], bytes[63]]) as usize;
            if bytes.get(pe_off..pe_off.saturating_add(4)) == Some(b"PE\0\0") {
                return Some("PE");
            }
        }
        if bytes.starts_with(b"MZ\x90\x00") {
            return Some("PE");
        }
    }
    if bytes.len() >= 4 {
        let head = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if matches!(
            head,
            [0xFE, 0xED, 0xFA, 0xCE]
                | [0xFE, 0xED, 0xFA, 0xCF]
                | [0xCE, 0xFA, 0xED, 0xFE]
                | [0xCF, 0xFA, 0xED, 0xFE]
        ) {
            return Some("Mach-O");
        }
        if head == [0xCA, 0xFE, 0xBA, 0xBE] && bytes.len() >= 8 {
            let nfat = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            if (1..=32).contains(&nfat) {
                return Some("Mach-O");
            }
        }
    }
    if bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
    {
        return Some("ZIP");
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        return Some("GZIP");
    }
    if bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Some("Zstandard");
    }
    if bytes.starts_with(b"%PDF-") {
        return Some("PDF");
    }
    if bytes.starts_with(b"SQLite format 3\0") {
        return Some("SQLite");
    }
    if bytes.len() >= 262 && &bytes[257..262] == b"ustar" {
        return Some("TAR");
    }
    if bytes.starts_with(b"\0asm") {
        return Some("WebAssembly");
    }
    None
}

/// Decide whether `bytes` should be treated as binary rather than UTF-8 text.
///
/// Inspects UTF-8 validity (trimming an incomplete trailing sequence when `truncated` is true)
/// and the first 8 KiB for NUL bytes or >10% non-whitespace C0 control bytes.
pub fn is_binary_bytes(bytes: &[u8], truncated: bool) -> bool {
    let effective = if truncated {
        utf8_valid_prefix(bytes)
    } else {
        bytes
    };
    if std::str::from_utf8(effective).is_err() {
        return true;
    }
    let probe = &effective[..effective.len().min(BINARY_PROBE_BYTES)];
    if probe.is_empty() {
        return false;
    }
    let mut non_ws_ctrl = 0usize;
    for &b in probe {
        if b == 0 {
            return true;
        }
        if (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0C)) || b == 0x7F {
            non_ws_ctrl += 1;
        }
    }
    non_ws_ctrl.saturating_mul(10) > probe.len()
}

/// Format up to [`MAX_HEX_BYTES`] bytes into 16-byte hex + ASCII rows.
pub fn format_hex_dump(bytes: &[u8]) -> (Vec<String>, bool) {
    let truncated = bytes.len() > MAX_HEX_BYTES;
    let slice = &bytes[..bytes.len().min(MAX_HEX_BYTES)];
    if slice.is_empty() {
        return (Vec::new(), false);
    }
    let mut lines = Vec::with_capacity(slice.len().div_ceil(16));
    for (row_idx, chunk) in slice.chunks(16).enumerate() {
        let offset = row_idx * 16;
        let mut line = String::with_capacity(78);
        use std::fmt::Write;
        let _ = write!(&mut line, "{offset:08x}  ");
        for i in 0..16 {
            if i == 8 {
                line.push(' ');
            }
            if let Some(&b) = chunk.get(i) {
                let _ = write!(&mut line, "{b:02x} ");
            } else {
                line.push_str("   ");
            }
        }
        line.push_str(" |");
        for &b in chunk {
            if (0x20..=0x7E).contains(&b) {
                line.push(b as char);
            } else {
                line.push('.');
            }
        }
        line.push('|');
        lines.push(line);
    }
    (lines, truncated)
}

/// Size and modification time of a previewed file, as the fetch saw them and as a directory
/// listing row reports them. `mtime` has the one-second resolution of SFTP v3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub size: Option<u64>,
    pub mtime: Option<u32>,
}

impl FileStamp {
    /// True when `row` shows the file changed after this stamp was taken. A field missing on
    /// either side never counts as a change, so a server that omits attributes cannot cause a
    /// false alarm. When both mtimes are known only a later one counts, and an equal one falls
    /// back to the size: a listing that started before a reload shows an older mtime and size,
    /// which must not mark the freshly loaded content stale.
    pub fn changed_by(&self, row: &FileStamp) -> bool {
        let size_differs = matches!((self.size, row.size), (Some(a), Some(b)) if a != b);
        match (self.mtime, row.mtime) {
            (Some(seen), Some(listed)) => listed > seen || (listed == seen && size_differs),
            _ => size_differs,
        }
    }
}

/// The stamp a fetch observed, for comparing with later listing rows. `None` for a symlink
/// (the fetch sees the target, a listing row sees the link) and for results without a stamp.
pub fn fetch_stamp(fetch: &PreviewFetch) -> Option<FileStamp> {
    match fetch {
        PreviewFetch::Bytes {
            stat_size,
            mtime,
            is_symlink: false,
            ..
        } => Some(FileStamp {
            size: *stat_size,
            mtime: *mtime,
        }),
        PreviewFetch::Image {
            stat_size,
            mtime,
            is_symlink: false,
            ..
        } => Some(FileStamp {
            size: *stat_size,
            mtime: *mtime,
        }),
        _ => None,
    }
}

/// Classify a [`PreviewFetch`] into a text, binary, image, or refusal preview model.
pub fn classify_fetch(filename: &str, fetch: PreviewFetch) -> ClassifiedPreview {
    match fetch {
        PreviewFetch::Image {
            format,
            bytes,
            total_size,
            is_symlink,
            ..
        } => ClassifiedPreview::Image {
            format,
            bytes,
            total_size,
            is_symlink,
        },
        PreviewFetch::ImageTooLarge {
            format,
            total_size,
            limit,
            is_symlink,
        } => ClassifiedPreview::ImageTooLarge {
            format,
            total_size,
            limit,
            is_symlink,
        },
        PreviewFetch::NotRegular {
            file_type,
            is_symlink,
        } => ClassifiedPreview::NotRegular {
            file_type,
            is_symlink,
        },
        PreviewFetch::Bytes {
            bytes,
            truncated,
            total_size,
            is_symlink,
            ..
        } => {
            let bytes_shown = bytes.len();
            let (hex_lines, hex_truncated) = format_hex_dump(&bytes);
            if is_binary_bytes(&bytes, truncated) {
                let format_hint = detect_binary_hint(&bytes);
                return ClassifiedPreview::Binary(BinaryPreview {
                    format_hint,
                    hex_lines,
                    hex_truncated,
                    bytes_shown,
                    total_size,
                    is_symlink,
                });
            }

            let effective = if truncated {
                utf8_valid_prefix(&bytes)
            } else {
                &bytes
            };
            let raw_text = std::str::from_utf8(effective).unwrap_or("");
            let mut lang = SyntaxLang::from_filename(filename);

            let maybe_json = !truncated && is_json_candidate(filename, raw_text);
            let pretty_json = if maybe_json {
                serde_json::from_str::<serde_json::Value>(raw_text)
                    .ok()
                    .and_then(|val| serde_json::to_string_pretty(&val).ok())
                    .map(|pretty| {
                        if lang == SyntaxLang::Plain {
                            lang = SyntaxLang::Json;
                        }
                        build_text_document(&pretty, SyntaxLang::Json)
                    })
            } else {
                None
            };

            let doc = build_text_document(raw_text, lang);
            ClassifiedPreview::Text(TextPreview {
                lang,
                doc,
                pretty_json,
                hex_lines,
                hex_truncated,
                truncated,
                bytes_shown,
                total_size,
                is_symlink,
            })
        }
    }
}

fn is_json_candidate(filename: &str, text: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".json") || lower.ends_with(".jsonl") {
        return true;
    }
    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n', '\u{FEFF}']);
    trimmed.starts_with('{') || trimmed.starts_with('[')
}

/// Sanitize untrusted remote text and produce bounded, syntax-highlighted display lines.
pub fn build_text_document(raw: &str, lang: SyntaxLang) -> TextDocument {
    let mut lines = Vec::new();
    let mut sanitized_chars = 0usize;
    let mut lines_truncated = false;

    if raw.is_empty() {
        return TextDocument {
            lines,
            lines_truncated: false,
            sanitized_chars: 0,
        };
    }

    let bytes = raw.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;

    while i <= bytes.len() {
        let at_end = i == bytes.len();
        let is_cr = !at_end && bytes[i] == b'\r';
        let is_lf = !at_end && bytes[i] == b'\n';
        if at_end || is_cr || is_lf {
            // Avoid an extra empty trailing line when input ends with `\n` or `\r\n`.
            if at_end && start == bytes.len() && !lines.is_empty() {
                break;
            }
            if lines.len() >= MAX_PREVIEW_LINES {
                lines_truncated = true;
                break;
            }
            let slice = &raw[start..i];
            let (line_text, replaced, sanitized_ranges) = sanitize_line(slice);
            sanitized_chars = sanitized_chars.saturating_add(replaced);
            let spans = highlight_line(&line_text, lang, &sanitized_ranges);
            lines.push(PreviewLine {
                text: line_text,
                spans,
            });
            if at_end {
                break;
            }
            if is_cr && bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
            } else {
                i += 1;
            }
            start = i;
        } else {
            i += 1;
        }
    }

    TextDocument {
        lines,
        lines_truncated,
        sanitized_chars,
    }
}

fn invisible_or_control_token(ch: char) -> Option<String> {
    let cp = ch as u32;
    if ch == '\t' {
        return None;
    }
    if cp < 0x20 {
        return Some(match cp {
            0x00 => "⟦NUL⟧".to_string(),
            0x07 => "⟦BEL⟧".to_string(),
            0x08 => "⟦BS⟧".to_string(),
            0x1B => "⟦ESC⟧".to_string(),
            _ => format!("⟦0x{cp:02X}⟧"),
        });
    }
    if cp == 0x7F {
        return Some("⟦DEL⟧".to_string());
    }
    if (0x80..=0x9F).contains(&cp) {
        return Some(format!("⟦U+{cp:04X}⟧"));
    }
    let is_bidi_or_invisible = matches!(
        cp,
        0x00AD
            | 0x061C
            | 0x200B..=0x200F
            | 0x2028..=0x202E
            | 0x2060..=0x2069
            | 0xFEFF
            | 0xFFFC
            | 0xE0000..=0xE007F
    );
    if is_bidi_or_invisible {
        return Some(format!("⟦U+{cp:04X}⟧"));
    }
    None
}

/// Sanitize a single line (no `\r`/`\n`): expand tabs to 4 spaces, replace dangerous/invisible
/// chars with visible `⟦...⟧` marks, and cap to [`MAX_LINE_CHARS`].
fn sanitize_line(raw: &str) -> (String, usize, Vec<Range<usize>>) {
    let mut out = String::with_capacity(raw.len().min(MAX_LINE_CHARS));
    let mut out_chars = 0usize;
    let mut extra_chars = 0usize;
    let mut replaced = 0usize;
    let mut capped = false;
    let mut sanitized_ranges = Vec::new();

    for ch in raw.chars() {
        if capped {
            extra_chars += 1;
            continue;
        }
        if ch == '\t' {
            if out_chars + 4 <= MAX_LINE_CHARS {
                out.push_str("    ");
                out_chars += 4;
            } else {
                capped = true;
                extra_chars += 1;
            }
            continue;
        }
        if let Some(tok) = invisible_or_control_token(ch) {
            let tok_len = tok.chars().count();
            if out_chars + tok_len <= MAX_LINE_CHARS {
                replaced += 1;
                let start = out.len();
                out.push_str(&tok);
                sanitized_ranges.push(start..out.len());
                out_chars += tok_len;
            } else {
                capped = true;
                extra_chars += 1;
            }
            continue;
        }
        if out_chars < MAX_LINE_CHARS {
            out.push(ch);
            out_chars += 1;
        } else {
            capped = true;
            extra_chars += 1;
        }
    }

    if extra_chars > 0 {
        use std::fmt::Write;
        let _ = write!(&mut out, "… (+{extra_chars} chars)");
    }

    (out, replaced, sanitized_ranges)
}

// ---------------------------------------------------------------------------
// Single-pass O(n) per-line syntax highlighter
// ---------------------------------------------------------------------------

fn highlight_line(
    line: &str,
    lang: SyntaxLang,
    sanitized_ranges: &[Range<usize>],
) -> Vec<TokenSpan> {
    let mut spans = Vec::new();
    match lang {
        SyntaxLang::Plain => {}
        SyntaxLang::Json => tokenize_json(line, &mut spans),
        SyntaxLang::Toml => tokenize_toml(line, &mut spans),
        SyntaxLang::Yaml => tokenize_yaml(line, &mut spans),
        SyntaxLang::Shell => tokenize_shell(line, &mut spans),
        SyntaxLang::Ini => tokenize_ini(line, &mut spans),
        SyntaxLang::Rust => tokenize_c_like(line, RUST_KEYWORDS, RUST_TYPES, true, &mut spans),
        SyntaxLang::Python => tokenize_python(line, &mut spans),
        SyntaxLang::JsTs => tokenize_c_like(line, JSTS_KEYWORDS, JSTS_TYPES, false, &mut spans),
        SyntaxLang::Go => tokenize_c_like(line, GO_KEYWORDS, GO_TYPES, false, &mut spans),
        SyntaxLang::C => tokenize_c_like(line, C_KEYWORDS, C_TYPES, false, &mut spans),
        SyntaxLang::Markdown => tokenize_markdown(line, &mut spans),
        SyntaxLang::Log => tokenize_log(line, &mut spans),
        SyntaxLang::Dockerfile => tokenize_dockerfile(line, &mut spans),
        SyntaxLang::Makefile => tokenize_makefile(line, &mut spans),
    }

    merge_sanitized_spans(&mut spans, sanitized_ranges);
    spans
}

/// Overlay `TokenKind::Sanitized` spans on top of syntax spans while maintaining strict
/// sorted, non-overlapping, non-empty invariants.
fn merge_sanitized_spans(spans: &mut Vec<TokenSpan>, sanitized: &[Range<usize>]) {
    if sanitized.is_empty() {
        return;
    }
    let mut out = Vec::with_capacity(spans.len() + sanitized.len());
    let mut si = 0usize;
    let mut emitted_end = 0usize;

    let push_checked = |out: &mut Vec<TokenSpan>,
                        emitted_end: &mut usize,
                        range: Range<usize>,
                        kind: TokenKind| {
        let start = range.start.max(*emitted_end);
        if start < range.end {
            out.push(TokenSpan {
                range: start..range.end,
                kind,
            });
            *emitted_end = range.end;
        }
    };

    for sp in spans.drain(..) {
        let mut cur_start = sp.range.start.max(emitted_end);
        let cur_end = sp.range.end;
        if cur_start >= cur_end {
            continue;
        }
        while si < sanitized.len() && sanitized[si].end <= cur_start {
            push_checked(
                &mut out,
                &mut emitted_end,
                sanitized[si].clone(),
                TokenKind::Sanitized,
            );
            si += 1;
        }
        while si < sanitized.len() && sanitized[si].start < cur_end {
            let sr = &sanitized[si];
            if sr.start > cur_start {
                push_checked(&mut out, &mut emitted_end, cur_start..sr.start, sp.kind);
            }
            push_checked(&mut out, &mut emitted_end, sr.clone(), TokenKind::Sanitized);
            cur_start = emitted_end;
            si += 1;
        }
        if cur_start < cur_end {
            push_checked(&mut out, &mut emitted_end, cur_start..cur_end, sp.kind);
        }
    }
    while si < sanitized.len() {
        push_checked(
            &mut out,
            &mut emitted_end,
            sanitized[si].clone(),
            TokenKind::Sanitized,
        );
        si += 1;
    }
    *spans = out;
}

fn push_span(spans: &mut Vec<TokenSpan>, start: usize, end: usize, kind: TokenKind) {
    if start < end {
        if let Some(last) = spans.last()
            && start < last.range.end
        {
            return;
        }
        spans.push(TokenSpan {
            range: start..end,
            kind,
        });
    }
}

fn scan_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_number(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
    }
    if i + 1 < bytes.len() && bytes[i] == b'0' && matches!(bytes[i + 1], b'x' | b'X' | b'b' | b'B')
    {
        i += 2;
        while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < bytes.len()
        && (bytes[i].is_ascii_digit()
            || bytes[i] == b'.'
            || bytes[i] == b'_'
            || bytes[i] == b'e'
            || bytes[i] == b'E'
            || ((bytes[i] == b'+' || bytes[i] == b'-')
                && i > start
                && matches!(bytes[i - 1], b'e' | b'E')))
    {
        i += 1;
    }
    i
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn scan_ident(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() && is_ident_continue(bytes[i]) {
        i += 1;
    }
    i
}

fn tokenize_json(line: &str, spans: &mut Vec<TokenSpan>) {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                let end = scan_quoted(b, i, b'"');
                let mut k = end;
                while k < b.len() && b[k] == b' ' {
                    k += 1;
                }
                let kind = if b.get(k) == Some(&b':') {
                    TokenKind::Key
                } else {
                    TokenKind::String
                };
                push_span(spans, i, end, kind);
                i = end;
            }
            b'-' if b.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                let end = scan_number(b, i);
                push_span(spans, i, end, TokenKind::Number);
                i = end;
            }
            c if c.is_ascii_digit() => {
                let end = scan_number(b, i);
                push_span(spans, i, end, TokenKind::Number);
                i = end;
            }
            c if is_ident_start(c) => {
                let end = scan_ident(b, i);
                if matches!(&line[i..end], "true" | "false" | "null") {
                    push_span(spans, i, end, TokenKind::Keyword);
                }
                i = end;
            }
            _ => i += 1,
        }
    }
}

fn tokenize_toml(line: &str, spans: &mut Vec<TokenSpan>) {
    let b = line.as_bytes();
    let trimmed_start = b.iter().position(|&c| c != b' ').unwrap_or(b.len());
    if b.get(trimmed_start) == Some(&b'#') {
        push_span(spans, trimmed_start, b.len(), TokenKind::Comment);
        return;
    }
    if b.get(trimmed_start) == Some(&b'[')
        && let Some(close) = line[trimmed_start..].find(']')
    {
        let end = trimmed_start + close + 1;
        let end = if b.get(end) == Some(&b']') {
            end + 1
        } else {
            end
        };
        push_span(spans, trimmed_start, end, TokenKind::Key);
        if let Some(hash) = line[end..].find('#') {
            push_span(spans, end + hash, b.len(), TokenKind::Comment);
        }
        return;
    }
    let mut i = trimmed_start;
    if let Some(eq) = line[i..].find('=') {
        let eq_abs = i + eq;
        let key_end = line[i..eq_abs].trim_end().len() + i;
        push_span(spans, i, key_end, TokenKind::Key);
        i = eq_abs + 1;
    }
    scan_value_tokens(line, i, b'#', &["true", "false"], spans);
}

fn tokenize_yaml(line: &str, spans: &mut Vec<TokenSpan>) {
    let b = line.as_bytes();
    let trimmed_start = b.iter().position(|&c| c != b' ').unwrap_or(b.len());
    if b.get(trimmed_start) == Some(&b'#') {
        push_span(spans, trimmed_start, b.len(), TokenKind::Comment);
        return;
    }
    let mut i = trimmed_start;
    if b.get(i) == Some(&b'-') && b.get(i + 1) == Some(&b' ') {
        i += 2;
        while i < b.len() && b[i] == b' ' {
            i += 1;
        }
    }
    // Check for `key:` before any quote or comment.
    let rest = &line[i..];
    if !rest.starts_with('"')
        && !rest.starts_with('\'')
        && let Some(colon) = rest.find(':')
        && colon > 0
        && matches!(rest.as_bytes().get(colon + 1), None | Some(b' '))
    {
        let key_end = i + colon;
        push_span(spans, i, key_end, TokenKind::Key);
        i = key_end + 1;
    }
    scan_value_tokens(
        line,
        i,
        b'#',
        &["true", "false", "null", "yes", "no", "on", "off"],
        spans,
    );
}

fn tokenize_ini(line: &str, spans: &mut Vec<TokenSpan>) {
    let b = line.as_bytes();
    let trimmed_start = b.iter().position(|&c| c != b' ').unwrap_or(b.len());
    if matches!(b.get(trimmed_start), Some(b'#' | b';')) {
        push_span(spans, trimmed_start, b.len(), TokenKind::Comment);
        return;
    }
    if b.get(trimmed_start) == Some(&b'[')
        && let Some(close) = line[trimmed_start..].find(']')
    {
        push_span(
            spans,
            trimmed_start,
            trimmed_start + close + 1,
            TokenKind::Key,
        );
        return;
    }
    if let Some(eq) = line[trimmed_start..].find('=') {
        let eq_abs = trimmed_start + eq;
        let key_end = trimmed_start + line[trimmed_start..eq_abs].trim_end().len();
        push_span(spans, trimmed_start, key_end, TokenKind::Key);
        scan_value_tokens(
            line,
            eq_abs + 1,
            b'#',
            &["true", "false", "yes", "no"],
            spans,
        );
    }
}

fn scan_value_tokens(
    line: &str,
    mut i: usize,
    comment_ch: u8,
    keywords: &[&str],
    spans: &mut Vec<TokenSpan>,
) {
    let b = line.as_bytes();
    while i < b.len() {
        let c = b[i];
        if c == comment_ch && (i == 0 || b[i - 1] == b' ') {
            push_span(spans, i, b.len(), TokenKind::Comment);
            return;
        }
        if c == b'"' || c == b'\'' {
            let end = scan_quoted(b, i, c);
            push_span(spans, i, end, TokenKind::String);
            i = end;
        } else if c.is_ascii_digit() && (i == 0 || !is_ident_continue(b[i - 1])) {
            let end = scan_number(b, i);
            push_span(spans, i, end, TokenKind::Number);
            i = end;
        } else if is_ident_start(c) {
            let end = scan_ident(b, i);
            if keywords.contains(&&line[i..end]) {
                push_span(spans, i, end, TokenKind::Keyword);
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

fn tokenize_shell(line: &str, spans: &mut Vec<TokenSpan>) {
    const SHELL_KW: &[&str] = &[
        "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "until", "case",
        "esac", "function", "export", "local", "readonly", "return", "exit", "set", "unset",
        "source", "echo", "printf", "cd", "true", "false",
    ];
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'#' && (i == 0 || b[i - 1] == b' ' || b[i - 1] == b';') {
            push_span(spans, i, b.len(), TokenKind::Comment);
            return;
        }
        if c == b'"' || c == b'\'' {
            let end = scan_quoted(b, i, c);
            push_span(spans, i, end, TokenKind::String);
            i = end;
        } else if c == b'$' {
            let mut end = i + 1;
            if b.get(end) == Some(&b'{') {
                end += 1;
                while end < b.len() && b[end] != b'}' {
                    end += 1;
                }
                if end < b.len() {
                    end += 1;
                }
            } else {
                while end < b.len() && is_ident_continue(b[end]) {
                    end += 1;
                }
            }
            push_span(spans, i, end, TokenKind::Key);
            i = end.max(i + 1);
        } else if is_ident_start(c) {
            let end = scan_ident(b, i);
            if b.get(end) == Some(&b'=') {
                push_span(spans, i, end, TokenKind::Key);
            } else if SHELL_KW.contains(&&line[i..end]) {
                push_span(spans, i, end, TokenKind::Keyword);
            }
            i = end;
        } else if c.is_ascii_digit() && (i == 0 || !is_ident_continue(b[i - 1])) {
            let end = scan_number(b, i);
            push_span(spans, i, end, TokenKind::Number);
            i = end;
        } else {
            i += 1;
        }
    }
}

fn tokenize_python(line: &str, spans: &mut Vec<TokenSpan>) {
    const PY_KW: &[&str] = &[
        "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
        "elif", "else", "except", "False", "finally", "for", "from", "global", "if", "import",
        "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return", "True",
        "try", "while", "with", "yield",
    ];
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'#' {
            push_span(spans, i, b.len(), TokenKind::Comment);
            return;
        }
        if c == b'"' || c == b'\'' {
            let end = scan_quoted(b, i, c);
            push_span(spans, i, end, TokenKind::String);
            i = end;
        } else if c == b'@' && (i == 0 || b[i - 1] == b' ') {
            let mut end = i + 1;
            while end < b.len() && (is_ident_continue(b[end]) || b[end] == b'.') {
                end += 1;
            }
            push_span(spans, i, end, TokenKind::Type);
            i = end;
        } else if is_ident_start(c) {
            let end = scan_ident(b, i);
            let word = &line[i..end];
            if PY_KW.contains(&word) {
                push_span(spans, i, end, TokenKind::Keyword);
            } else if word.as_bytes()[0].is_ascii_uppercase() {
                push_span(spans, i, end, TokenKind::Type);
            }
            i = end;
        } else if c.is_ascii_digit() && (i == 0 || !is_ident_continue(b[i - 1])) {
            let end = scan_number(b, i);
            push_span(spans, i, end, TokenKind::Number);
            i = end;
        } else {
            i += 1;
        }
    }
}

fn tokenize_c_like(
    line: &str,
    keywords: &[&str],
    types: &[&str],
    rust_lifetimes: bool,
    spans: &mut Vec<TokenSpan>,
) {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            push_span(spans, i, b.len(), TokenKind::Comment);
            return;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let end = line[i + 2..]
                .find("*/")
                .map_or(b.len(), |off| i + 2 + off + 2);
            push_span(spans, i, end, TokenKind::Comment);
            i = end;
            continue;
        }
        if c == b'"' || c == b'`' {
            let end = scan_quoted(b, i, c);
            push_span(spans, i, end, TokenKind::String);
            i = end;
        } else if c == b'\'' {
            if rust_lifetimes
                && b.get(i + 1).is_some_and(|&n| is_ident_start(n))
                && b.get(i + 2) != Some(&b'\'')
            {
                let end = scan_ident(b, i + 1);
                push_span(spans, i, end, TokenKind::Type);
                i = end;
            } else {
                let end = scan_quoted(b, i, b'\'');
                push_span(spans, i, end, TokenKind::String);
                i = end;
            }
        } else if c == b'#' && (i == 0 || line[..i].bytes().all(|x| x == b' ')) {
            let mut end = i + 1;
            while end < b.len() && is_ident_continue(b[end]) {
                end += 1;
            }
            push_span(spans, i, end, TokenKind::Keyword);
            i = end;
        } else if is_ident_start(c) {
            let end = scan_ident(b, i);
            let word = &line[i..end];
            if keywords.contains(&word) {
                push_span(spans, i, end, TokenKind::Keyword);
            } else if types.contains(&word)
                || (word.len() > 1
                    && word.as_bytes()[0].is_ascii_uppercase()
                    && word.as_bytes().iter().any(u8::is_ascii_lowercase))
            {
                push_span(spans, i, end, TokenKind::Type);
            }
            i = end;
        } else if c.is_ascii_digit() && (i == 0 || !is_ident_continue(b[i - 1])) {
            let end = scan_number(b, i);
            push_span(spans, i, end, TokenKind::Number);
            i = end;
        } else {
            i += 1;
        }
    }
}

fn tokenize_markdown(line: &str, spans: &mut Vec<TokenSpan>) {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    if trimmed.starts_with('#') {
        push_span(spans, indent, line.len(), TokenKind::Key);
        return;
    }
    if trimmed.starts_with("```") {
        push_span(spans, indent, line.len(), TokenKind::Comment);
        return;
    }
    if trimmed.starts_with('>') {
        push_span(spans, indent, line.len(), TokenKind::Comment);
        return;
    }
    let b = line.as_bytes();
    let mut i = indent;
    while i < b.len() {
        if b[i] == b'`' {
            let end = line[i + 1..]
                .find('`')
                .map_or(b.len(), |off| i + 1 + off + 1);
            push_span(spans, i, end, TokenKind::String);
            i = end;
        } else {
            i += 1;
        }
    }
}

fn tokenize_log(line: &str, spans: &mut Vec<TokenSpan>) {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if is_ident_start(c) {
            let end = scan_ident(b, i);
            let word = &line[i..end];
            if matches!(word, "ERROR" | "FATAL" | "PANIC" | "CRIT" | "CRITICAL") {
                push_span(spans, i, end, TokenKind::Error);
            } else if matches!(word, "WARN" | "WARNING") {
                push_span(spans, i, end, TokenKind::Warn);
            } else if matches!(word, "INFO" | "DEBUG" | "TRACE") {
                push_span(spans, i, end, TokenKind::Keyword);
            }
            i = end;
        } else if c.is_ascii_digit() && (i == 0 || !is_ident_continue(b[i - 1])) {
            let mut end = i + 1;
            while end < b.len()
                && (b[end].is_ascii_digit() || matches!(b[end], b'-' | b':' | b'.' | b'T' | b'Z'))
            {
                end += 1;
            }
            if end - i >= 4 {
                push_span(spans, i, end, TokenKind::Number);
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

fn tokenize_dockerfile(line: &str, spans: &mut Vec<TokenSpan>) {
    const DOCKER_KW: &[&str] = &[
        "FROM",
        "RUN",
        "CMD",
        "LABEL",
        "EXPOSE",
        "ENV",
        "ADD",
        "COPY",
        "ENTRYPOINT",
        "VOLUME",
        "USER",
        "WORKDIR",
        "ARG",
        "ONBUILD",
        "STOPSIGNAL",
        "HEALTHCHECK",
        "SHELL",
        "AS",
    ];
    let b = line.as_bytes();
    let trimmed_start = b.iter().position(|&c| c != b' ').unwrap_or(b.len());
    if b.get(trimmed_start) == Some(&b'#') {
        push_span(spans, trimmed_start, b.len(), TokenKind::Comment);
        return;
    }
    let mut i = trimmed_start;
    if i < b.len() && is_ident_start(b[i]) {
        let end = scan_ident(b, i);
        let upper = line[i..end].to_ascii_uppercase();
        if DOCKER_KW.contains(&upper.as_str()) {
            push_span(spans, i, end, TokenKind::Keyword);
        }
        i = end;
    }
    scan_value_tokens(line, i, b'#', &[], spans);
}

fn tokenize_makefile(line: &str, spans: &mut Vec<TokenSpan>) {
    let b = line.as_bytes();
    let trimmed_start = b.iter().position(|&c| c != b' ').unwrap_or(b.len());
    if b.get(trimmed_start) == Some(&b'#') {
        push_span(spans, trimmed_start, b.len(), TokenKind::Comment);
        return;
    }
    if trimmed_start == 0
        && let Some(colon) = line.find(':')
        && colon > 0
        && !line[..colon].contains('=')
    {
        push_span(spans, 0, colon, TokenKind::Key);
        if let Some(hash) = line[colon..].find('#') {
            push_span(spans, colon + hash, b.len(), TokenKind::Comment);
        }
        return;
    }
    if let Some(eq) = line.find('=') {
        let key_end = line[..eq].trim_end_matches([' ', ':', '?', '+']).len();
        if key_end > trimmed_start {
            push_span(spans, trimmed_start, key_end, TokenKind::Key);
        }
        scan_value_tokens(line, eq + 1, b'#', &[], spans);
        return;
    }
    tokenize_shell(line, spans);
}

const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while",
];
const RUST_TYPES: &[&str] = &[
    "bool", "char", "str", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64",
    "i128", "isize", "f32", "f64", "String", "Vec", "Option", "Result", "Box", "Arc", "Rc",
];
const JSTS_KEYWORDS: &[&str] = &[
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "of",
    "private",
    "protected",
    "public",
    "readonly",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "undefined",
    "var",
    "void",
    "while",
    "yield",
];
const JSTS_TYPES: &[&str] = &[
    "any", "boolean", "never", "number", "object", "string", "symbol", "unknown", "Promise",
    "Array", "Record", "Map", "Set",
];
const GO_KEYWORDS: &[&str] = &[
    "break",
    "case",
    "chan",
    "const",
    "continue",
    "default",
    "defer",
    "else",
    "fallthrough",
    "for",
    "func",
    "go",
    "goto",
    "if",
    "import",
    "interface",
    "map",
    "package",
    "range",
    "return",
    "select",
    "struct",
    "switch",
    "type",
    "var",
    "true",
    "false",
    "nil",
];
const GO_TYPES: &[&str] = &[
    "bool", "byte", "error", "float32", "float64", "int", "int8", "int16", "int32", "int64",
    "rune", "string", "uint", "uint8", "uint16", "uint32", "uint64", "uintptr",
];
const C_KEYWORDS: &[&str] = &[
    "auto", "break", "case", "const", "continue", "default", "do", "else", "enum", "extern", "for",
    "goto", "if", "inline", "register", "restrict", "return", "sizeof", "static", "struct",
    "switch", "typedef", "union", "volatile", "while", "true", "false", "NULL", "nullptr",
];
const C_TYPES: &[&str] = &[
    "void", "char", "short", "int", "long", "float", "double", "signed", "unsigned", "bool",
    "size_t", "ssize_t", "uint8_t", "uint16_t", "uint32_t", "uint64_t", "int8_t", "int16_t",
    "int32_t", "int64_t",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_valid_spans(doc: &TextDocument) {
        for line in &doc.lines {
            let mut prev_end = 0usize;
            for sp in &line.spans {
                assert!(sp.range.start < sp.range.end, "empty span: {sp:?}");
                assert!(sp.range.end <= line.text.len(), "oob span: {sp:?}");
                assert!(
                    sp.range.start >= prev_end,
                    "overlapping/unsorted spans: prev_end={prev_end}, span={sp:?}"
                );
                assert!(
                    line.text.is_char_boundary(sp.range.start)
                        && line.text.is_char_boundary(sp.range.end),
                    "non-char-boundary span: {sp:?} in {:?}",
                    line.text
                );
                prev_end = sp.range.end;
            }
        }
    }

    #[test]
    fn utf8_valid_prefix_trims_incomplete_trailing_multibyte_when_truncated() {
        // "hello 🦀" -> crab emoji is 4 bytes (F0 9F A6 80). Cut after 1, 2, or 3 bytes.
        let full = "hello 🦀".as_bytes();
        for cut in 1..=3 {
            let slice = &full[..full.len() - cut];
            assert!(!is_binary_bytes(slice, true), "cut={cut} must stay text");
            assert!(
                is_binary_bytes(slice, false),
                "untruncated invalid UTF-8 is binary"
            );
            let trimmed = utf8_valid_prefix(slice);
            assert_eq!(std::str::from_utf8(trimmed).unwrap(), "hello ");
        }

        // Real invalid UTF-8 in the middle is still classified as binary even when truncated.
        let bad = b"hello \xFF world";
        assert!(is_binary_bytes(bad, true));
    }

    #[test]
    fn binary_detection_and_format_hints() {
        assert!(is_binary_bytes(b"abc\x00def", false));
        // >10% non-whitespace C0 control bytes
        let mut noisy = vec![b'a'; 80];
        noisy.extend_from_slice(&[0x01; 20]);
        assert!(is_binary_bytes(&noisy, false));
        // <=10% C0 controls stays text (and will be sanitized)
        let mut mostly_text = vec![b'a'; 95];
        mostly_text.extend_from_slice(&[0x1B; 5]);
        assert!(!is_binary_bytes(&mostly_text, false));

        assert_eq!(detect_binary_hint(b"\x7FELF\x02\x01"), Some("ELF"));
        let mut pe = vec![0u8; 80];
        pe[0..2].copy_from_slice(b"MZ");
        pe[60..64].copy_from_slice(&64u32.to_le_bytes());
        pe[64..68].copy_from_slice(b"PE\0\0");
        assert_eq!(detect_binary_hint(&pe), Some("PE"));
        assert_eq!(
            detect_binary_hint(&[0xCF, 0xFA, 0xED, 0xFE, 0, 0]),
            Some("Mach-O")
        );
        assert_eq!(detect_binary_hint(b"PK\x03\x04zip"), Some("ZIP"));
        assert_eq!(detect_binary_hint(&[0x1F, 0x8B, 0x08]), Some("GZIP"));
        assert_eq!(
            detect_binary_hint(&[0x28, 0xB5, 0x2F, 0xFD]),
            Some("Zstandard")
        );
        assert_eq!(detect_binary_hint(b"%PDF-1.7"), Some("PDF"));
        assert_eq!(detect_binary_hint(b"SQLite format 3\0data"), Some("SQLite"));
        let mut tar = vec![0u8; 265];
        tar[257..262].copy_from_slice(b"ustar");
        assert_eq!(detect_binary_hint(&tar), Some("TAR"));
        assert_eq!(
            detect_binary_hint(b"\0asm\x01\x00\x00\x00"),
            Some("WebAssembly")
        );
    }

    #[test]
    fn hex_dump_formats_rows_and_bounds_at_max_hex_bytes() {
        let (rows, trunc) = format_hex_dump(b"Hello\n");
        assert!(!trunc);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].starts_with("00000000  48 65 6c 6c 6f 0a "));
        assert!(rows[0].ends_with("|Hello.|"));

        let big = vec![0x41u8; MAX_HEX_BYTES + 128];
        let (rows, trunc) = format_hex_dump(&big);
        assert!(trunc);
        assert_eq!(rows.len(), MAX_HEX_BYTES / 16);
    }

    #[test]
    fn text_sanitization_escapes_controls_bidi_expands_tabs_and_caps_lines() {
        let hostile = "a\tb\r\nc\x1b[31m\u{202E}evil\u{200B}\u{FEFF}\x07\rd";
        let doc = build_text_document(hostile, SyntaxLang::Plain);
        assert_eq!(doc.lines.len(), 3);
        assert_eq!(doc.lines[0].text, "a    b");
        assert!(doc.lines[1].text.contains("⟦ESC⟧"));
        assert!(doc.lines[1].text.contains("⟦U+202E⟧"));
        assert!(doc.lines[1].text.contains("⟦U+200B⟧"));
        assert!(doc.lines[1].text.contains("⟦U+FEFF⟧"));
        assert!(doc.lines[1].text.contains("⟦BEL⟧"));
        assert!(!doc.lines[1].text.contains('\x1b'));
        assert!(!doc.lines[1].text.contains('\u{202e}'));
        assert_eq!(doc.sanitized_chars, 5);
        assert_eq!(doc.lines[2].text, "d");
        assert_valid_spans(&doc);

        // Long line cap
        let long = "x".repeat(MAX_LINE_CHARS + 50);
        let doc = build_text_document(&long, SyntaxLang::Plain);
        assert_eq!(doc.lines.len(), 1);
        assert!(doc.lines[0].text.ends_with("… (+50 chars)"));

        // Line count cap
        let many = "a\n".repeat(MAX_PREVIEW_LINES + 25);
        let doc = build_text_document(&many, SyntaxLang::Plain);
        assert_eq!(doc.lines.len(), MAX_PREVIEW_LINES);
        assert!(doc.lines_truncated);
    }

    #[test]
    fn pretty_json_enabled_only_when_untruncated_and_resanitized() {
        let raw = br#"{"msg":"hi\u202ebidi","n":42}"#;
        let fetch = PreviewFetch::Bytes {
            bytes: raw.to_vec(),
            truncated: false,
            total_size: Some(raw.len() as u64),
            stat_size: Some(raw.len() as u64),
            mtime: None,
            is_symlink: false,
        };
        let ClassifiedPreview::Text(tp) = classify_fetch("data.json", fetch) else {
            panic!("expected text");
        };
        assert_eq!(tp.lang, SyntaxLang::Json);
        let pretty = tp.pretty_json.expect("pretty json");
        assert!(pretty.lines.len() >= 4);
        assert!(pretty.sanitized_chars >= 1);
        assert!(pretty.lines.iter().any(|l| l.text.contains("⟦U+202E⟧")));
        assert!(!pretty.lines.iter().any(|l| l.text.contains('\u{202e}')));
        assert_valid_spans(&pretty);

        // Truncated JSON must NOT produce pretty_json.
        let trunc_fetch = PreviewFetch::Bytes {
            bytes: raw.to_vec(),
            truncated: true,
            total_size: Some(999),
            stat_size: Some(999),
            mtime: None,
            is_symlink: false,
        };
        let ClassifiedPreview::Text(tp2) = classify_fetch("data.json", trunc_fetch) else {
            panic!("expected text");
        };
        assert!(tp2.pretty_json.is_none());
    }

    #[test]
    fn syntax_highlighter_covers_all_languages_with_valid_spans() {
        let samples = [
            ("config.json", r#"{"key": "val", "num": 123, "ok": true}"#),
            (
                "Cargo.toml",
                "[package]\nname = \"neko\" # comment\nver = 1",
            ),
            ("app.yaml", "# top\nservice:\n  port: 8080\n  enabled: true"),
            (
                "deploy.sh",
                "#!/bin/sh\nexport FOO=\"bar\"\nif [ $FOO ]; then echo 1; fi",
            ),
            ("app.ini", "; comment\n[section]\nkey = \"value\" # inline"),
            (
                "main.rs",
                "pub fn main() -> Result<(), String> { let x: &'a str = \"hi\x1b\"; }",
            ),
            ("script.py", "@decorator\ndef run(x):\n    return True # 42"),
            (
                "index.ts",
                "export async function f(x: number): Promise<string> { return `ok`; }",
            ),
            ("main.go", "package main\nfunc run() error { return nil }"),
            (
                "util.c",
                "#include <stdio.h>\nint main(void) { /* ok */ return 0; }",
            ),
            ("README.md", "# Title\nUse `cargo test` here\n> quote"),
            (
                "server.log",
                "2026-12-07T10:00:00Z ERROR failed\n2026-12-07T10:00:01Z WARN slow",
            ),
            ("Dockerfile", "FROM debian:13\nRUN echo \"hello\" # build"),
            ("Makefile", "all: build\n\techo \"ok\"\nCC := clang"),
        ];
        for (name, content) in samples {
            let lang = SyntaxLang::from_filename(name);
            assert_ne!(lang, SyntaxLang::Plain, "expected syntax for {name}");
            let doc = build_text_document(content, lang);
            assert_valid_spans(&doc);
            assert!(
                doc.lines.iter().any(|l| !l.spans.is_empty()),
                "expected at least one highlight span for {name}"
            );
        }
    }

    #[test]
    fn sanitized_tokens_never_produce_overlapping_spans_in_any_language() {
        let all_langs = [
            SyntaxLang::Plain,
            SyntaxLang::Json,
            SyntaxLang::Toml,
            SyntaxLang::Yaml,
            SyntaxLang::Shell,
            SyntaxLang::Ini,
            SyntaxLang::Rust,
            SyntaxLang::Python,
            SyntaxLang::JsTs,
            SyntaxLang::Go,
            SyntaxLang::C,
            SyntaxLang::Markdown,
            SyntaxLang::Log,
            SyntaxLang::Dockerfile,
            SyntaxLang::Makefile,
        ];
        let inputs = [
            "\u{202E}\u{200B}\u{0085}\x1b",
            "x = \"\u{202E}123\u{200B}456\u{0085}\x1b\" # \u{202E}end",
            "2026-12-07T00:00:00Z \u{202E}ERROR\u{200B} \x1b[31m",
            "{\"k\u{202E}\": \u{200B}123, \"v\": \"\x1b\"}",
        ];
        for lang in all_langs {
            for input in inputs {
                let doc = build_text_document(input, lang);
                assert_valid_spans(&doc);
            }
        }
    }

    #[test]
    fn sanitize_line_caps_at_first_overflowing_control_char_without_emitting_trailing_chars() {
        let mut raw = "a".repeat(MAX_LINE_CHARS - 2);
        raw.push('\x1b');
        raw.push_str("XY");
        let doc = build_text_document(&raw, SyntaxLang::Plain);
        assert_eq!(doc.lines.len(), 1);
        assert_eq!(
            doc.sanitized_chars, 0,
            "capped control char must not increment sanitized_chars"
        );
        let text = &doc.lines[0].text;
        assert!(
            text.ends_with("… (+3 chars)"),
            "expected +3 chars suffix, got: {:?}",
            &text[text.len().saturating_sub(32)..]
        );
        assert!(
            !text.contains("XY"),
            "trailing chars after capped control char must not be emitted"
        );
        assert!(!text.contains("⟦ESC⟧"));
        assert!(!text.contains('\x1b'));
    }
}
