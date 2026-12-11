//! Remote paths and the rules that turn a name chosen by a server into a name on the local
//! disk. Everything here is a pure function: the Windows rules run (and are tested) on Linux.
//!
//! A server decides every name it lists. The defences, in order:
//!
//! 1. a name that is empty, `.`, `..`, or contains `/` or NUL is an attack, not a spelling
//!    problem: it is **refused** ([`SftpError::InvalidName`]), never repaired;
//! 2. control, bidi and zero-width characters are replaced by `_` (a name like
//!    `report\u{202E}fdp.exe` must not show up in a file manager as `reportexe.pdf`);
//! 3. on Windows rules: `<>:"\|?*` become `_`, trailing dots and spaces become `_`, reserved
//!    device names (`CON`, `NUL`, `COM1`, ...) get a `_` prefix;
//! 4. over-long names are cut at 255 bytes;
//! 5. names that become equal on a case-insensitive file system are made unique with
//!    ` (2)`, ` (3)`, ... ([`NameSet`]), so one cannot overwrite the other.
//!
//! Whatever is joined to a directory afterwards is a single component, so the result can
//! never leave that directory.

use super::error::{SftpError, display_bytes};
use crate::ssh::Untrusted;
use crate::ssh::prompter::is_hidden_char;
use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

/// Longest local file name component we create, in bytes.
pub const MAX_NAME_BYTES: usize = 255;

/// A path on the server: raw bytes (SFTP does not promise UTF-8), `/` separated.
#[derive(Clone, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct RemotePath(Vec<u8>);

impl RemotePath {
    pub fn new(bytes: impl Into<Vec<u8>>) -> RemotePath {
        RemotePath(bytes.into())
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    /// This path with one component appended. The component is not checked here: names that
    /// come from a server must pass [`check_remote_name`] first (the transfer code does).
    pub fn join(&self, name: &[u8]) -> RemotePath {
        let mut v = self.0.clone();
        if !v.ends_with(b"/") && !v.is_empty() {
            v.push(b'/');
        }
        v.extend_from_slice(name);
        RemotePath(v)
    }
    /// The last component, if any.
    pub fn file_name(&self) -> Option<&[u8]> {
        let t = trim_slash(&self.0);
        if t.is_empty() {
            return None;
        }
        Some(t.rsplit(|b| *b == b'/').next().unwrap_or(t))
    }
    /// Everything before the last component.
    pub fn parent(&self) -> Option<RemotePath> {
        let t = trim_slash(&self.0);
        let i = t.iter().rposition(|b| *b == b'/')?;
        Some(RemotePath(if i == 0 {
            b"/".to_vec()
        } else {
            t[..i].to_vec()
        }))
    }
    /// For showing to a user: sanitised and marked as server-controlled.
    pub fn display(&self) -> Untrusted {
        display_bytes(&self.0)
    }
}

fn trim_slash(b: &[u8]) -> &[u8] {
    let mut e = b.len();
    while e > 1 && b[e - 1] == b'/' {
        e -= 1;
    }
    &b[..e]
}

impl fmt::Debug for RemotePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RemotePath({:?})", self.display().as_str())
    }
}

impl From<&str> for RemotePath {
    fn from(s: &str) -> Self {
        RemotePath(s.as_bytes().to_vec())
    }
}
impl From<String> for RemotePath {
    fn from(s: String) -> Self {
        RemotePath(s.into_bytes())
    }
}
impl From<&String> for RemotePath {
    fn from(s: &String) -> Self {
        RemotePath(s.as_bytes().to_vec())
    }
}
impl From<Vec<u8>> for RemotePath {
    fn from(v: Vec<u8>) -> Self {
        RemotePath(v)
    }
}
impl From<&RemotePath> for RemotePath {
    fn from(p: &RemotePath) -> Self {
        p.clone()
    }
}

/// A directory entry name from the server: raw bytes, shown only through [`display`](Self::display).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RemoteName(pub(crate) Vec<u8>);

impl RemoteName {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
    pub fn display(&self) -> Untrusted {
        display_bytes(&self.0)
    }
}

