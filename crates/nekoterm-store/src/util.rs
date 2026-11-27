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

/// A name for a report line: the first 60 characters, control characters shown as spaces.
pub(crate) fn shown_name(s: &str) -> String {
    s.chars()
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
            let (prefix, userinfo) = match left.find("://") {
                Some(i) => (&left[..i + 3], &left[i + 3..]),
                None => ("", left),
            };
            // `host:22/path@x` is not userinfo.
            if userinfo.contains('/') {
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
