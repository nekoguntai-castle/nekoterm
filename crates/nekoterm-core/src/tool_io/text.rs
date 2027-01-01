//! Cleaning text that came from a tool or a server before it is shown.

/// Strip ANSI escape sequences (CSI/OSC/two-byte ESC), control characters, and
/// Unicode bidi/zero-width overrides from untrusted CLI output, and cap length.
pub fn sanitize_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut chars = raw.chars().peekable();
    let mut count = 0usize;

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    // CSI: ESC [ params intermediate final (0x40..=0x7E)
                    let _ = chars.next();
                    for ch in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&ch) {
                            break;
                        }
                    }
                    continue;
                }
                Some(']') => {
                    // OSC: ESC ] ... BEL or ST (ESC \)
                    let _ = chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek().copied() == Some('\\') {
                            let _ = chars.next();
                            break;
                        }
                    }
                    continue;
                }
                Some(next) if ('\x40'..='\x5f').contains(&next) => {
                    let _ = chars.next();
                    continue;
                }
                _ => continue,
            }
        }
        if c.is_control()
            || matches!(
                c,
                '\u{00ad}'
                    | '\u{061c}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{feff}'
            )
        {
            continue;
        }
        if count >= max_chars {
            break;
        }
        out.push(c);
        count += 1;
    }

    out.trim().to_string()
}