impl fmt::Debug for RemoteName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RemoteName({:?})", self.display().as_str())
    }
}

/// A name the server lists for a directory entry must be one plain component.
pub fn check_remote_name(name: &[u8]) -> Result<(), SftpError> {
    let bad = |reason| {
        Err(SftpError::InvalidName {
            name: display_bytes(name),
            reason,
        })
    };
    if name.is_empty() {
        return bad("empty name");
    }
    if name == b"." || name == b".." {
        return bad("dot name");
    }
    if name.contains(&b'/') {
        return bad("name contains a path separator");
    }
    if name.contains(&0) {
        return bad("name contains NUL");
    }
    if name.len() > 4096 {
        return bad("name is far too long");
    }
    Ok(())
}

/// Properties of the local file system that decide which names are usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalNameRules {
    /// Apply the Windows rules (reserved characters and device names, trailing dots and spaces).
    pub windows: bool,
    /// Two names that differ only in case are the same file.
    pub case_insensitive: bool,
    /// Two names that differ only in Unicode normalisation (NFC / NFD) are the same file (macOS).
    pub unicode_insensitive: bool,
}

impl LocalNameRules {
    /// The rules of the OS this was compiled for (macOS: case-insensitive; Windows: both).
    pub const fn native() -> LocalNameRules {
        LocalNameRules {
            windows: cfg!(windows),
            case_insensitive: cfg!(any(windows, target_os = "macos")),
            unicode_insensitive: cfg!(target_os = "macos"),
        }
    }
    pub const UNIX: LocalNameRules = LocalNameRules {
        windows: false,
        case_insensitive: false,
        unicode_insensitive: false,
    };
    pub const WINDOWS: LocalNameRules = LocalNameRules {
        windows: true,
        case_insensitive: true,
        unicode_insensitive: false,
    };
    pub const MACOS: LocalNameRules = LocalNameRules {
        windows: false,
        case_insensitive: true,
        unicode_insensitive: true,
    };
}

const WIN_RESERVED_CHARS: &[char] = &['<', '>', ':', '"', '\\', '|', '?', '*'];

/// Whether `name` is a reserved Windows device name: `CON`, `PRN`, `AUX`, `NUL`, `CONIN$`,
/// `CONOUT$`, `COM0`-`COM9`, `LPT0`-`LPT9` and the superscript forms `COM¹ COM² COM³` / `LPT¹ LPT²
/// LPT³`, in any case, with or without an extension (`con.txt`) and with trailing dots or spaces
/// before the extension (`nul .txt`). The one rule set for the SFTP download sanitiser and for
/// the Files pane's local names.
pub fn is_windows_reserved_name(name: &str) -> bool {
    win_reserved_stem(name.split('.').next().unwrap_or(""))
}

fn win_reserved_stem(stem: &str) -> bool {
    let s = stem.trim_end_matches([' ', '.']).to_ascii_uppercase();
    if matches!(
        s.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let Some(rest) = s.strip_prefix("COM").or_else(|| s.strip_prefix("LPT")) else {
        return false;
    };
    // `COM0`-`COM9`, or one superscript digit; nothing else follows.
    let mut chars = rest.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('0'..='9' | '¹' | '²' | '³'), None)
    )
}

/// A name made safe for the local disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalName {
    pub name: String,
    /// True when the result differs from what the server sent (a UI may want to say so).
    pub changed: bool,
}

