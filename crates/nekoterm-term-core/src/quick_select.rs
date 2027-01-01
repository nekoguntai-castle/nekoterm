//! Quick-Select Hints Overlay scanner, prefix-free home-row labeler, and incremental filter
//! state machine. Zero external regex dependencies; linear-time, ReDoS-proof, UI-agnostic.

use std::collections::BTreeMap;
use std::net::Ipv6Addr;
use std::str::FromStr;

/// Maximum raw byte length scanned inside a single quoted string candidate (bounds scan work).
const MAX_QUOTED_BYTES: usize = 256 * 4;

/// Home-row-first 26-letter alphabet used to assign Quick-Select hint labels.
pub const HINT_ALPHABET: &[u8; 26] = b"asdfghjklqwertyuiopzxcvbnm";

/// Maximum hints labeled on one viewport (`26 * 26` strictly prefix-free 1+2-letter codes).
pub const MAX_HINTS: usize = 26 * 26;

/// Longest OSC 8 hyperlink URI accepted from a cell.
const MAX_HYPERLINK_BYTES: usize = 2048;

/// A single row of the visible terminal viewport fed into [`scan_viewport`].
pub trait ViewportRow {
    fn cols(&self) -> usize;
    /// True if this row soft-wraps onto the following row (`WRAPLINE`).
    fn wrapped(&self) -> bool;
    /// Character at `col`, or `'\0'` for a wide-character trailing spacer cell.
    fn cell_char(&self, col: usize) -> char;
    /// OSC 8 hyperlink URI attached to `col`, if any.
    fn cell_hyperlink(&self, col: usize) -> Option<&str>;
}

/// Category of a Quick-Select match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HintKind {
    Hyperlink,
    Url,
    Uuid,
    IpAddr,
    K8sPod,
    FilePath,
    Hash,
    Quoted,
}

/// One highlighted cell range on a visible viewport row (inclusive `start_col..=end_col`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HintSpan {
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize,
}

/// One selectable item detected in the viewport, with its assigned prefix-free hint label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickSelectHint {
    pub label: String,
    pub value: String,
    pub kind: HintKind,
    pub spans: Vec<HintSpan>,
}

/// Incremental filter state for an open Quick-Select overlay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickSelectState {
    pub hints: Vec<QuickSelectHint>,
    pub input: String,
    /// Set to `true` as soon as the user types an uppercase letter (`Shift`) to paste instead of copy.
    pub paste_mode: bool,
}

/// Result of handling one key press inside Quick-Select mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuickSelectOutcome {
    /// Prefix filter updated; overlay stays open.
    Filtered,
    /// Key did not match any remaining hint; overlay stays open unchanged.
    Rejected,
    /// Exact hint matched!
    Selected { value: String, paste: bool },
    /// Overlay cancelled (`Escape` / `Ctrl+c`).
    Cancelled,
}

impl QuickSelectState {
    pub fn new(hints: Vec<QuickSelectHint>) -> Self {
        Self {
            hints,
            input: String::new(),
            paste_mode: false,
        }
    }

    /// Hints whose label matches the current typed prefix.
    pub fn matching_hints(&self) -> impl Iterator<Item = &QuickSelectHint> {
        self.hints
            .iter()
            .filter(|h| h.label.starts_with(self.input.as_str()))
    }

    /// Advance the incremental filter state machine on one key press.
    pub fn handle_key(
        &mut self,
        key: &str,
        key_char: Option<&str>,
        ctrl: bool,
        alt: bool,
        shift: bool,
    ) -> QuickSelectOutcome {
        let key_lower = key.to_ascii_lowercase();
        if key_lower == "escape" || (ctrl && !alt && key_lower == "c") {
            return QuickSelectOutcome::Cancelled;
        }
        if key_lower == "backspace" && !ctrl && !alt {
            self.input.pop();
            if self.input.is_empty() {
                self.paste_mode = false;
            }
            return QuickSelectOutcome::Filtered;
        }
        if ctrl || alt {
            return QuickSelectOutcome::Rejected;
        }

        let letter = key_char
            .filter(|s| s.len() == 1)
            .and_then(|s| s.chars().next())
            .filter(|c| c.is_ascii_alphabetic())
            .or_else(|| {
                (key.len() == 1)
                    .then(|| key.chars().next())
                    .flatten()
                    .filter(|c| c.is_ascii_alphabetic())
            });
        let Some(ch) = letter else {
            return QuickSelectOutcome::Rejected;
        };

        let is_upper = ch.is_ascii_uppercase() || shift;
        let lower = ch.to_ascii_lowercase();
        let mut candidate = String::with_capacity(self.input.len() + 1);
        candidate.push_str(&self.input);
        candidate.push(lower);

        let has_prefix = self
            .hints
            .iter()
            .any(|h| h.label.starts_with(candidate.as_str()));
        if !has_prefix {
            return QuickSelectOutcome::Rejected;
        }

        if is_upper {
            self.paste_mode = true;
        }

        if let Some(exact) = self.hints.iter().find(|h| h.label == candidate) {
            return QuickSelectOutcome::Selected {
                value: exact.value.clone(),
                paste: self.paste_mode,
            };
        }

        self.input = candidate;
        QuickSelectOutcome::Filtered
    }
}

