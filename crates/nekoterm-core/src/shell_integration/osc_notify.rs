//! Pure parsing and sanitization for terminal notification escape sequences:
//! `OSC 9;<message>`, `OSC 777;notify;<title>;<body>`, and `OSC 99;<params>;<payload>`.
//!
//! All parsed text comes from untrusted terminal output: control characters, bidi
//! overrides/isolates, and zero-width invisible format characters are stripped,
//! whitespace is normalized to single spaces, and lengths are strictly bounded.

use std::collections::VecDeque;

/// Maximum characters kept in a notification title (including ellipsis when truncated).
pub const MAX_TITLE_CHARS: usize = 120;
/// Maximum characters kept in a notification body (including ellipsis when truncated).
pub const MAX_BODY_CHARS: usize = 300;
/// Maximum raw bytes buffered per OSC 99 part (`title` or `body`).
const MAX_PART_BYTES: usize = 4096;
/// Maximum number of concurrent unfinished OSC 99 notification IDs tracked per pane.
const MAX_PENDING_OSC99: usize = 8;
/// Maximum OSC 99 `i=` identifier bytes kept.
const MAX_ID_BYTES: usize = 64;

/// A sanitized terminal notification ready for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TermNotification {
    pub title: String,
    pub body: String,
}

fn is_hidden_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}' // soft hyphen
        | '\u{034F}' // combining grapheme joiner
        | '\u{061C}' // Arabic letter mark
        | '\u{115F}' | '\u{1160}' // Hangul fillers
        | '\u{17B4}' | '\u{17B5}' // Khmer vowel inherent
        | '\u{180B}'..='\u{180F}' // Mongolian free variation selectors & vowel separator
        | '\u{200B}'..='\u{200F}' // zero-width space/joiners, LRM, RLM
        | '\u{202A}'..='\u{202E}' // bidi embeddings and overrides
        | '\u{2060}'..='\u{206F}' // word joiner, invisible operators, bidi isolates
        | '\u{3164}' // Hangul filler
        | '\u{FE00}'..='\u{FE0F}' // variation selectors
        | '\u{FEFF}' // BOM / zero-width no-break space
        | '\u{FFA0}' // halfwidth Hangul filler
        | '\u{FFF9}'..='\u{FFFB}' // interlinear annotation
        | '\u{E0000}'..='\u{E007F}' // tag block
        | '\u{E0100}'..='\u{E01EF}' // variation selectors supplement
    )
}