/// Turn a server-supplied name into one local path component. See the module documentation.
pub fn sanitize_component(raw: &[u8], rules: LocalNameRules) -> Result<LocalName, SftpError> {
    check_remote_name(raw)?;
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let bad = c.is_control()
            || is_hidden_char(c)
            || c == '\u{FFFD}'
            || (rules.windows && WIN_RESERVED_CHARS.contains(&c));
        out.push(if bad { '_' } else { c });
    }
    fn truncate_to_limit(out: &mut String) {
        if out.len() > MAX_NAME_BYTES {
            let mut cut = MAX_NAME_BYTES;
            while !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut);
        }
    }
    fn replace_trailing_win_dots_spaces(out: &mut String) {
        let trimmed = out.trim_end_matches(['.', ' ']).len();
        let tail = out.len() - trimmed;
        if tail > 0 {
            out.truncate(trimmed);
            out.push_str(&"_".repeat(tail));
        }
    }
    // Enforce the length cap *before* Windows rules so truncation cannot strip a trailing suffix
    // and expose a reserved device stem, an 8.3 short alias, trailing dots/spaces, or an empty
    // name.
    truncate_to_limit(&mut out);
    if rules.windows {
        // Trailing dots and spaces are silently dropped by Windows, which would alias names.
        replace_trailing_win_dots_spaces(&mut out);
        let stem = out.split('.').next().unwrap_or("");
        if win_reserved_stem(stem) {
            out.insert(0, '_');
            truncate_to_limit(&mut out);
            replace_trailing_win_dots_spaces(&mut out);
        }
        // `REPORT~1.TXT` is how Windows may spell the short alias of a long name that already
        // exists; writing it would overwrite that other file. The tilde loses its meaning.
        out = defuse_short_alias(&out);
    }
    // A name made only of `.`/space may survive on Unix as e.g. "..." which is fine; but the
    // components "." and ".." were already refused, and `_` replacement cannot create them.
    let changed = out.as_bytes() != raw;
    Ok(LocalName { name: out, changed })
}

/// Replace the `~` of anything shaped like an 8.3 short name (`~` then digits at the end of the
/// stem or of the extension-less name).
fn defuse_short_alias(name: &str) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    if let Some(t) = stem.rfind('~') {
        let digits = &stem[t + 1..];
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            return format!("{}_{}{}", &stem[..t], digits, ext);
        }
    }
    name.to_string()
}

/// The key under which two names collide on this file system: case folded the way the common
/// case-insensitive file systems do (upper then lower, so `ß` and `SS` meet) and, on macOS,
/// normalised to NFC.
pub fn fold_key(name: &str, rules: LocalNameRules) -> String {
    if name.is_ascii() {
        return if rules.case_insensitive {
            name.to_ascii_lowercase()
        } else {
            name.to_string()
        };
    }
    use unicode_normalization::UnicodeNormalization;
    let base: String = if rules.unicode_insensitive {
        name.nfc().collect()
    } else {
        name.to_string()
    };
    if rules.case_insensitive {
        base.to_uppercase().to_lowercase()
    } else {
        base
    }
}

/// Names already used in one local directory; hands out unique ones.
#[derive(Debug, Default)]
pub struct NameSet {
    used: HashSet<String>,
    /// Names reserved for a copy renamed by "keep both" (not names of the listing): a real name
    /// from the listing that turns up later takes it over, and the copy is published elsewhere
    /// (publishing never replaces, so the one that comes second picks another name).
    generated: HashSet<String>,
    /// The directory was found to treat names that differ only in case as one file (a probe, see
    /// `transfer::remote_folds_case`): every call folds case whatever rules it is given.
    folds_case: bool,
}

impl NameSet {
    pub fn new() -> NameSet {
        NameSet::default()
    }
    /// Fold case from now on (the directory's own rule, found by asking it).
    pub fn fold_case(&mut self) {
        self.folds_case = true;
    }
    fn eff(&self, rules: LocalNameRules) -> LocalNameRules {
        if self.folds_case {
            LocalNameRules {
                case_insensitive: true,
                ..rules
            }
        } else {
            rules
        }
    }
    /// Is this name (folded) already taken?
    pub fn contains(&self, name: &str, rules: LocalNameRules) -> bool {
        self.used.contains(&fold_key(name, self.eff(rules)))
    }
    /// Take `name` exactly; false when it was taken already.
    pub fn reserve(&mut self, name: &str, rules: LocalNameRules) -> bool {
        let key = fold_key(name, self.eff(rules));
        self.used.insert(key.clone()) || self.generated.remove(&key)
    }
    /// Reserve a name that was made up (not listed): false when it is taken. A real name that
    /// comes later may still take it over ([`reserve`](NameSet::reserve), [`claim`](NameSet::claim)).
    pub fn reserve_generated(&mut self, name: &str, rules: LocalNameRules) -> bool {
        let key = fold_key(name, self.eff(rules));
        if self.used.insert(key.clone()) {
            self.generated.insert(key);
            true
        } else {
            false
        }
    }
    /// Reserve `name` (or `name (2)`, `name (3)`, ...) and return what to use. The bool says
    /// whether the name had to change because of a collision.
    pub fn claim(&mut self, name: &str, rules: LocalNameRules) -> (String, bool) {
        let rules = self.eff(rules);
        let key = fold_key(name, rules);
        let claimed = if self.generated.is_empty() {
            self.used.insert(key)
        } else {
            self.used.insert(key.clone()) || self.generated.remove(&key)
        };
        if claimed {
            return (name.to_string(), false);
        }
        let mut n = 2u32;
        loop {
            let cand = with_suffix(name, n);
            if self.used.insert(fold_key(&cand, rules)) {
                return (cand, true);
            }
            n += 1;
        }
    }
}