/// Generate `count` (capped at [`MAX_HINTS`]) strictly **prefix-free** home-row-first hint labels.
///
/// - For `count <= 26`: 1-letter labels (`a`, `s`, `d`, ...).
/// - For `27..=676`: reserves the minimal suffix of `HINT_ALPHABET` as 2-letter prefixes so no
///   1-letter label is ever a prefix of any 2-letter label, keeping home-row keys 1-letter for
///   up to 451 items.
pub fn generate_labels(count: usize) -> Vec<String> {
    let n = count.min(MAX_HINTS);
    if n == 0 {
        return Vec::new();
    }
    let alpha_len = HINT_ALPHABET.len();
    if n <= alpha_len {
        return HINT_ALPHABET[..n]
            .iter()
            .map(|&b| (b as char).to_string())
            .collect();
    }
    let prefix_count = (n - alpha_len).div_ceil(alpha_len - 1);
    let single_count = alpha_len - prefix_count;
    let mut labels = Vec::with_capacity(n);
    for &b in &HINT_ALPHABET[..single_count] {
        labels.push((b as char).to_string());
    }
    'outer: for &first in &HINT_ALPHABET[single_count..] {
        for &second in HINT_ALPHABET {
            if labels.len() >= n {
                break 'outer;
            }
            let mut s = String::with_capacity(2);
            s.push(first as char);
            s.push(second as char);
            labels.push(s);
        }
    }
    labels
}

#[derive(Clone, Copy)]
struct MappedChar {
    byte_start: usize,
    byte_end: usize,
    row: usize,
    col: usize,
    wide: bool,
}

#[derive(Clone, Debug)]
struct Candidate {
    start: usize,
    end: usize,
    priority: u8,
    kind: HintKind,
    value: String,
}

/// Scan all visible rows of a terminal viewport and return deduplicated, labeled hints in reading
/// order.
pub fn scan_viewport<R: ViewportRow>(rows: &[R]) -> Vec<QuickSelectHint> {
    let mut raw_hints: Vec<(HintKind, String, Vec<HintSpan>)> = Vec::new();

    let mut r = 0;
    while r < rows.len() {
        let r_start = r;
        while r + 1 < rows.len() && rows[r].wrapped() {
            r += 1;
        }
        let r_end = r;
        scan_logical_line(rows, r_start, r_end, &mut raw_hints);
        r = r_end + 1;
    }

    if raw_hints.len() > MAX_HINTS {
        raw_hints.truncate(MAX_HINTS);
    }

    let labels = generate_labels(raw_hints.len());
    raw_hints
        .into_iter()
        .zip(labels)
        .map(|((kind, value, spans), label)| QuickSelectHint {
            label,
            value,
            kind,
            spans,
        })
        .collect()
}

fn scan_logical_line<R: ViewportRow>(
    rows: &[R],
    r_start: usize,
    r_end: usize,
    out: &mut Vec<(HintKind, String, Vec<HintSpan>)>,
) {
    let mut text = String::new();
    let mut mapped: Vec<MappedChar> = Vec::new();
    let mut candidates: Vec<Candidate> = Vec::new();

    // Build flattened text + byte->cell map and extract OSC 8 hyperlink runs in one pass.
    let mut active_link: Option<(String, usize, usize)> = None; // (uri, start_byte, end_byte)
    let flush_link =
        |active: &mut Option<(String, usize, usize)>, text: &str, cands: &mut Vec<Candidate>| {
            if let Some((uri, s, e)) = active.take()
                && !uri.is_empty()
                && uri.len() <= MAX_HYPERLINK_BYTES
                && !uri.chars().any(char::is_control)
                && s < e
            {
                let slice = &text[s..e];
                let lead = slice.len() - slice.trim_start().len();
                let trimmed = slice.trim();
                if !trimmed.is_empty() {
                    let ts = s + lead;
                    let te = ts + trimmed.len();
                    cands.push(Candidate {
                        start: ts,
                        end: te,
                        priority: 8,
                        kind: HintKind::Hyperlink,
                        value: uri,
                    });
                }
            }
        };

    for (row_idx, row) in rows.iter().enumerate().take(r_end + 1).skip(r_start) {
        let cols = row.cols();
        for col in 0..cols {
            let ch = row.cell_char(col);
            if ch == '\0' {
                continue;
            }
            let wide = col + 1 < cols && row.cell_char(col + 1) == '\0';
            let byte_start = text.len();
            text.push(ch);
            let byte_end = text.len();
            mapped.push(MappedChar {
                byte_start,
                byte_end,
                row: row_idx,
                col,
                wide,
            });
            match row.cell_hyperlink(col) {
                Some(uri) => {
                    if let Some((cur_uri, _, cur_end)) = active_link.as_mut()
                        && cur_uri == uri
                    {
                        *cur_end = byte_end;
                    } else {
                        flush_link(&mut active_link, &text, &mut candidates);
                        active_link = Some((uri.to_string(), byte_start, byte_end));
                    }
                }
                None => flush_link(&mut active_link, &text, &mut candidates),
            }
        }
    }
    flush_link(&mut active_link, &text, &mut candidates);

    if text.trim().is_empty() {
        return;
    }

    scan_urls(&text, &mut candidates);
    scan_uuids(&text, &mut candidates);
    scan_ipv4(&text, &mut candidates);
    scan_ipv6(&text, &mut candidates);
    scan_k8s_pods(&text, &mut candidates);
    scan_file_paths(&text, &mut candidates);
    scan_hex_hashes(&text, &mut candidates);
    scan_quoted(&text, &mut candidates);

    if candidates.is_empty() {
        return;
    }

    // Higher priority first, then longer span, then earlier start.
    candidates.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| (b.end - b.start).cmp(&(a.end - a.start)))
            .then_with(|| a.start.cmp(&b.start))
    });

    let mut accepted: BTreeMap<usize, Candidate> = BTreeMap::new();
    for cand in candidates {
        if cand.start >= cand.end {
            continue;
        }
        let prev_overlaps = accepted
            .range(..=cand.start)
            .next_back()
            .is_some_and(|(_, prev)| prev.end > cand.start);
        if prev_overlaps {
            continue;
        }
        let next_overlaps = accepted
            .range(cand.start..)
            .next()
            .is_some_and(|(_, next)| cand.end > next.start);
        if !next_overlaps {
            accepted.insert(cand.start, cand);
        }
    }

    for cand in accepted.into_values() {
        let spans = byte_range_to_spans(&mapped, cand.start, cand.end);
        if !spans.is_empty() {
            out.push((cand.kind, cand.value, spans));
        }
    }
}