/// Sanitize untrusted notification text: strip control and bidi/invisible characters,
/// collapse whitespace/line breaks to single spaces, trim, and cap at `max_chars`
/// (appending an ellipsis if truncated).
pub fn sanitize(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(s.len().min(max_chars * 4 + 4));
    let mut count = 0usize;
    let mut pending_space = false;
    let scan_limit = max_chars.saturating_mul(2).max(max_chars + 8);
    for c in s.chars() {
        if is_hidden_format_char(c) {
            continue;
        }
        let is_break = matches!(
            c,
            '\n' | '\r' | '\t' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        );
        if is_break || c.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if c.is_control() {
            continue;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        out.push(c);
        count += 1;
        if count > scan_limit {
            break;
        }
    }
    if out.chars().count() <= max_chars {
        return out;
    }
    let keep = max_chars.saturating_sub(1);
    let mut truncated: String = out.chars().take(keep).collect();
    while truncated.ends_with(' ') {
        truncated.pop();
    }
    truncated.push('\u{2026}');
    truncated
}

fn finish_notification(title_raw: &str, body_raw: &str) -> Option<TermNotification> {
    let title = sanitize(title_raw, MAX_TITLE_CHARS);
    let body = sanitize(body_raw, MAX_BODY_CHARS);
    if title.is_empty() && body.is_empty() {
        return None;
    }
    Some(TermNotification { title, body })
}

/// Parse `OSC 9;<message>` (payload after `9;`).
/// Callers must have already excluded `9;9;` (CWD) and `9;4;` (progress).
pub fn parse_osc9(rest: &[u8]) -> Option<TermNotification> {
    // Guard against ConEmu CWD / progress even if called directly.
    if rest == b"9" || rest.starts_with(b"9;") || rest == b"4" || rest.starts_with(b"4;") {
        return None;
    }
    let msg = std::str::from_utf8(rest).ok()?;
    let body = sanitize(msg, MAX_BODY_CHARS);
    if body.is_empty() {
        return None;
    }
    Some(TermNotification {
        title: String::new(),
        body,
    })
}

/// Parse `OSC 777;notify;<title>;<body>` (payload after `777;notify;`).
pub fn parse_osc777_notify(rest: &[u8]) -> Option<TermNotification> {
    let text = std::str::from_utf8(rest).ok()?;
    let (title_raw, body_raw) = match text.split_once(';') {
        Some((t, b)) => (t, b),
        None => (text, ""),
    };
    finish_notification(title_raw, body_raw)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Osc99Part {
    Title,
    Body,
    Close,
    Query,
    Unsupported,
}

struct PendingOsc99 {
    id: String,
    title: String,
    body: String,
}

/// Bounded accumulator for Kitty `OSC 99;<params>;<payload>` sequences.
#[derive(Default)]
pub struct Osc99State {
    pending: VecDeque<PendingOsc99>,
}

impl Osc99State {
    /// Parse one `OSC 99;<params>;<payload>` payload (the slice after `99;`).
    pub fn feed(&mut self, rest: &[u8]) -> Option<TermNotification> {
        let sep = rest.iter().position(|&b| b == b';')?;
        let params_raw = std::str::from_utf8(&rest[..sep]).ok()?;
        let payload_bytes = &rest[sep + 1..];

        let mut id = "";
        let mut done = true;
        let mut part = Osc99Part::Title;
        let mut base64 = false;

        for kv in params_raw.split(':').filter(|s| !s.is_empty()) {
            let Some((k, v)) = kv.split_once('=') else {
                continue;
            };
            match k {
                "i" => id = v,
                "d" => match v {
                    "0" => done = false,
                    "1" => done = true,
                    _ => return None,
                },
                "p" => {
                    part = match v {
                        "title" => Osc99Part::Title,
                        "body" => Osc99Part::Body,
                        "close" => Osc99Part::Close,
                        "?" => Osc99Part::Query,
                        _ => Osc99Part::Unsupported,
                    };
                }
                "e" => match v {
                    "0" => base64 = false,
                    "1" => base64 = true,
                    _ => return None,
                },
                _ => {}
            }
        }

        let id_key: String = id.chars().take(MAX_ID_BYTES).collect();

        match part {
            Osc99Part::Query => return None,
            Osc99Part::Close => {
                if let Some(pos) = self.pending.iter().position(|p| p.id == id_key) {
                    self.pending.remove(pos);
                }
                return None;
            }
            Osc99Part::Unsupported => {
                if done && let Some(pos) = self.pending.iter().position(|p| p.id == id_key) {
                    let entry = self.pending.remove(pos)?;
                    return finish_notification(&entry.title, &entry.body);
                }
                return None;
            }
            Osc99Part::Title | Osc99Part::Body => {}
        }

        let decoded;
        let text = if base64 {
            // Decode up to `MAX_PART_BYTES + 1` so `utf8_prefix_bounded` knows when the decoded
            // payload exceeded `MAX_PART_BYTES` and was truncated mid-character.
            decoded = decode_base64_bounded(payload_bytes, MAX_PART_BYTES + 1)?;
            utf8_prefix_bounded(&decoded, MAX_PART_BYTES)?
        } else {
            utf8_prefix_bounded(payload_bytes, MAX_PART_BYTES)?
        };

        if done && self.pending.iter().all(|p| p.id != id_key) {
            // Fast path: single-chunk notification with no prior buffered chunks for this ID.
            return match part {
                Osc99Part::Title => finish_notification(text, ""),
                Osc99Part::Body => finish_notification("", text),
                Osc99Part::Close | Osc99Part::Query | Osc99Part::Unsupported => None,
            };
        }

        let pos = self.pending.iter().position(|p| p.id == id_key);
        let idx = match pos {
            Some(i) => i,
            None => {
                if self.pending.len() >= MAX_PENDING_OSC99 {
                    self.pending.pop_front();
                }
                self.pending.push_back(PendingOsc99 {
                    id: id_key,
                    title: String::new(),
                    body: String::new(),
                });
                self.pending.len() - 1
            }
        };

        if let Some(entry) = self.pending.get_mut(idx) {
            let target = match part {
                Osc99Part::Title => &mut entry.title,
                Osc99Part::Body => &mut entry.body,
                Osc99Part::Close | Osc99Part::Query | Osc99Part::Unsupported => return None,
            };
            append_bounded(target, text, MAX_PART_BYTES);
        }

        if done {
            let entry = self.pending.remove(idx)?;
            finish_notification(&entry.title, &entry.body)
        } else {
            None
        }
    }
}

/// Validate at most `max_bytes` of UTF-8, backing off to the last complete character boundary if
/// slicing at `max_bytes` cut a multi-byte UTF-8 sequence in half. Genuinely invalid UTF-8 still
/// returns `None`.
fn utf8_prefix_bounded(bytes: &[u8], max_bytes: usize) -> Option<&str> {
    let truncated = bytes.len() > max_bytes;
    let slice = &bytes[..bytes.len().min(max_bytes)];
    match std::str::from_utf8(slice) {
        Ok(s) => Some(s),
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&slice[..e.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

fn append_bounded(dst: &mut String, src: &str, max_bytes: usize) {
    let remaining = max_bytes.saturating_sub(dst.len());
    if remaining == 0 {
        return;
    }
    if src.len() <= remaining {
        dst.push_str(src);
        return;
    }
    let mut end = remaining;
    while end > 0 && !src.is_char_boundary(end) {
        end -= 1;
    }
    dst.push_str(&src[..end]);
}

/// Minimal strict RFC 4648 base64 decoder bounded to `max_out` bytes (no extra crate dep).
#[allow(
    unknown_lints,
    clippy::manual_is_multiple_of,
    clippy::chunks_exact_to_as_chunks
)]
fn decode_base64_bounded(input: &[u8], max_out: usize) -> Option<Vec<u8>> {
    let trimmed = input.trim_ascii();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    if trimmed.len() % 4 != 0 {
        return None;
    }
    let chunks = trimmed.chunks_exact(4);
    let mut out = Vec::with_capacity((trimmed.len() / 4 * 3).min(max_out));
    for (idx, chunk) in chunks.enumerate() {
        let is_last = idx + 1 == trimmed.len() / 4;
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        let c_pad = chunk[2] == b'=';
        let d_pad = chunk[3] == b'=';
        if (c_pad && !d_pad) || ((c_pad || d_pad) && !is_last) {
            return None;
        }
        let c = if c_pad { 0 } else { b64_val(chunk[2])? };
        let d = if d_pad { 0 } else { b64_val(chunk[3])? };
        let triple =
            (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(c) << 6) | u32::from(d);

        if out.len() < max_out {
            out.push(((triple >> 16) & 0xff) as u8);
        }
        if !c_pad && out.len() < max_out {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if !d_pad && out.len() < max_out {
            out.push((triple & 0xff) as u8);
        }
        if out.len() >= max_out {
            break;
        }
    }
    Some(out)
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc9_parses_notification_and_excludes_cwd_and_progress() {
        assert_eq!(
            parse_osc9(b"Build finished!"),
            Some(TermNotification {
                title: String::new(),
                body: "Build finished!".into(),
            })
        );
        // ConEmu / Windows Terminal CWD (9;9;) and progress (9;4;) are never notifications.
        assert_eq!(parse_osc9(b"9;/tmp/dir"), None);
        assert_eq!(parse_osc9(b"9"), None);
        assert_eq!(parse_osc9(b"4;1;50"), None);
        assert_eq!(parse_osc9(b"4;0"), None);
        assert_eq!(parse_osc9(b"4"), None);
        // Empty or control-only notifications are dropped.
        assert_eq!(parse_osc9(b""), None);
        assert_eq!(parse_osc9(b"  \x07\x1b "), None);
    }

    #[test]
    fn osc777_parses_title_and_body_with_semicolons() {
        assert_eq!(
            parse_osc777_notify(b"Deploy;Production deploy; step 2/2"),
            Some(TermNotification {
                title: "Deploy".into(),
                body: "Production deploy; step 2/2".into(),
            })
        );
        assert_eq!(
            parse_osc777_notify(b"Title only"),
            Some(TermNotification {
                title: "Title only".into(),
                body: String::new(),
            })
        );
        assert_eq!(
            parse_osc777_notify(b";Body only"),
            Some(TermNotification {
                title: String::new(),
                body: "Body only".into(),
            })
        );
        assert_eq!(parse_osc777_notify(b";"), None);
    }

    #[test]
    fn osc99_supports_single_chunk_multipart_and_base64() {
        let mut st = Osc99State::default();
        // Default single-chunk (p=title, d=1).
        assert_eq!(
            st.feed(b";Build done"),
            Some(TermNotification {
                title: "Build done".into(),
                body: String::new(),
            })
        );
        // Explicit p=body single-chunk.
        assert_eq!(
            st.feed(b"p=body;All tests passed"),
            Some(TermNotification {
                title: String::new(),
                body: "All tests passed".into(),
            })
        );
        // Multi-part title + body with id and d=0 then d=1.
        assert_eq!(st.feed(b"i=job1:d=0:p=title;Cargo test"), None);
        assert_eq!(
            st.feed(b"i=job1:d=1:p=body;42 passed"),
            Some(TermNotification {
                title: "Cargo test".into(),
                body: "42 passed".into(),
            })
        );
        // Base64 encoded payload (e=1): "Hello!" -> "SGVsbG8h"
        assert_eq!(
            st.feed(b"e=1:p=body;SGVsbG8h"),
            Some(TermNotification {
                title: String::new(),
                body: "Hello!".into(),
            })
        );
        // Unsupported parts (close, query) are ignored.
        assert_eq!(st.feed(b"i=job1:p=close;"), None);
        assert_eq!(st.feed(b"p=?;"), None);
        // Missing separator between params and payload is ignored.
        assert_eq!(st.feed(b"malformed"), None);
    }

    #[test]
    fn hostile_control_and_bidi_characters_are_stripped() {
        let n = parse_osc777_notify(
            "Title\x1b[31m\u{202E}gpj.exe\x07\u{200B};\n\r\tBody\u{2066}hidden\u{2069}\u{9b}text\u{feff}"
                .as_bytes(),
        )
        .expect("sanitized");
        assert_eq!(n.title, "Title[31mgpj.exe");
        assert_eq!(n.body, "Bodyhiddentext");
        assert!(!n.title.chars().any(char::is_control));
        assert!(!n.body.chars().any(char::is_control));
    }

    #[test]
    fn title_and_body_are_capped_at_120_and_300_chars() {
        let long_title = "T".repeat(200);
        let long_body = "B".repeat(500);
        let payload = format!("{long_title};{long_body}");
        let n = parse_osc777_notify(payload.as_bytes()).expect("capped");
        assert_eq!(n.title.chars().count(), MAX_TITLE_CHARS);
        assert!(n.title.ends_with('\u{2026}'));
        assert_eq!(n.body.chars().count(), MAX_BODY_CHARS);
        assert!(n.body.ends_with('\u{2026}'));
    }

    #[test]
    fn osc99_pending_ids_are_bounded() {
        let mut st = Osc99State::default();
        for i in 0..20 {
            let msg = format!("i=id{i}:d=0:p=title;Title {i}");
            assert_eq!(st.feed(msg.as_bytes()), None);
        }
        assert!(st.pending.len() <= MAX_PENDING_OSC99);
        // Oldest ID (id0) was evicted; newest ID (id19) is still tracked.
        assert_eq!(
            st.feed(b"i=id19:d=1:p=body;Body 19").unwrap().title,
            "Title 19"
        );
    }

    fn encode_b64_test(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0];
            let b1 = chunk.get(1).copied().unwrap_or(0);
            let b2 = chunk.get(2).copied().unwrap_or(0);
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(b2 & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn osc99_truncating_at_4096_bytes_does_not_drop_multibyte_utf8() {
        let mut payload = "a".repeat(MAX_PART_BYTES - 1);
        payload.push('é'); // 2 bytes at offset 4095..4097; 4096 cuts mid-character
        assert_eq!(payload.len(), MAX_PART_BYTES + 1);

        // Helper trims to 4095 bytes cleanly, while invalid UTF-8 still returns None.
        assert_eq!(
            utf8_prefix_bounded(payload.as_bytes(), MAX_PART_BYTES).map(str::len),
            Some(MAX_PART_BYTES - 1)
        );
        assert_eq!(utf8_prefix_bounded(b"abc\xff", MAX_PART_BYTES), None);
        assert_eq!(utf8_prefix_bounded(b"abc\xc3", MAX_PART_BYTES), None);

        let mut st = Osc99State::default();
        let raw_msg = format!("p=body;{payload}");
        let raw_notif = st.feed(raw_msg.as_bytes()).expect("raw truncated utf-8");
        assert_eq!(raw_notif.body.chars().count(), MAX_BODY_CHARS);

        let b64_msg = format!("e=1:p=body;{}", encode_b64_test(payload.as_bytes()));
        let b64_notif = st.feed(b64_msg.as_bytes()).expect("b64 truncated utf-8");
        assert_eq!(b64_notif.body.chars().count(), MAX_BODY_CHARS);
    }

    #[test]
    fn osc99_unsupported_final_part_emits_pending_and_close_clears_pending() {
        let mut st = Osc99State::default();
        assert_eq!(st.feed(b"i=1:d=0:p=title;Build"), None);
        assert_eq!(st.feed(b"i=1:d=0:p=body;OK"), None);
        assert_eq!(
            st.feed(b"i=1:d=1:p=icon;abc"),
            Some(TermNotification {
                title: "Build".into(),
                body: "OK".into(),
            })
        );
        assert!(st.pending.is_empty());

        // p=close removes the pending ID without emitting.
        assert_eq!(st.feed(b"i=2:d=0:p=title;Cancel"), None);
        assert_eq!(st.pending.len(), 1);
        assert_eq!(st.feed(b"i=2:p=close;"), None);
        assert!(st.pending.is_empty());
    }
}