/// `report.pdf` + 2 -> `report (2).pdf`; `.bashrc` + 2 -> `.bashrc (2)`.
pub fn with_suffix(name: &str, n: u32) -> String {
    let suffix = format!(" ({n})");
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let mut cand = format!("{stem}{suffix}{ext}");
    if cand.len() > MAX_NAME_BYTES {
        let keep = MAX_NAME_BYTES.saturating_sub(suffix.len() + ext.len());
        let mut cut = keep.min(stem.len());
        while !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        cand = format!("{}{suffix}{ext}", &stem[..cut]);
    }
    cand
}

/// Join a sanitised component to a directory. The component is checked once more here, so
/// no caller can pass something that would leave `dir`.
pub fn join_local(dir: &Path, component: &str) -> Result<PathBuf, SftpError> {
    let bad = component.is_empty()
        || component == "."
        || component == ".."
        || component.contains(['/', '\0'])
        || (cfg!(windows) && component.contains(['\\', ':']));
    if bad {
        return Err(SftpError::InvalidName {
            name: Untrusted::line(component, 200),
            reason: "not a plain file name",
        });
    }
    Ok(dir.join(component))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The single reserved-name rule set (shared with the Files pane's local names).
    #[test]
    fn reserved_windows_device_names_table() {
        for n in [
            "CON",
            "con.txt",
            "PRN",
            "Aux",
            "NUL",
            "nul .txt",
            "CONIN$",
            "CONOUT$",
            "COM0",
            "COM1",
            "com9.tar.gz",
            "LPT0",
            "lpt5",
            "LPT9.log",
            "COM\u{b9}",
            "COM\u{b2}.txt",
            "LPT\u{b3}",
        ] {
            assert!(is_windows_reserved_name(n), "{n:?} is reserved");
        }
        for n in [
            "COM10",
            "COM",
            "COMX",
            "LPT",
            "CONSOLE",
            "xcon",
            "COM\u{b9}x",
            "COM1x",
            "a.com1",
            "NULL",
            "",
            ".con",
        ] {
            assert!(!is_windows_reserved_name(n), "{n:?} is not reserved");
        }
    }

    /// A name made up for a "keep both" copy yields to a real name from the listing that turns up later.
    #[test]
    fn a_generated_name_yields_to_a_real_one() {
        let mut ns = NameSet::new();
        assert!(ns.reserve_generated("x (1)", LocalNameRules::UNIX));
        assert!(
            !ns.reserve_generated("x (1)", LocalNameRules::UNIX),
            "taken twice"
        );
        // The listing now has a real `x (1)`: it gets its own name.
        assert_eq!(
            ns.claim("x (1)", LocalNameRules::UNIX),
            ("x (1)".to_string(), false)
        );
        // ... which is taken for real from then on.
        assert_eq!(
            ns.claim("x (1)", LocalNameRules::UNIX),
            ("x (1) (2)".to_string(), true)
        );
        let mut ns = NameSet::new();
        assert!(ns.reserve_generated("y (1)", LocalNameRules::UNIX));
        assert!(ns.reserve("y (1)", LocalNameRules::UNIX));
        assert!(!ns.reserve("y (1)", LocalNameRules::UNIX));
    }

    const W: LocalNameRules = LocalNameRules::WINDOWS;
    const U: LocalNameRules = LocalNameRules::UNIX;

    fn s(raw: &str, rules: LocalNameRules) -> String {
        sanitize_component(raw.as_bytes(), rules).unwrap().name
    }

    #[test]
    fn traversal_is_refused_not_repaired() {
        for bad in [
            &b".."[..],
            b".",
            b"",
            b"a/b",
            b"/etc/passwd",
            b"../x",
            b"a\0b",
            b"..\\..\\x/y",
        ] {
            assert!(
                matches!(
                    sanitize_component(bad, U),
                    Err(SftpError::InvalidName { .. })
                ),
                "{bad:?}"
            );
            assert!(sanitize_component(bad, W).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn backslash_is_data_on_unix_and_a_separator_on_windows() {
        assert_eq!(s("..\\x", U), "..\\x");
        assert_eq!(s("..\\x", W), ".._x");
        assert_eq!(s("C:evil", W), "C_evil");
    }

    #[test]
    fn windows_reserved_names() {
        for n in [
            "CON",
            "con",
            "NUL.txt",
            "Aux.tar.gz",
            "COM1",
            "lpt9.log",
            "COM¹",
        ] {
            let r = s(n, W);
            assert!(r.starts_with('_'), "{n} -> {r}");
        }
        // Windows ignores trailing dots and spaces, so these name the devices too: whatever
        // comes out must no longer be one.
        for n in ["COM1 ", "CON.", "nul. ", "AUX .txt"] {
            let r = s(n, W);
            assert!(
                !win_reserved_stem(r.split('.').next().unwrap_or("")),
                "{n} -> {r}"
            );
            assert!(!r.ends_with('.') && !r.ends_with(' '), "{n} -> {r}");
        }
        for n in ["CONSOLE", "COM10", "COM", "LPT", "nul0", "xcon"] {
            assert_eq!(s(n, W), n, "{n}");
        }
        assert_eq!(s("CON", U), "CON");
    }

    #[test]
    fn windows_trailing_dots_and_spaces() {
        assert_eq!(s("name.", W), "name_");
        assert_eq!(s("name  ", W), "name__");
        assert_eq!(s("name. . ", W), "name____");
        assert_eq!(s("name.", U), "name.");
        // They must not alias another file.
        assert_ne!(s("a.", W), s("a", W));
    }

    #[test]
    fn windows_forbidden_characters() {
        assert_eq!(s("a<b>c:d\"e|f?g*h", W), "a_b_c_d_e_f_g_h");
        assert_eq!(s("a<b", U), "a<b");
    }

    #[test]
    fn control_bidi_and_invalid_utf8() {
        assert_eq!(s("a\nb\x1b[0m", U), "a_b_[0m");
        let r = s("photo\u{202E}gpj.exe", U);
        assert!(!r.contains('\u{202E}'));
        assert!(r.contains('_'));
        assert_eq!(s("a\u{200B}b", U), "a_b");
        let n = sanitize_component(b"bad\xff\xfename", U).unwrap();
        assert_eq!(n.name, "bad__name");
        assert!(n.changed);
        assert!(!sanitize_component(b"fine.txt", U).unwrap().changed);
    }

    #[test]
    fn long_names_are_cut_on_a_char_boundary() {
        let long = "é".repeat(300);
        let r = s(&long, U);
        assert!(r.len() <= MAX_NAME_BYTES);
        assert!(r.chars().all(|c| c == 'é'));
    }

    #[test]
    fn case_collisions() {
        let mut set = NameSet::new();
        assert_eq!(set.claim("File.txt", W), ("File.txt".into(), false));
        assert_eq!(set.claim("file.TXT", W), ("file (2).TXT".into(), true));
        assert_eq!(set.claim("FILE.txt", W), ("FILE (3).txt".into(), true));
        let mut u = NameSet::new();
        assert!(!u.claim("File.txt", U).1);
        assert!(!u.claim("file.txt", U).1);
        assert!(u.claim("file.txt", U).1);
    }

    #[test]
    fn suffix_keeps_extension_and_length() {
        assert_eq!(with_suffix("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(with_suffix(".bashrc", 2), ".bashrc (2)");
        let long = format!("{}.txt", "x".repeat(255));
        assert!(with_suffix(&long, 12).len() <= MAX_NAME_BYTES);
    }

    #[test]
    fn join_local_refuses_separators() {
        let d = Path::new("dest");
        assert!(join_local(d, "ok.txt").is_ok());
        for bad in ["..", ".", "", "a/b", "a\0"] {
            assert!(join_local(d, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn remote_path_helpers() {
        let p = RemotePath::from("/a/b");
        assert_eq!(p.join(b"c").as_bytes(), b"/a/b/c");
        assert_eq!(RemotePath::from("/").join(b"c").as_bytes(), b"/c");
        assert_eq!(p.file_name(), Some(&b"b"[..]));
        assert_eq!(p.parent().unwrap().as_bytes(), b"/a");
        assert_eq!(RemotePath::from("/a").parent().unwrap().as_bytes(), b"/");
        assert_eq!(RemotePath::from("rel").parent(), None);
        assert_eq!(RemotePath::from("/a/b/").file_name(), Some(&b"b"[..]));
        assert!(
            !RemotePath::from("/a\x1b[2J\u{202e}b")
                .display()
                .as_str()
                .contains('\x1b')
        );
    }

    #[test]
    fn finding11a_short_alias_shapes_lose_their_tilde_on_windows() {
        assert_eq!(s("REPORT~1.TXT", W), "REPORT_1.TXT");
        assert_eq!(s("progra~12", W), "progra_12");
        assert_eq!(s("a~b.txt", W), "a~b.txt");
        assert_eq!(s("REPORT~1.TXT", U), "REPORT~1.TXT");
    }

    #[test]
    fn overlong_names_cannot_bypass_windows_rules() {
        // 8.3 short-alias bypass via >255-byte padding + suffix.
        let alias = format!("REPORT~1.TXT{}.a", " ".repeat(242));
        let r = s(&alias, W);
        assert!(r.len() <= MAX_NAME_BYTES && !r.is_empty());
        assert!(!r.ends_with('.') && !r.ends_with(' '), "{r}");
        assert_ne!(r, "REPORT~1.TXT");
        assert!(!r.contains("~1"), "short alias tilde must be defused: {r}");

        // Reserved DOS device name bypass via >255-byte padding + suffix.
        for raw in [
            format!("CON{}a", " ".repeat(252)),
            format!("CON.txt{}a", " ".repeat(248)),
            format!("NUL.{}a", " ".repeat(251)),
        ] {
            let r = s(&raw, W);
            assert!(r.len() <= MAX_NAME_BYTES && !r.is_empty());
            assert!(!r.ends_with('.') && !r.ends_with(' '), "{r}");
            assert!(
                !win_reserved_stem(r.split('.').next().unwrap_or("")),
                "reserved device stem survived: {r}"
            );
        }

        // All-dots >255-byte input must not collapse to an empty component.
        let dots = format!("{}a", ".".repeat(255));
        let r = s(&dots, W);
        assert!(r.len() <= MAX_NAME_BYTES && !r.is_empty(), "{r:?}");
        assert!(!r.ends_with('.') && !r.ends_with(' '), "{r}");
    }

    #[test]
    fn finding11bc_folding_matches_the_file_system() {
        // macOS: NFC and NFD spellings of one name are one file; case folds like the OS does.
        let (nfc, nfd) = ("\u{e9}t\u{e9}", "e\u{301}te\u{301}");
        let m = LocalNameRules::MACOS;
        assert_eq!(fold_key(nfc, m), fold_key(nfd, m));
        assert_ne!(fold_key(nfc, U), fold_key(nfd, U));
        assert_eq!(fold_key("Stra\u{df}e", m), fold_key("STRASSE", m));
        let mut set = NameSet::new();
        assert_eq!(set.claim(nfc, m), (nfc.to_string(), false));
        assert!(set.claim(nfd, m).1, "NFD twin must be renamed");
        assert!(!set.contains("other", m));
    }
}