fn byte_range_to_spans(mapped: &[MappedChar], start: usize, end: usize) -> Vec<HintSpan> {
    let first = mapped.partition_point(|m| m.byte_end <= start);
    let mut spans: Vec<HintSpan> = Vec::new();
    for m in &mapped[first..] {
        if m.byte_start >= end {
            break;
        }
        let col_end = if m.wide { m.col + 1 } else { m.col };
        if let Some(last) = spans.last_mut()
            && last.row == m.row
            && m.col <= last.end_col + 1
        {
            last.end_col = last.end_col.max(col_end);
        } else {
            spans.push(HintSpan {
                row: m.row,
                start_col: m.col,
                end_col: col_end,
            });
        }
    }
    spans
}

fn byte_before(bytes: &[u8], i: usize) -> Option<u8> {
    i.checked_sub(1).and_then(|j| bytes.get(j).copied())
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_id_boundary_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

// ---------------------------------------------------------------------------
// 2. URLs (priority 7)
// ---------------------------------------------------------------------------

fn scan_urls(text: &str, out: &mut Vec<Candidate>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let scheme_len = if rest.starts_with(b"https://") {
            8
        } else if rest.starts_with(b"http://") {
            7
        } else {
            i += 1;
            continue;
        };
        if byte_before(bytes, i).is_some_and(is_word_byte) {
            i += scheme_len;
            continue;
        }
        let scan_start = i + scheme_len;
        let max_end = (i + MAX_HYPERLINK_BYTES + 64).min(bytes.len());
        let mut end = scan_start;
        for (rel, ch) in text[scan_start..].char_indices() {
            if ch.is_whitespace() || ch.is_control() || matches!(ch, '"' | '\'' | '`' | '<' | '>') {
                end = scan_start + rel;
                break;
            }
            let next_end = scan_start + rel + ch.len_utf8();
            end = next_end;
            if next_end >= max_end {
                break;
            }
        }
        let trimmed = trim_url_trailing(&text[i..end]);
        let trimmed_end = i + trimmed.len();
        let after_scheme = &trimmed[scheme_len..];
        if !after_scheme.is_empty()
            && !after_scheme.starts_with(['/', '?', '#', ':', '.'])
            && trimmed.len() <= MAX_HYPERLINK_BYTES
        {
            out.push(Candidate {
                start: i,
                end: trimmed_end,
                priority: 7,
                kind: HintKind::Url,
                value: trimmed.to_string(),
            });
            i = trimmed_end;
        } else {
            i = end.max(i + scheme_len);
        }
    }
}

