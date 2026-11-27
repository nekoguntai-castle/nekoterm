//! File names from the remote side are hostile input. [`sanitize_name`] turns the name a protocol
//! announced into one safe leaf name, or refuses it. [`sanitize_rel_path`] does the same for the
//! relative directory paths trzsz announces.
//!
//! A name that survives is: valid UTF-8 (anything else became `_`), a single path component (only
//! what follows the last `/` or `\` is kept), free of control characters (C0, DEL, C1), bidi
//! controls and invisible format characters, free of the characters Windows forbids
//! (`< > : " | ? *`), without trailing dots or spaces, not a reserved Windows device name (`CON`,
//! `NUL`, `COM1`..., with or without an extension; these get a leading `_`) and at most
//! [`MAX_NAME_BYTES`] bytes. Names that are empty, `.`, `..` or too long are refused.

/// Longest accepted leaf name in bytes (leaves room for a `.part` suffix and a ` (n)` counter in 255).
pub const MAX_NAME_BYTES: usize = 200;
/// Deepest accepted relative path.
pub const MAX_PATH_DEPTH: usize = 32;
/// Longest accepted relative path in bytes.
pub const MAX_PATH_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    Empty,
    /// `.` or `..` (or nothing but dots).
    DotName,
    TooLong,
    /// A relative path that is absolute, has an empty component, `.`/`..`, or is too deep or long.
    BadPath,
}

impl std::fmt::Display for NameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NameError::Empty => "empty file name",
            NameError::DotName => "file name is `.` or `..`",
            NameError::TooLong => "file name too long",
            NameError::BadPath => "path is absolute, escapes upward, or is malformed",
        })
    }
}

impl std::error::Error for NameError {}

/// Control characters and the invisible or direction-changing format characters (bidi controls,
/// zero-width characters, the byte order mark, tag characters, interlinear annotation marks).
fn invisible(c: char) -> bool {
    let u = c as u32;
    c.is_control() // C0, DEL, C1
        || matches!(u, 0x00AD | 0x061C | 0x180E | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB | 0xE0000..=0xE007F)
}

fn forbidden(c: char) -> bool {
    invisible(c) || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\u{fffd}')
}

/// Most characters of remote text that reach an event.
pub const MAX_TEXT_CHARS: usize = 200;

/// Remote-supplied text for a message or an event: control and invisible format characters
/// (including bidi overrides) removed, at most `max` characters (`MAX_TEXT_CHARS` is the usual
/// cap), an ellipsis when it was cut. Everything that is not ours and reaches an event goes
/// through here.
pub(crate) fn display_text(s: &str, max: usize) -> String {
    let mut out = String::new();
    for (n, c) in s.chars().filter(|&c| !invisible(c)).enumerate() {
        if n == max {
            out.push('\u{2026}');
            break;
        }
        out.push(c);
    }
    out
}

