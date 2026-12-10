use crate::error::{Error, Result};

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A fresh random identifier (UUID v4).
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| Error::Crypto(format!("random source: {e}")))?;
    Ok(b)
}

/// Case folding for search columns (Unicode-aware, unlike SQLite's LIKE).
pub(crate) fn fold(s: &str) -> String {
    s.to_lowercase()
}

/// A name for a report line: the first 60 characters, control characters shown as spaces and
/// bidi/zero-width format characters stripped so untrusted names cannot spoof report text.
pub(crate) fn shown_name(s: &str) -> String {
    s.chars()
        .filter(|c| !is_unsafe_id_char(*c) || c.is_control())
        .take(60)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub(crate) fn is_false(b: &bool) -> bool {
    !*b
}

fn map_userinfo(text: &str, f: impl Fn(&str) -> Option<String>) -> String {
    text.split_whitespace()
        .map(|token| {
            let Some(at) = token.rfind('@') else {
                return token.to_string();
            };
            let (left, right) = token.split_at(at);
            let (prefix, userinfo, in_url) = match left.find("://") {
                Some(i) => (&left[..i + 3], &left[i + 3..], true),
                None => ("", left, false),
            };
            // In a URL everything between `://` and the last `@` is userinfo, whatever it holds:
            // the quick-connect parser also takes everything before the last `@` as the user part,
            // and a password may hold an unencoded `/`. A bare `host:22/path@x` is not userinfo.
            if !in_url && userinfo.contains('/') {
                return token.to_string();
            }
            match f(userinfo) {
                Some(new) => format!("{prefix}{new}{right}"),
                None => token.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Drop the password from `user:password@host` userinfo in every
/// whitespace-separated token (URLs and `user:pw@host` forms). Used before text
/// is persisted (quick-connect history).
pub fn strip_password_from_userinfo(text: &str) -> String {
    map_userinfo(text, |u| u.find(':').map(|c| u[..c].to_string()))
}

/// True for any C0 control character (below 0x20, newline and tab included) or DEL.
/// Text that is typed into a shell or used as a directory must contain none.
pub fn has_control_chars(s: &str) -> bool {
    s.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f)
}

/// Characters that must not be in an id that is shown to the user or stored in a setting:
/// controls, and everything that hides itself or reorders text (bidi controls, zero-width
/// characters, soft hyphen, the Arabic and other Unicode "format" characters, tag characters).
/// The one rule for action ids (bookmark and quick-command ids in a keybinding) and for ids read
/// from an imported file.
pub fn is_unsafe_id_char(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{00AD}' | '\u{061C}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
            | '\u{0600}'..='\u{0605}' | '\u{06DD}' | '\u{070F}' | '\u{0890}'..='\u{0891}'
            | '\u{08E2}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{110BD}' | '\u{110CD}' | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E007F}')
}

/// Longest id, in characters.
pub const MAX_ID_CHARS: usize = 128;

/// Is `id` acceptable as an id: 1 to [`MAX_ID_CHARS`] characters, none of them
/// [`is_unsafe_id_char`]?
pub fn valid_id(id: &str) -> bool {
    (1..=MAX_ID_CHARS).contains(&id.chars().count()) && !id.chars().any(is_unsafe_id_char)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userinfo_helpers() {
        assert_eq!(
            strip_password_from_userinfo("ssh://bob:hunter2@host:22"),
            "ssh://bob@host:22"
        );
        assert_eq!(strip_password_from_userinfo("bob:hunter2@host"), "bob@host");
        assert_eq!(strip_password_from_userinfo("bob@host:22"), "bob@host:22");
        assert_eq!(
            strip_password_from_userinfo("host:22/path@x"),
            "host:22/path@x"
        );
        assert_eq!(
            strip_password_from_userinfo("telnet://h:23"),
            "telnet://h:23"
        );
        assert_eq!(
            strip_password_from_userinfo("ssh a:b@c d:e@f"),
            "ssh a@c d@f"
        );
    }

    #[test]
    fn a_url_password_with_a_slash_or_an_at_sign_is_still_removed() {
        for (input, want) in [
            ("ssh://bob:pa/ss@host", "ssh://bob@host"),
            ("ssh://bob:pa/ss@host:22", "ssh://bob@host:22"),
            ("ssh://bob:p@ss@host:22", "ssh://bob@host:22"),
            ("ssh://bob:p/a@s/s@host", "ssh://bob@host"),
            ("ssh://bob@host:22", "ssh://bob@host:22"),
            ("ssh://host:22", "ssh://host:22"),
            ("ssh://host/path", "ssh://host/path"),
        ] {
            assert_eq!(strip_password_from_userinfo(input), want, "input {input}");
        }
    }

    #[test]
    fn urls_without_credentials_are_not_mangled_and_other_schemes_use_the_authority() {
        for (input, want) in [
            (
                "https://example.com:8443/search?mail=a@b",
                "https://example.com:8443/search?mail=a@b",
            ),
            ("rdp://host:3389/x@y", "rdp://host:3389/x@y"),
            ("ssh://[::1]:22/p@x", "ssh://[::1]:22/p@x"),
            ("ssh://host:22/p@x", "ssh://host:22/p@x"),
            ("https://u:pw@example.com/x@y", "https://u@example.com/x@y"),
            ("ssh://bob:pw@[::1]:22", "ssh://bob@[::1]:22"),
            ("sftp://bob:pa/ss@host", "sftp://bob@host"),
            ("rdp://bob:pw@host:3389/x@y", "rdp://bob@host:3389/x@y"),
        ] {
            assert_eq!(strip_password_from_userinfo(input), want, "input {input}");
        }
    }

    #[test]
    fn control_characters_are_found() {
        for bad in [
            "a\nb",
            "a\rb",
            "a\tb",
            "\u{15}rm\r",
            "x\u{7f}",
            "\u{0}",
            "\u{1b}[A",
        ] {
            assert!(has_control_chars(bad), "{bad:?}");
        }
        for ok in [
            "",
            "plain text",
            "/home/user/dir with space",
            "naïve ü 日本",
        ] {
            assert!(!has_control_chars(ok), "{ok:?}");
        }
    }
}