fn trim_url_trailing(mut s: &str) -> &str {
    let mut open_paren = 0usize;
    let mut close_paren = 0usize;
    let mut open_bracket = 0usize;
    let mut close_bracket = 0usize;
    let mut open_brace = 0usize;
    let mut close_brace = 0usize;
    for b in s.bytes() {
        match b {
            b'(' => open_paren += 1,
            b')' => close_paren += 1,
            b'[' => open_bracket += 1,
            b']' => close_bracket += 1,
            b'{' => open_brace += 1,
            b'}' => close_brace += 1,
            _ => {}
        }
    }
    while let Some(last) = s.chars().next_back() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' if close_paren > open_paren => {
                close_paren -= 1;
                true
            }
            ']' if close_bracket > open_bracket => {
                close_bracket -= 1;
                true
            }
            '}' if close_brace > open_brace => {
                close_brace -= 1;
                true
            }
            _ => false,
        };
        if strip {
            s = &s[..s.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    s
}

// ---------------------------------------------------------------------------
// 3. UUIDs (priority 6)
// ---------------------------------------------------------------------------

fn scan_uuids(text: &str, out: &mut Vec<Candidate>) {
    let b = text.as_bytes();
    if b.len() < 36 {
        return;
    }
    let mut i = 0;
    while i + 36 <= b.len() {
        if b[i + 8] == b'-'
            && b[i + 13] == b'-'
            && b[i + 18] == b'-'
            && b[i + 23] == b'-'
            && !byte_before(b, i).is_some_and(is_id_boundary_byte)
            && !b.get(i + 36).copied().is_some_and(is_id_boundary_byte)
            && is_uuid_slice(&b[i..i + 36])
        {
            out.push(Candidate {
                start: i,
                end: i + 36,
                priority: 6,
                kind: HintKind::Uuid,
                value: text[i..i + 36].to_string(),
            });
            i += 36;
        } else {
            i += 1;
        }
    }
}

fn is_uuid_slice(s: &[u8]) -> bool {
    if s.len() != 36 {
        return false;
    }
    for (idx, &ch) in s.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// 4. IPv4 & IPv6 (priority 5)
// ---------------------------------------------------------------------------

fn parse_u8_octet(b: &[u8]) -> Option<u8> {
    if b.is_empty() || b.len() > 3 || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if b.len() > 1 && b[0] == b'0' {
        return None;
    }
    std::str::from_utf8(b).ok()?.parse::<u8>().ok()
}

fn parse_port(b: &[u8]) -> Option<u16> {
    if b.is_empty() || b.len() > 5 || b[0] == b'0' || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(b)
        .ok()?
        .parse::<u16>()
        .ok()
        .filter(|&p| p > 0)
}

fn parse_cidr(b: &[u8], max_bits: u8) -> Option<u8> {
    if b.is_empty() || b.len() > 3 || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if b.len() > 1 && b[0] == b'0' {
        return None;
    }
    std::str::from_utf8(b)
        .ok()?
        .parse::<u8>()
        .ok()
        .filter(|&n| n <= max_bits)
}

fn scan_ipv4(text: &str, out: &mut Vec<Candidate>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() || byte_before(b, i).is_some_and(|p| is_word_byte(p) || p == b'.')
        {
            i += 1;
            continue;
        }
        let mut pos = i;
        let mut ok = true;
        for part in 0..4 {
            let start = pos;
            while pos < b.len() && b[pos].is_ascii_digit() && pos - start < 4 {
                pos += 1;
            }
            if parse_u8_octet(&b[start..pos]).is_none() {
                ok = false;
                break;
            }
            if part < 3 {
                if b.get(pos) != Some(&b'.') {
                    ok = false;
                    break;
                }
                pos += 1;
            }
        }
        if !ok {
            i += 1;
            continue;
        }
        // Optional :port or /cidr.
        let ip_end = pos;
        let mut full_end = ip_end;
        if b.get(ip_end) == Some(&b':') {
            let ps = ip_end + 1;
            let mut pe = ps;
            while pe < b.len() && b[pe].is_ascii_digit() {
                pe += 1;
            }
            if parse_port(&b[ps..pe]).is_some() {
                full_end = pe;
            }
        } else if b.get(ip_end) == Some(&b'/') {
            let cs = ip_end + 1;
            let mut ce = cs;
            while ce < b.len() && b[ce].is_ascii_digit() {
                ce += 1;
            }
            if parse_cidr(&b[cs..ce], 32).is_some() {
                full_end = ce;
            }
        }
        if b.get(full_end)
            .copied()
            .is_some_and(|n| is_word_byte(n) || n == b'.')
        {
            i += 1;
            continue;
        }
        out.push(Candidate {
            start: i,
            end: full_end,
            priority: 5,
            kind: HintKind::IpAddr,
            value: text[i..full_end].to_string(),
        });
        i = full_end;
    }
}

fn scan_ipv6(text: &str, out: &mut Vec<Candidate>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        // Bracketed `[addr]` or `[addr]:port` (max IPv6 literal length is 45 bytes).
        if b[i] == b'[' {
            let search_end = (i + 1 + 46).min(b.len());
            if let Some(rel_close) = b[i + 1..search_end].iter().position(|&c| c == b']') {
                let close = i + 1 + rel_close;
                let inner = &text[i + 1..close];
                if inner.len() >= 3 && inner.contains(':') && Ipv6Addr::from_str(inner).is_ok() {
                    let mut end = close + 1;
                    if b.get(end) == Some(&b':') {
                        let ps = end + 1;
                        let mut pe = ps;
                        while pe < b.len() && b[pe].is_ascii_digit() {
                            pe += 1;
                        }
                        if parse_port(&b[ps..pe]).is_some() {
                            end = pe;
                        }
                    }
                    out.push(Candidate {
                        start: i,
                        end,
                        priority: 5,
                        kind: HintKind::IpAddr,
                        value: text[i..end].to_string(),
                    });
                    i = end;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        // Bare IPv6 token: starts with hex digit or ':'.
        if !(b[i].is_ascii_hexdigit() || b[i] == b':') {
            i += 1;
            continue;
        }
        if byte_before(b, i).is_some_and(|p| is_word_byte(p) || p == b':' || p == b'.' || p == b'/')
        {
            i += 1;
            continue;
        }
        let mut end = i;
        let mut colons = 0usize;
        while end < b.len()
            && (b[end].is_ascii_hexdigit() || b[end] == b':' || b[end] == b'.')
            && end - i <= 45
        {
            if b[end] == b':' {
                colons += 1;
            }
            end += 1;
        }
        // Trim a single trailing colon/dot that is punctuation (e.g. `fe80::1:`), unless it
        // leaves a double colon at the end like `2001:db8::`.
        while end > i + 2 && (b[end - 1] == b'.' || (b[end - 1] == b':' && b[end - 2] != b':')) {
            if b[end - 1] == b':' {
                colons = colons.saturating_sub(1);
            }
            end -= 1;
        }
        if colons >= 2 && end - i >= 3 {
            let addr_str = &text[i..end];
            if Ipv6Addr::from_str(addr_str).is_ok() {
                let mut full_end = end;
                if b.get(end) == Some(&b'/') {
                    let cs = end + 1;
                    let mut ce = cs;
                    while ce < b.len() && b[ce].is_ascii_digit() {
                        ce += 1;
                    }
                    if parse_cidr(&b[cs..ce], 128).is_some() {
                        full_end = ce;
                    }
                }
                if !b
                    .get(full_end)
                    .copied()
                    .is_some_and(|n| is_word_byte(n) || n == b':' || n == b'.')
                {
                    out.push(Candidate {
                        start: i,
                        end: full_end,
                        priority: 5,
                        kind: HintKind::IpAddr,
                        value: text[i..full_end].to_string(),
                    });
                    i = full_end;
                    continue;
                }
            }
        }
        i = end.max(i + 1);
    }
}

// ---------------------------------------------------------------------------
// 5. Kubernetes pod names (priority 4)
// ---------------------------------------------------------------------------

fn is_k8s_char(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'
}

fn is_k8s_boundary_excluded(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/')
}

fn scan_k8s_pods(text: &str, out: &mut Vec<Candidate>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_lowercase() || byte_before(b, i).is_some_and(is_k8s_boundary_excluded) {
            i += 1;
            continue;
        }
        let mut end = i;
        while end < b.len() && is_k8s_char(b[end]) {
            end += 1;
        }
        let tok = &text[i..end];
        let boundary_after_ok = !b.get(end).copied().is_some_and(is_k8s_boundary_excluded);
        if boundary_after_ok && tok.len() <= 253 && is_k8s_pod_name(tok) {
            out.push(Candidate {
                start: i,
                end,
                priority: 4,
                kind: HintKind::K8sPod,
                value: tok.to_string(),
            });
        }
        i = end.max(i + 1);
    }
}

fn is_k8s_pod_name(tok: &str) -> bool {
    if tok.starts_with('-') || tok.ends_with('-') || tok.contains("--") {
        return false;
    }
    let parts: Vec<&str> = tok.split('-').collect();
    if parts.len() < 3 {
        return false;
    }
    let last = parts[parts.len() - 1];
    let second_last = parts[parts.len() - 2];
    let head = &parts[..parts.len() - 2];

    // Deployment ReplicaSet pod: `<name>-[0-9a-f]{8,10}-[a-z0-9]{5}` (also allowing k8s
    // safe-encoded lowercase alnum ReplicaSet hashes of length 8..=10 containing at least one digit).
    let valid_rs_hash = (8..=10).contains(&second_last.len())
        && second_last
            .bytes()
            .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
        && (second_last.bytes().all(|c| c.is_ascii_hexdigit())
            || (second_last.bytes().any(|c| c.is_ascii_digit())
                && second_last.bytes().any(|c| c.is_ascii_lowercase())));
    let valid_pod_suffix = last.len() == 5
        && last
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let head_has_alpha = head
        .iter()
        .any(|p| p.bytes().any(|c| c.is_ascii_lowercase()));
    if valid_rs_hash
        && valid_pod_suffix
        && head_has_alpha
        && !head.iter().any(|p| p.is_empty())
        && (second_last.bytes().any(|c| c.is_ascii_digit())
            || last.bytes().any(|c| c.is_ascii_digit()))
    {
        return true;
    }

    // StatefulSet pod: `<seg1>-<seg2>(-<segN>)*-<ordinal>` (ordinal 0..=999).
    let valid_ordinal = (1..=3).contains(&last.len())
        && last.bytes().all(|c| c.is_ascii_digit())
        && (last.len() == 1 || !last.starts_with('0'));
    if valid_ordinal && tok.len() <= 63 {
        let name_parts = &parts[..parts.len() - 1];
        let all_valid_segs = name_parts.len() >= 2
            && name_parts[0].len() >= 2
            && name_parts
                .iter()
                .all(|p| !p.is_empty() && p.as_bytes()[0].is_ascii_lowercase());
        if all_valid_segs {
            return true;
        }
    }

    false
}

// ---------------------------------------------------------------------------
// 6. File paths (priority 3)
// ---------------------------------------------------------------------------

fn is_path_delim(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>' | '{' | '}' | ',' | ';'
        )
}

fn scan_file_paths(text: &str, out: &mut Vec<Candidate>) {
    let mut i = 0;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        if is_path_delim(ch) {
            i += ch.len_utf8();
            continue;
        }
        let tok_start = i;
        while i < bytes.len() {
            let Some(c) = text[i..].chars().next() else {
                break;
            };
            if is_path_delim(c) {
                break;
            }
            i += c.len_utf8();
        }
        let raw = &text[tok_start..i];
        // Handle `key=/abs/path` or `file:src/foo.rs`? Only split on `=` prefix when right side
        // clearly starts a path.
        let (sub_off, candidate_raw) = if let Some(eq) = raw.find('=') {
            let rhs = &raw[eq + 1..];
            if rhs.starts_with('/')
                || rhs.starts_with("./")
                || rhs.starts_with("../")
                || rhs.starts_with("~/")
                || rhs.contains('/')
            {
                (eq + 1, rhs)
            } else {
                (0, raw)
            }
        } else {
            (0, raw)
        };

        let trimmed = trim_path_trailing(candidate_raw);
        if trimmed.is_empty() || trimmed.len() > 1024 {
            continue;
        }
        if is_valid_file_path(trimmed) {
            let s = tok_start + sub_off;
            let e = s + trimmed.len();
            out.push(Candidate {
                start: s,
                end: e,
                priority: 3,
                kind: HintKind::FilePath,
                value: trimmed.to_string(),
            });
        }
    }
}