/// Windows reserves these device names whatever follows them: an extension, and also spaces and
/// dots before the extension (`NUL .txt`, `NUL..txt`). `COM1`..`COM9` and `LPT1`..`LPT9` come with
/// the superscript digits `\u{b9}`, `\u{b2}` and `\u{b3}` as well (`COM\u{b9}`).
fn reserved_windows(stem: &str) -> bool {
    let up = stem.trim_end_matches([' ', '.']).to_ascii_uppercase();
    if matches!(
        up.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    match up.split_at_checked(3) {
        Some(("COM" | "LPT", tail)) => {
            let mut it = tail.chars();
            matches!(
                (it.next(), it.next()),
                (Some('1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
            )
        }
        _ => false,
    }
}

/// True when sanitising changed the name the remote announced (`raw`, as sent) into `clean`.
pub(crate) fn name_changed(raw: &[u8], clean: &str) -> bool {
    raw != clean.as_bytes()
}

/// One component, already free of separators.
fn clean_component(raw: &str) -> Result<String, NameError> {
    let mut s: String = raw
        .chars()
        .map(|c| if forbidden(c) { '_' } else { c })
        .collect();
    while s.ends_with('.') || s.ends_with(' ') {
        // A name of only dots is `.`/`..` or hidden-by-trailing-dot trickery: refuse it below.
        s.pop();
    }
    if s.is_empty() {
        return Err(if raw.is_empty() {
            NameError::Empty
        } else {
            NameError::DotName
        });
    }
    let stem = s.split('.').next().unwrap_or("");
    if reserved_windows(stem) {
        s.insert(0, '_');
    }
    if s.len() > MAX_NAME_BYTES {
        return Err(NameError::TooLong);
    }
    Ok(s)
}

/// The safe leaf name for a name the remote side announced (bytes, as sent).
pub fn sanitize_name(raw: &[u8]) -> Result<String, NameError> {
    // Decode first so that a separator can never hide inside a multi-byte sequence handling bug.
    let text = String::from_utf8_lossy(raw);
    let leaf = text.rsplit(['/', '\\']).next().unwrap_or("");
    if leaf == "." || leaf == ".." {
        return Err(NameError::DotName);
    }
    clean_component(leaf)
}

/// The safe components of a relative path the remote announced (`dir/sub/file`). Absolute paths,
/// empty components, `.`/`..`, more than [`MAX_PATH_DEPTH`] components or [`MAX_PATH_BYTES`] bytes
/// are refused outright (never "fixed": a path that tries to leave the destination is an attack).
pub fn sanitize_rel_path(raw: &[u8]) -> Result<Vec<String>, NameError> {
    if raw.len() > MAX_PATH_BYTES {
        return Err(NameError::BadPath);
    }
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();
    for comp in text.split(['/', '\\']) {
        if comp.is_empty() || comp == "." || comp == ".." {
            return Err(NameError::BadPath);
        }
        // A drive prefix such as `C:` is not a component we keep: `:` becomes `_` below, but refuse
        // it here so the shape of the path is not silently changed.
        if out.is_empty() && comp.len() == 2 && comp.as_bytes()[1] == b':' {
            return Err(NameError::BadPath);
        }
        out.push(clean_component(comp).map_err(|_| NameError::BadPath)?);
        if out.len() > MAX_PATH_DEPTH {
            return Err(NameError::BadPath);
        }
    }
    if out.is_empty() {
        Err(NameError::Empty)
    } else {
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_and_unicode_names_pass() {
        assert_eq!(sanitize_name(b"report.txt").unwrap(), "report.txt");
        assert_eq!(
            sanitize_name("my file (1).tar.gz".as_bytes()).unwrap(),
            "my file (1).tar.gz"
        );
        assert_eq!(
            sanitize_name("日本語🐈.txt".as_bytes()).unwrap(),
            "日本語🐈.txt"
        );
        assert_eq!(sanitize_name(b".bashrc").unwrap(), ".bashrc");
    }

    #[test]
    fn separators_and_traversal_are_cut_or_refused() {
        assert_eq!(sanitize_name(b"../../etc/passwd").unwrap(), "passwd");
        assert_eq!(sanitize_name(b"/etc/shadow").unwrap(), "shadow");
        assert_eq!(
            sanitize_name(b"C:\\Windows\\system32\\x.dll").unwrap(),
            "x.dll"
        );
        assert_eq!(sanitize_name(b"a/b\\c"), Ok("c".to_string()));
        for bad in [
            &b".."[..],
            b".",
            b"",
            b"/",
            b"a/..",
            b"a/.",
            b"...",
            b"a/",
            b" ",
            b"...",
        ] {
            assert!(sanitize_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn control_bidi_and_invalid_utf8() {
        assert_eq!(sanitize_name(b"a\x1b[31mb").unwrap(), "a_[31mb");
        assert_eq!(sanitize_name(b"a\x00b").unwrap(), "a_b");
        assert_eq!(
            sanitize_name("evil\u{202e}txt.exe".as_bytes()).unwrap(),
            "evil_txt.exe"
        );
        assert_eq!(
            sanitize_name("a\u{200b}b\u{feff}".as_bytes()).unwrap(),
            "a_b_"
        );
        assert_eq!(sanitize_name(b"bad\xff\xfeutf").unwrap(), "bad__utf");
        assert_eq!(sanitize_name("a\u{85}b\u{7f}".as_bytes()).unwrap(), "a_b_");
        assert_eq!(sanitize_name(b"x<y>:z|?*\"").unwrap(), "x_y__z____");
    }

    #[test]
    fn windows_names_and_trailing_dots() {
        for (i, o) in [
            ("con", "_con"),
            ("NUL.txt", "_NUL.txt"),
            ("com1", "_com1"),
            ("LPT9.log", "_LPT9.log"),
            ("COM0", "COM0"),
            ("console", "console"),
            ("aux.tar.gz", "_aux.tar.gz"),
        ] {
            assert_eq!(sanitize_name(i.as_bytes()).unwrap(), o, "{i}");
        }
        assert_eq!(sanitize_name(b"file.txt. . ").unwrap(), "file.txt");
        for (i, o) in [
            ("NUL .txt", "_NUL .txt"),
            ("NUL . .txt", "_NUL . .txt"),
            ("con  ", "_con"),
            ("COM\u{b9}", "_COM\u{b9}"),
            ("lpt\u{b2}.log", "_lpt\u{b2}.log"),
            ("COM\u{b3} .x", "_COM\u{b3} .x"),
            ("COM\u{b9}x", "COM\u{b9}x"),
            ("COM10", "COM10"),
        ] {
            assert_eq!(sanitize_name(i.as_bytes()).unwrap(), o, "{i:?}");
        }
    }

    #[test]
    fn length() {
        let ok = "a".repeat(MAX_NAME_BYTES);
        assert_eq!(sanitize_name(ok.as_bytes()).unwrap(), ok);
        let long = "a".repeat(MAX_NAME_BYTES + 1);
        assert_eq!(sanitize_name(long.as_bytes()), Err(NameError::TooLong));
        let uni = "日".repeat(70); // 210 bytes
        assert_eq!(sanitize_name(uni.as_bytes()), Err(NameError::TooLong));
    }

    #[test]
    fn rel_paths() {
        assert_eq!(
            sanitize_rel_path(b"dir/sub/f.txt").unwrap(),
            ["dir", "sub", "f.txt"]
        );
        for bad in [
            &b"/abs"[..],
            b"../x",
            b"a/../b",
            b"a//b",
            b"a/./b",
            b"C:/x",
            b"",
            b"a/",
            b"\\x",
        ] {
            assert!(sanitize_rel_path(bad).is_err(), "{bad:?}");
        }
        let deep = vec!["d"; MAX_PATH_DEPTH + 1].join("/");
        assert!(sanitize_rel_path(deep.as_bytes()).is_err());
        let ok = vec!["d"; MAX_PATH_DEPTH].join("/");
        assert_eq!(
            sanitize_rel_path(ok.as_bytes()).unwrap().len(),
            MAX_PATH_DEPTH
        );
        assert_eq!(sanitize_rel_path(b"a\x1bb/c").unwrap(), ["a_b", "c"]);
    }
}