fn trim_path_trailing(mut s: &str) -> &str {
    loop {
        if let Some(rest) = s.strip_suffix(['.', ',', ';', '!', '?']) {
            s = rest;
        } else if let Some(rest) = s.strip_suffix(':') {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn strip_optional_line_col(s: &str) -> (&str, bool) {
    if let Some(c1) = s.rfind(':') {
        let tail1 = &s[c1 + 1..];
        if !tail1.is_empty()
            && tail1.len() <= 7
            && tail1.bytes().all(|b| b.is_ascii_digit())
            && tail1.parse::<u32>().ok().is_some_and(|n| n > 0)
        {
            let before1 = &s[..c1];
            if let Some(c2) = before1.rfind(':') {
                let tail2 = &before1[c2 + 1..];
                if !tail2.is_empty()
                    && tail2.len() <= 7
                    && tail2.bytes().all(|b| b.is_ascii_digit())
                    && tail2.parse::<u32>().ok().is_some_and(|n| n > 0)
                {
                    return (&before1[..c2], true);
                }
            }
            return (before1, true);
        }
    }
    (s, false)
}

fn is_valid_file_path(s: &str) -> bool {
    if s.contains("://") || s.contains("//") || s.contains('\\') {
        return false;
    }
    let (path, has_loc) = strip_optional_line_col(s);
    if path.is_empty() || path.contains(':') {
        return false;
    }
    // Allowed ASCII path characters.
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'~' | b'+'))
    {
        return false;
    }

    let explicit_prefix = path.starts_with('/')
        || path.starts_with("./")
        || path.starts_with("../")
        || path.starts_with("~/");

    if explicit_prefix {
        // Must have non-empty content after the prefix.
        let rest = path
            .strip_prefix("~/")
            .or_else(|| path.strip_prefix("../"))
            .or_else(|| path.strip_prefix("./"))
            .or_else(|| path.strip_prefix('/'))
            .unwrap_or("");
        if rest.is_empty() || rest == "/" || rest == "." || rest == ".." {
            return false;
        }
        // Single-segment `/123` is often a port/fraction, require at least one alpha or a second `/`.
        if path.starts_with('/')
            && !rest.contains('/')
            && !rest.bytes().any(|b| b.is_ascii_alphabetic())
        {
            return false;
        }
        return true;
    }

    // Relative path without explicit `./` prefix: must contain `/` AND (an extension or `:line`).
    if !path.contains('/') {
        return false;
    }
    let first_b = path.as_bytes()[0];
    if !(first_b.is_ascii_alphanumeric() || first_b == b'.' || first_b == b'_') {
        return false;
    }
    let last_seg = path.rsplit('/').next().unwrap_or("");
    if last_seg.is_empty() || last_seg == "." || last_seg == ".." {
        return false;
    }
    if has_loc {
        return true;
    }
    // Require a plausible file extension `.ext` on the final segment.
    if let Some(dot) = last_seg.rfind('.')
        && dot > 0
        && dot + 1 < last_seg.len()
    {
        let ext = &last_seg[dot + 1..];
        return (1..=10).contains(&ext.len())
            && ext.as_bytes()[0].is_ascii_alphabetic()
            && ext.bytes().all(|b| b.is_ascii_alphanumeric());
    }
    false
}

// ---------------------------------------------------------------------------
// 7. Git / SHA / container hex hashes (priority 2)
// ---------------------------------------------------------------------------

fn scan_hex_hashes(text: &str, out: &mut Vec<Candidate>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_hexdigit() || byte_before(b, i).is_some_and(is_id_boundary_byte) {
            i += 1;
            continue;
        }
        let mut end = i;
        while end < b.len() && b[end].is_ascii_hexdigit() {
            end += 1;
        }
        let len = end - i;
        let boundary_after_ok = !b.get(end).copied().is_some_and(is_id_boundary_byte);
        if boundary_after_ok && (7..=64).contains(&len) {
            let slice = &b[i..end];
            let has_digit = slice.iter().any(u8::is_ascii_digit);
            let has_hex_letter = slice.iter().any(|c| matches!(c, b'a'..=b'f' | b'A'..=b'F'));
            if has_digit && has_hex_letter {
                out.push(Candidate {
                    start: i,
                    end,
                    priority: 2,
                    kind: HintKind::Hash,
                    value: text[i..end].to_string(),
                });
            }
        }
        i = end.max(i + 1);
    }
}

// ---------------------------------------------------------------------------
// 8. Quoted strings (priority 1)
// ---------------------------------------------------------------------------

fn scan_quoted(text: &str, out: &mut Vec<Candidate>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let q = b[i];
        // Skip escaped quotes in the outer loop so `\"\"\"...` never starts spurious scans.
        if q == b'\\' && i + 1 < b.len() {
            i += 2;
            continue;
        }
        if !matches!(q, b'"' | b'\'' | b'`') {
            i += 1;
            continue;
        }
        // Avoid English contractions like `don't`.
        if q == b'\'' && byte_before(b, i).is_some_and(|p| p.is_ascii_alphanumeric()) {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let scan_limit = (i + 1 + MAX_QUOTED_BYTES).min(b.len());
        let mut closed = None;
        while j < scan_limit {
            if b[j] == b'\\' && q != b'`' && j + 1 < b.len() {
                j += 2;
                continue;
            }
            if b[j] == q {
                closed = Some(j);
                break;
            }
            j += 1;
        }
        let Some(close) = closed else {
            i += 1;
            continue;
        };
        let inner = &text[i + 1..close];
        let char_len = inner.chars().count();
        if (3..=256).contains(&char_len) && inner.trim().chars().count() >= 3 {
            out.push(Candidate {
                start: i + 1,
                end: close,
                priority: 1,
                kind: HintKind::Quoted,
                value: inner.to_string(),
            });
        }
        i = close + 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    struct TestRow {
        chars: Vec<char>,
        links: Vec<Option<String>>,
        wrapped: bool,
    }

    impl TestRow {
        fn plain(s: &str, wrapped: bool) -> Self {
            let chars: Vec<char> = s.chars().collect();
            let links = vec![None; chars.len()];
            Self {
                chars,
                links,
                wrapped,
            }
        }

        fn with_link(s: &str, range: std::ops::Range<usize>, uri: &str) -> Self {
            let mut r = Self::plain(s, false);
            for col in range {
                if let Some(slot) = r.links.get_mut(col) {
                    *slot = Some(uri.to_string());
                }
            }
            r
        }
    }

    impl ViewportRow for TestRow {
        fn cols(&self) -> usize {
            self.chars.len()
        }
        fn wrapped(&self) -> bool {
            self.wrapped
        }
        fn cell_char(&self, col: usize) -> char {
            self.chars.get(col).copied().unwrap_or(' ')
        }
        fn cell_hyperlink(&self, col: usize) -> Option<&str> {
            self.links.get(col).and_then(|l| l.as_deref())
        }
    }

    #[test]
    fn detects_all_eight_pattern_classes() {
        let rows = vec![
            TestRow::with_link("click docs here", 6..10, "https://docs.example.com/guide"),
            TestRow::plain("Visit (https://example.com/foo(bar)).", false),
            TestRow::plain("id=550e8400-e29b-41d4-a716-446655440000 done", false),
            TestRow::plain(
                "hosts 192.168.1.42:8080 10.0.0.0/24 [2001:db8::1]:443 fe80::1",
                false,
            ),
            TestRow::plain("pod api-server-7f8b9c6d4e-x9k2p and redis-cluster-0", false),
            TestRow::plain(
                "open /var/log/syslog ./run.sh ../a/b.txt ~/notes.md src/view.rs:42:10",
                false,
            ),
            TestRow::plain("commit 549107e2 (not defaced, not 1700000000)", false),
            TestRow::plain(
                "msg \"hello world\" and 'single quoted' and `backtick cmd` don't",
                false,
            ),
        ];
        let hints = scan_viewport(&rows);
        let pairs: Vec<(HintKind, &str)> =
            hints.iter().map(|h| (h.kind, h.value.as_str())).collect();

        assert!(
            pairs.contains(&(HintKind::Hyperlink, "https://docs.example.com/guide")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::Url, "https://example.com/foo(bar)")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::Uuid, "550e8400-e29b-41d4-a716-446655440000")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::IpAddr, "192.168.1.42:8080")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::IpAddr, "10.0.0.0/24")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::IpAddr, "[2001:db8::1]:443")),
            "{pairs:?}"
        );
        assert!(pairs.contains(&(HintKind::IpAddr, "fe80::1")), "{pairs:?}");
        assert!(
            pairs.contains(&(HintKind::K8sPod, "api-server-7f8b9c6d4e-x9k2p")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::K8sPod, "redis-cluster-0")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::FilePath, "/var/log/syslog")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::FilePath, "./run.sh")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::FilePath, "../a/b.txt")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::FilePath, "~/notes.md")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::FilePath, "src/view.rs:42:10")),
            "{pairs:?}"
        );
        assert!(pairs.contains(&(HintKind::Hash, "549107e2")), "{pairs:?}");
        assert!(
            pairs.contains(&(HintKind::Quoted, "hello world")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::Quoted, "single quoted")),
            "{pairs:?}"
        );
        assert!(
            pairs.contains(&(HintKind::Quoted, "backtick cmd")),
            "{pairs:?}"
        );

        // English hex words and pure numbers must NOT match as hashes.
        assert!(!pairs.iter().any(|(_, v)| *v == "defaced"));
        assert!(!pairs.iter().any(|(_, v)| *v == "1700000000"));
        // Invalid IPv4 octets must NOT match.
        let bad_ip = scan_viewport(&[TestRow::plain("999.1.2.3 and 1.2.3.256 and ::", false)]);
        assert!(bad_ip.is_empty(), "unexpected matches: {bad_ip:?}");
    }

    #[test]
    fn spans_soft_wrapped_lines_and_wide_char_spacers() {
        // Wide char '漢' followed by '\0' spacer at cols 0..=1, then URL wrapped across 2 rows.
        let row0 = TestRow {
            chars: vec![
                '漢', '\0', ' ', 'h', 't', 't', 'p', 's', ':', '/', '/', 'e', 'x', 'a', 'm', 'p',
            ],
            links: vec![None; 16],
            wrapped: true,
        };
        let row1 = TestRow::plain("le.com/path/to/page done", false);
        let hints = scan_viewport(&[row0, row1]);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].kind, HintKind::Url);
        assert_eq!(hints[0].value, "https://example.com/path/to/page");
        assert_eq!(
            hints[0].spans,
            vec![
                HintSpan {
                    row: 0,
                    start_col: 3,
                    end_col: 15,
                },
                HintSpan {
                    row: 1,
                    start_col: 0,
                    end_col: 18,
                },
            ]
        );
    }

    #[test]
    fn overlap_deduplication_prefers_higher_priority_and_longer_spans() {
        // URL inside quotes containing a path and an IPv4 address: only the URL should win.
        let rows = vec![TestRow::plain(
            "url=\"https://10.0.0.1:8080/var/log/app.log\"",
            false,
        )];
        let hints = scan_viewport(&rows);
        assert_eq!(hints.len(), 1, "{hints:?}");
        assert_eq!(hints[0].kind, HintKind::Url);
        assert_eq!(hints[0].value, "https://10.0.0.1:8080/var/log/app.log");

        // OSC 8 hyperlink wins over plain URL text inside the same range.
        let rows2 = vec![TestRow::with_link(
            "https://short.example",
            0..21,
            "https://target.example/full",
        )];
        let hints2 = scan_viewport(&rows2);
        assert_eq!(hints2.len(), 1);
        assert_eq!(hints2[0].kind, HintKind::Hyperlink);
        assert_eq!(hints2[0].value, "https://target.example/full");
    }

    #[test]
    fn generated_labels_are_strictly_prefix_free_for_all_sizes() {
        for n in 1..=300 {
            let labels = generate_labels(n);
            assert_eq!(labels.len(), n, "n={n}");
            let unique: HashSet<&str> = labels.iter().map(String::as_str).collect();
            assert_eq!(unique.len(), n, "duplicate label at n={n}");
            for (i, a) in labels.iter().enumerate() {
                for (j, b) in labels.iter().enumerate() {
                    if i != j {
                        assert!(
                            !b.starts_with(a.as_str()),
                            "n={n}: label {a:?} is a prefix of {b:?}"
                        );
                    }
                }
            }
        }
        // Check 1-letter home row ordering for small counts.
        assert_eq!(generate_labels(4), vec!["a", "s", "d", "f"]);
        assert_eq!(generate_labels(26).len(), 26);
        assert!(generate_labels(26).iter().all(|l| l.len() == 1));
        assert_eq!(generate_labels(MAX_HINTS + 10).len(), MAX_HINTS);
    }

    #[test]
    fn incremental_filter_handles_copy_paste_backspace_invalid_and_cancel() {
        // 30 items -> produces 1-letter and 2-letter prefix-free labels (2-letter start with 'm').
        let mut line = String::new();
        for i in 0..30 {
            line.push_str(&format!("10.0.0.{i} "));
        }
        let hints = scan_viewport(&[TestRow::plain(&line, false)]);
        assert_eq!(hints.len(), 30);
        let first_label = hints[0].label.clone();
        assert_eq!(first_label, "a");
        let two_char = hints
            .iter()
            .find(|h| h.label.len() == 2)
            .expect("2-char label")
            .clone();

        // Lowercase single-char selects copy (`paste: false`).
        let mut st = QuickSelectState::new(hints.clone());
        assert_eq!(
            st.handle_key("a", Some("a"), false, false, false),
            QuickSelectOutcome::Selected {
                value: hints[0].value.clone(),
                paste: false,
            }
        );

        // Uppercase sets paste_mode = true on 2-char label; Backspace resets paste_mode when empty.
        let mut st2 = QuickSelectState::new(hints.clone());
        let c0 = two_char.label.chars().next().unwrap();
        let c1 = two_char.label.chars().nth(1).unwrap();
        let c0_up = c0.to_ascii_uppercase().to_string();
        assert_eq!(
            st2.handle_key(&c0.to_string(), Some(&c0_up), false, false, true),
            QuickSelectOutcome::Filtered
        );
        assert!(st2.paste_mode);
        assert_eq!(st2.input, c0.to_string());

        // Invalid key is rejected without wiping input.
        assert_eq!(
            st2.handle_key("1", Some("1"), false, false, false),
            QuickSelectOutcome::Rejected
        );
        assert_eq!(st2.input, c0.to_string());

        // Backspace empties input and resets paste_mode.
        assert_eq!(
            st2.handle_key("backspace", None, false, false, false),
            QuickSelectOutcome::Filtered
        );
        assert!(st2.input.is_empty());
        assert!(!st2.paste_mode);

        // Typing first char lowercase, second char uppercase still pastes!
        assert_eq!(
            st2.handle_key(&c0.to_string(), Some(&c0.to_string()), false, false, false),
            QuickSelectOutcome::Filtered
        );
        let c1_up = c1.to_ascii_uppercase().to_string();
        assert_eq!(
            st2.handle_key(&c1.to_string(), Some(&c1_up), false, false, true),
            QuickSelectOutcome::Selected {
                value: two_char.value.clone(),
                paste: true,
            }
        );

        // Escape cancels.
        let mut st3 = QuickSelectState::new(hints);
        assert_eq!(
            st3.handle_key("escape", None, false, false, false),
            QuickSelectOutcome::Cancelled
        );
    }

    #[test]
    fn pathological_inputs_complete_in_linear_time() {
        let mut long_url = String::from("https://a");
        long_url.extend(std::iter::repeat_n(')', 10_000));
        let brackets: String = std::iter::repeat_n('[', 10_000).collect();
        let escaped_quotes: String = std::iter::repeat_n("\\\"", 10_000).collect();
        let unclosed_quotes: String = std::iter::repeat_n("\"a", 10_000).collect();

        let started = std::time::Instant::now();
        let rows = vec![
            TestRow::plain(&long_url, false),
            TestRow::plain(&brackets, false),
            TestRow::plain(&escaped_quotes, false),
            TestRow::plain(&unclosed_quotes, false),
        ];
        let _ = scan_viewport(&rows);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "pathological viewport scan took {:?}",
            started.elapsed()
        );
    }
}
