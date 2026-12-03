//! Pure path escaping and remote-directory validation for dragging OS files onto a terminal pane.
//!
//! No I/O, no UI dependencies: every rule is unit tested directly.
//!
//! # Security invariants
//! - Dropped filenames never emit NUL (`\0`) or raw CR/LF bytes into a terminal: POSIX/WSL encode
//!   control characters via ANSI-C `$'...'` quoting without literal newlines; PowerShell refuses
//!   control characters (`None`), and Cmd refuses control characters as well as `"`, `%`, and `!`
//!   so `cmd.exe` cannot expand environment variables or break out of quotes.
//! - Untrusted remote CWD reports (OSC 7 / 9;9) are strictly validated (rejecting `..` segments
//!   and control/invisible/bidi characters) and only ever used as an editable, user-confirmed
//!   suggestion in the SSH upload dialog, never acted upon silently.

use crate::ui::display::display_text;
use nekoterm_core::shell::ShellKind;
use std::path::{Path, PathBuf};

/// Maximum byte length accepted for a remote directory path.
pub const MAX_REMOTE_DIR_BYTES: usize = 4096;

/// Maximum number of queued terminal-drop upload batches kept per host/view while connecting.
pub const MAX_PENDING_DROP_UPLOADS: usize = 16;

/// Where the pre-filled remote directory in the SSH upload confirmation dialog came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropDirSource {
    /// Reported by the remote shell via OSC 7 or OSC 9;9 (untrusted terminal output).
    ReportedCwd,
    /// Current directory of an open SFTP Files view for this host.
    FilesPaneCwd,
    /// Fallback to the remote user's home folder once SFTP connects.
    RemoteHome,
}

/// Resolved initial target directory for an SSH terminal file drop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropTargetDir {
    /// Absolute remote path (no trailing `/` except root `/`), or empty string for `RemoteHome`.
    pub path: String,
    pub source: DropDirSource,
}

/// Infer the shell kind from a program name or full executable path.
pub fn infer_shell_kind(program: &str) -> ShellKind {
    let trimmed = program.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return ShellKind::Posix;
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);
    match stem {
        "pwsh" | "pwsh-preview" => ShellKind::PowerShell,
        "powershell" => ShellKind::WindowsPowerShell,
        "cmd" => ShellKind::Cmd,
        "wsl" => ShellKind::Wsl,
        _ => ShellKind::Posix,
    }
}

/// Escape a single local path for pasting into a shell of `kind`.
///
/// Returns `None` if the path is empty, not valid UTF-8, contains NUL (`\0`), or contains
/// control characters that cannot be represented safely without raw newlines in `kind`.
pub fn escape_path_for_shell(path: &Path, kind: ShellKind) -> Option<String> {
    let raw = path.to_str()?;
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    match kind {
        ShellKind::Posix => escape_posix(raw),
        ShellKind::PowerShell | ShellKind::WindowsPowerShell => escape_powershell(raw),
        ShellKind::Cmd => escape_cmd(raw),
        ShellKind::Wsl => {
            let converted = windows_path_to_wsl(raw);
            escape_posix(&converted)
        }
    }
}

/// Format one or more local paths for pasting into a shell of `kind`, separated by single spaces.
///
/// Fails closed (`None`) if `paths` is empty or any path in `paths` cannot be safely escaped.
pub fn format_paths_for_shell(paths: &[PathBuf], kind: ShellKind) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(paths.len());
    for p in paths {
        parts.push(escape_path_for_shell(p, kind)?);
    }
    Some(parts.join(" "))
}

fn is_posix_safe_bare(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'@' | b':' | b'+' | b'-')
        })
}

/// Escape a path that lives on a POSIX server (text, not a local path) for pasting into its shell.
pub fn escape_posix_text(s: &str) -> Option<String> {
    escape_posix(s)
}

/// Known limit: tcsh expands `!` (history) even inside single quotes; bash, zsh, fish and sh do not.
fn escape_posix(s: &str) -> Option<String> {
    if s.is_empty() || s.contains('\0') {
        return None;
    }
    if s.chars().any(char::is_control) {
        // Use ANSI-C quoting ($'...') so no literal CR, LF, ESC or other control bytes enter the
        // terminal while preserving the exact filename for POSIX shells.
        let mut out = String::with_capacity(s.len() + 4);
        out.push_str("$'");
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\x1b' => out.push_str("\\033"),
                c if c.is_control() => {
                    let code = c as u32;
                    if code <= 0x7f {
                        out.push_str(&format!("\\{code:03o}"));
                    } else {
                        out.push_str(&format!("\\u{code:04x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('\'');
        return Some(out);
    }
    if is_posix_safe_bare(s) {
        return Some(s.to_string());
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\\' {
            // Outside the quotes: fish reads `\\` and `\'` as escapes inside single quotes.
            out.push_str("'\\\\'");
        } else if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    Some(out)
}

fn is_powershell_single_quote(c: char) -> bool {
    matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

fn escape_powershell(s: &str) -> Option<String> {
    if s.is_empty() || s.contains('\0') || s.chars().any(char::is_control) {
        return None;
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if is_powershell_single_quote(c) {
            out.push(c);
            out.push(c);
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    Some(out)
}

fn escape_cmd(s: &str) -> Option<String> {
    // Fail closed on NUL, control characters, quotes, and cmd.exe variable-expansion sigils
    // (`%VAR%` and delayed-expansion `!VAR!`), which cmd.exe expands even inside double quotes.
    if s.is_empty()
        || s.contains('\0')
        || s.chars().any(char::is_control)
        || s.contains(['"', '%', '!'])
    {
        return None;
    }
    let needs_quote = s.bytes().any(|b| {
        b.is_ascii_whitespace()
            || matches!(
                b,
                b'&' | b'|' | b'<' | b'>' | b'^' | b'(' | b')' | b';' | b',' | b'=' | b'\''
            )
    });
    if !needs_quote {
        return Some(s.to_string());
    }
    if s.ends_with('\\') {
        let trimmed = s.trim_end_matches('\\');
        if !trimmed.trim().is_empty() && !trimmed.ends_with(':') {
            return Some(format!("\"{trimmed}\""));
        }
        // Preserve degenerate trailing backslashes without letting `\"` escape the closing quote.
        let trailing = s.len() - trimmed.len();
        let mut out = String::with_capacity(s.len() + trailing + 2);
        out.push('"');
        out.push_str(s);
        for _ in 0..trailing {
            out.push('\\');
        }
        out.push('"');
        return Some(out);
    }
    Some(format!("\"{s}\""))
}

/// Convert a Windows path (drive letter `C:\...`, extended `\\?\C:\...`, or WSL UNC
/// `\\wsl.localhost\<distro>\...` / `\\wsl$\<distro>\...`) into a WSL POSIX path.
fn windows_path_to_wsl(raw: &str) -> String {
    // Handle WSL UNC paths dragged from Windows Explorer.
    let lower_prefix = raw.get(..16).map(str::to_ascii_lowercase);
    let unc_rest = if lower_prefix.as_deref() == Some(r"\\wsl.localhost\") {
        Some(&raw[16..])
    } else if raw
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(r"\\wsl$\"))
    {
        Some(&raw[7..])
    } else {
        None
    };
    if let Some(after_host) = unc_rest {
        // Strip the distro name component (`Ubuntu\home\...` -> `/home/...`).
        let mut parts = after_host.splitn(2, ['\\', '/']);
        let distro = parts.next().unwrap_or("");
        if !distro.is_empty() {
            let rest = parts.next().unwrap_or("").replace('\\', "/");
            let trimmed = rest.trim_start_matches('/');
            return if trimmed.is_empty() {
                "/".to_string()
            } else {
                format!("/{trimmed}")
            };
        }
    }

    // Strip Win32 extended-length prefix (`\\?\C:\...`) when followed by a drive letter.
    let stripped = raw
        .strip_prefix(r"\\?\")
        .filter(|rest| {
            let b = rest.as_bytes();
            b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
        })
        .unwrap_or(raw);

    let bytes = stripped.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
    {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        let rest = stripped[2..].replace('\\', "/");
        let trimmed = rest.trim_start_matches('/');
        if trimmed.is_empty() {
            return format!("/mnt/{drive}");
        }
        return format!("/mnt/{drive}/{trimmed}");
    }

    raw.to_string()
}

pub(crate) fn normalize_remote_abs_dir(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > MAX_REMOTE_DIR_BYTES
        || !raw.starts_with('/')
        || raw.contains('\0')
        || raw.chars().any(crate::quick_review::is_invisible)
        || raw.split('/').any(|s| s == "..")
    {
        return None;
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        Some("/".to_string())
    } else {
        Some(trimmed.to_string())
    }
}

/// Resolve the initial target directory for an SSH upload confirmation dialog from the terminal's
/// untrusted OSC 7 / 9;9 reported directory and any open SFTP Files view directory.
///
/// Precedence: valid `reported_cwd` > valid `open_files_cwd` > `RemoteHome` (empty path).
pub fn resolve_drop_remote_dir(
    reported_cwd: Option<&str>,
    open_files_cwd: Option<&str>,
) -> DropTargetDir {
    if let Some(path) = reported_cwd.and_then(normalize_remote_abs_dir) {
        return DropTargetDir {
            path,
            source: DropDirSource::ReportedCwd,
        };
    }
    if let Some(path) = open_files_cwd.and_then(normalize_remote_abs_dir) {
        return DropTargetDir {
            path,
            source: DropDirSource::FilesPaneCwd,
        };
    }
    DropTargetDir {
        path: String::new(),
        source: DropDirSource::RemoteHome,
    }
}

/// Validate the user-confirmed remote folder field in the SSH drop upload dialog.
///
/// Returns:
/// - `Ok(None)` when empty or `"~"` (upload into the remote SFTP home folder),
/// - `Ok(Some(normalized))` for a valid absolute remote path,
/// - `Err(reason)` if the path is relative, too long, contains `..` segments, or contains control
///   / NUL / invisible / bidi characters.
pub fn validate_upload_target_dir(raw: &str) -> Result<Option<String>, &'static str> {
    if raw.contains('\0') || raw.chars().any(crate::quick_review::is_invisible) {
        return Err("Remote folder path cannot contain control or invisible characters.");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "~" {
        return Ok(None);
    }
    if trimmed.len() > MAX_REMOTE_DIR_BYTES {
        return Err("Remote folder path is too long (maximum 4096 bytes).");
    }
    if !trimmed.starts_with('/') {
        return Err("Remote folder must start with '/' (or leave empty for remote home).");
    }
    if trimmed.split('/').any(|s| s == "..") {
        return Err("Remote folder path cannot contain '..' segments.");
    }
    let norm = trimmed.trim_end_matches('/');
    Ok(Some(if norm.is_empty() {
        "/".to_string()
    } else {
        norm.to_string()
    }))
}

fn sanitized_item_name(path: &Path) -> String {
    let raw = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let clean = display_text(&raw, 60);
    if clean.is_empty() {
        "(unnamed)".to_string()
    } else {
        clean
    }
}

/// Short human-readable summary of dropped local items, with control and bidi characters removed.
pub fn drop_summary_label(paths: &[PathBuf]) -> String {
    match paths {
        [] => "0 items".to_string(),
        [only] => sanitized_item_name(only),
        [first, second] => format!(
            "2 items ({}, {})",
            sanitized_item_name(first),
            sanitized_item_name(second)
        ),
        [first, ..] => format!(
            "{} items ({}, ...)",
            paths.len(),
            sanitized_item_name(first)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infer_shell_kind_matches_basenames_and_paths() {
        assert_eq!(infer_shell_kind("pwsh"), ShellKind::PowerShell);
        assert_eq!(
            infer_shell_kind(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            ShellKind::PowerShell
        );
        assert_eq!(infer_shell_kind("/usr/bin/pwsh"), ShellKind::PowerShell);
        assert_eq!(
            infer_shell_kind(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
            ShellKind::WindowsPowerShell
        );
        assert_eq!(
            infer_shell_kind(r"C:\Windows\System32\cmd.exe"),
            ShellKind::Cmd
        );
        assert_eq!(infer_shell_kind("CMD.EXE"), ShellKind::Cmd);
        assert_eq!(
            infer_shell_kind(r"C:\Windows\System32\wsl.exe"),
            ShellKind::Wsl
        );
        assert_eq!(infer_shell_kind("/bin/bash"), ShellKind::Posix);
        assert_eq!(infer_shell_kind("/usr/bin/zsh"), ShellKind::Posix);
        assert_eq!(
            infer_shell_kind(r"C:\Program Files\Git\bin\bash.exe"),
            ShellKind::Posix
        );
        assert_eq!(infer_shell_kind(""), ShellKind::Posix);
        assert_eq!(infer_shell_kind("docker"), ShellKind::Posix);
    }

    #[test]
    fn posix_backslashes_stay_outside_single_quotes_so_fish_cannot_unquote() {
        // In fish, `\'` and `\\` are escapes inside single quotes; a backslash is therefore always
        // written outside the quotes, where every POSIX shell and fish read `\\` as one backslash.
        assert_eq!(
            escape_posix_text(r"/d/a\b").as_deref(),
            Some(r"'/d/a'\\'b'")
        );
        assert_eq!(
            escape_posix_text(r"/d/x\'; touch pwned #").as_deref(),
            Some(r"'/d/x'\\''\''; touch pwned #'")
        );
        assert_eq!(
            escape_posix_text(r"/d/it's").as_deref(),
            Some(r"'/d/it'\''s'")
        );
    }

    #[test]
    fn posix_escaping_handles_bare_spaces_quotes_metachars_and_controls() {
        assert_eq!(
            escape_path_for_shell(Path::new("/tmp/report_2026-01.pdf"), ShellKind::Posix),
            Some("/tmp/report_2026-01.pdf".into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new("/tmp/my file.txt"), ShellKind::Posix),
            Some("'/tmp/my file.txt'".into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new("/tmp/it's here.txt"), ShellKind::Posix),
            Some("'/tmp/it'\\''s here.txt'".into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new("/tmp/$HOME/$(id);rm"), ShellKind::Posix),
            Some("'/tmp/$HOME/$(id);rm'".into())
        );
        // Newlines, CR and ESC are encoded with ANSI-C $'...' without literal control chars,
        // using 3-digit octal so following hex digits are never greedily consumed.
        let nl = escape_path_for_shell(Path::new("/tmp/a\nb\rc\x1bd'e\\f"), ShellKind::Posix)
            .expect("posix ansi-c");
        assert_eq!(nl, r"$'/tmp/a\nb\rc\033d\'e\\f'");
        assert!(!nl.contains('\n'));
        assert!(!nl.contains('\r'));
        assert!(!nl.contains('\x1b'));
        assert_eq!(
            escape_path_for_shell(Path::new("/tmp/a\x01bc"), ShellKind::Posix),
            Some(r"$'/tmp/a\001bc'".into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new("/tmp/a\x1bbc"), ShellKind::Posix),
            Some(r"$'/tmp/a\033bc'".into())
        );
        // NUL and empty are rejected.
        assert_eq!(
            escape_path_for_shell(Path::new("a\0b"), ShellKind::Posix),
            None
        );
        assert_eq!(escape_path_for_shell(Path::new(""), ShellKind::Posix), None);
    }

    #[test]
    fn powershell_escaping_quotes_safely_and_rejects_control_chars() {
        for kind in [ShellKind::PowerShell, ShellKind::WindowsPowerShell] {
            assert_eq!(
                escape_path_for_shell(Path::new(r"C:\Users\dev\report.pdf"), kind),
                Some(r"'C:\Users\dev\report.pdf'".into())
            );
            assert_eq!(
                escape_path_for_shell(Path::new(r"C:\My Files\it's $env:PATH [1].txt"), kind),
                Some(r"'C:\My Files\it''s $env:PATH [1].txt'".into())
            );
            // Smart single quotes are doubled so PowerShell's parser cannot break out.
            assert_eq!(
                escape_path_for_shell(Path::new("a\u{2019}b"), kind),
                Some("'a\u{2019}\u{2019}b'".into())
            );
            assert_eq!(escape_path_for_shell(Path::new("a\nb"), kind), None);
            assert_eq!(escape_path_for_shell(Path::new("a\rb"), kind), None);
            assert_eq!(escape_path_for_shell(Path::new("a\0b"), kind), None);
            assert_eq!(escape_path_for_shell(Path::new(""), kind), None);
        }
    }

    #[test]
    fn cmd_escaping_quotes_spaces_and_metachars_and_fails_closed_on_expansion_or_quotes() {
        assert_eq!(
            escape_path_for_shell(Path::new(r"C:\Users\dev\file.txt"), ShellKind::Cmd),
            Some(r"C:\Users\dev\file.txt".into())
        );
        // Bare drive root has no spaces or metachars and stays unquoted.
        assert_eq!(
            escape_path_for_shell(Path::new(r"C:\"), ShellKind::Cmd),
            Some(r"C:\".into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new(r"C:\My Folder\file.txt"), ShellKind::Cmd),
            Some(r#""C:\My Folder\file.txt""#.into())
        );
        // Trailing backslash on a quoted non-root path is stripped so `\"` never escapes `"`.
        assert_eq!(
            escape_path_for_shell(Path::new(r"C:\My Folder\"), ShellKind::Cmd),
            Some(r#""C:\My Folder""#.into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new(r"C:\a&b|c<d>e^f(g);h,i=j'k"), ShellKind::Cmd),
            Some(r#""C:\a&b|c<d>e^f(g);h,i=j'k""#.into())
        );
        // Fail closed on `%`, `!`, and `"` so cmd.exe can never expand variables or break quotes.
        assert_eq!(
            escape_path_for_shell(Path::new(r"%TEMP%"), ShellKind::Cmd),
            None
        );
        assert_eq!(
            escape_path_for_shell(Path::new(r"%CMDCMDLINE%&calc"), ShellKind::Cmd),
            None
        );
        assert_eq!(
            escape_path_for_shell(Path::new(r"!PATH!"), ShellKind::Cmd),
            None
        );
        assert_eq!(
            escape_path_for_shell(Path::new(r#"C:\a"b&calc"#), ShellKind::Cmd),
            None
        );
        assert_eq!(
            escape_path_for_shell(Path::new("a\nb"), ShellKind::Cmd),
            None
        );
        assert_eq!(
            escape_path_for_shell(Path::new("a\rb"), ShellKind::Cmd),
            None
        );
        assert_eq!(
            escape_path_for_shell(Path::new("a\0b"), ShellKind::Cmd),
            None
        );
    }

    #[test]
    fn wsl_escaping_converts_windows_and_unc_paths_and_applies_posix_quoting() {
        assert_eq!(
            escape_path_for_shell(Path::new(r"C:\foo\bar.txt"), ShellKind::Wsl),
            Some("/mnt/c/foo/bar.txt".into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new(r"D:\My Docs\it's ok.md"), ShellKind::Wsl),
            Some("'/mnt/d/My Docs/it'\\''s ok.md'".into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new(r"\\?\E:\data\out.bin"), ShellKind::Wsl),
            Some("/mnt/e/data/out.bin".into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new(r"C:\"), ShellKind::Wsl),
            Some("/mnt/c".into())
        );
        assert_eq!(
            escape_path_for_shell(
                Path::new(r"\\wsl.localhost\Ubuntu\home\dev\my file.sh"),
                ShellKind::Wsl
            ),
            Some("'/home/dev/my file.sh'".into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new(r"\\wsl$\Debian\etc\hosts"), ShellKind::Wsl),
            Some("/etc/hosts".into())
        );
        assert_eq!(
            escape_path_for_shell(Path::new("/tmp/already posix.txt"), ShellKind::Wsl),
            Some("'/tmp/already posix.txt'".into())
        );
        let nl = escape_path_for_shell(Path::new("C:\\dir\\a\nb"), ShellKind::Wsl).expect("wsl nl");
        assert_eq!(nl, r"$'/mnt/c/dir/a\nb'");
        assert!(!nl.contains('\n'));
    }

    #[test]
    fn format_paths_joins_with_single_space_and_fails_closed() {
        let paths = vec![
            PathBuf::from("/tmp/a.txt"),
            PathBuf::from("/tmp/b c.txt"),
            PathBuf::from("/tmp/d'e.txt"),
        ];
        assert_eq!(
            format_paths_for_shell(&paths, ShellKind::Posix),
            Some("/tmp/a.txt '/tmp/b c.txt' '/tmp/d'\\''e.txt'".into())
        );
        assert_eq!(format_paths_for_shell(&[], ShellKind::Posix), None);
        // Any invalid path rejects the whole batch instead of silently dropping one item.
        let bad = vec![PathBuf::from("/tmp/ok.txt"), PathBuf::from("/tmp/bad\0x")];
        assert_eq!(format_paths_for_shell(&bad, ShellKind::Posix), None);
    }

    #[test]
    fn resolve_drop_remote_dir_validates_and_applies_precedence() {
        // Valid reported CWD wins and strips trailing slash.
        assert_eq!(
            resolve_drop_remote_dir(Some("/var/log/"), Some("/srv/files")),
            DropTargetDir {
                path: "/var/log".into(),
                source: DropDirSource::ReportedCwd,
            }
        );
        // Root stays "/".
        assert_eq!(
            resolve_drop_remote_dir(Some("/"), None),
            DropTargetDir {
                path: "/".into(),
                source: DropDirSource::ReportedCwd,
            }
        );
        assert_eq!(
            resolve_drop_remote_dir(Some("///"), None),
            DropTargetDir {
                path: "/".into(),
                source: DropDirSource::ReportedCwd,
            }
        );
        // Relative, NUL, control chars, or >4096 bytes in reported CWD are rejected -> fallback.
        assert_eq!(
            resolve_drop_remote_dir(Some("relative/path"), Some("/srv/files/")),
            DropTargetDir {
                path: "/srv/files".into(),
                source: DropDirSource::FilesPaneCwd,
            }
        );
        assert_eq!(
            resolve_drop_remote_dir(Some("/tmp/bad\0dir"), Some("/srv/files")),
            DropTargetDir {
                path: "/srv/files".into(),
                source: DropDirSource::FilesPaneCwd,
            }
        );
        assert_eq!(
            resolve_drop_remote_dir(Some("/tmp/bad\ndir"), Some("/srv/files")),
            DropTargetDir {
                path: "/srv/files".into(),
                source: DropDirSource::FilesPaneCwd,
            }
        );
        assert_eq!(
            resolve_drop_remote_dir(Some("/tmp/bad\x7fdir"), None),
            DropTargetDir {
                path: String::new(),
                source: DropDirSource::RemoteHome,
            }
        );
        let too_long = format!("/{}", "a".repeat(MAX_REMOTE_DIR_BYTES));
        assert_eq!(
            resolve_drop_remote_dir(Some(&too_long), None),
            DropTargetDir {
                path: String::new(),
                source: DropDirSource::RemoteHome,
            }
        );
        // Leading space, `..` traversal, and bidi/invisible chars are rejected -> fallback.
        assert_eq!(
            resolve_drop_remote_dir(Some(" /tmp/a "), Some("/srv/files")),
            DropTargetDir {
                path: "/srv/files".into(),
                source: DropDirSource::FilesPaneCwd,
            }
        );
        assert_eq!(
            resolve_drop_remote_dir(Some("/tmp/a   "), None),
            DropTargetDir {
                path: "/tmp/a   ".into(),
                source: DropDirSource::ReportedCwd,
            }
        );
        assert_eq!(
            resolve_drop_remote_dir(Some("/home/u/../../etc"), Some("/srv/files")),
            DropTargetDir {
                path: "/srv/files".into(),
                source: DropDirSource::FilesPaneCwd,
            }
        );
        assert_eq!(
            resolve_drop_remote_dir(Some("/tmp/safe\u{202E}evil"), Some("/srv/files")),
            DropTargetDir {
                path: "/srv/files".into(),
                source: DropDirSource::FilesPaneCwd,
            }
        );
        assert_eq!(
            resolve_drop_remote_dir(None, Some("/home/u/../../etc")),
            DropTargetDir {
                path: String::new(),
                source: DropDirSource::RemoteHome,
            }
        );
        assert_eq!(
            resolve_drop_remote_dir(None, Some("/tmp/safe\u{202E}evil")),
            DropTargetDir {
                path: String::new(),
                source: DropDirSource::RemoteHome,
            }
        );
        // Fallback to RemoteHome when both are missing or invalid.
        assert_eq!(
            resolve_drop_remote_dir(None, None),
            DropTargetDir {
                path: String::new(),
                source: DropDirSource::RemoteHome,
            }
        );
    }

    #[test]
    fn validate_upload_target_dir_checks_user_edits() {
        assert_eq!(validate_upload_target_dir(""), Ok(None));
        assert_eq!(validate_upload_target_dir("   "), Ok(None));
        assert_eq!(validate_upload_target_dir("~"), Ok(None));
        assert_eq!(validate_upload_target_dir("/"), Ok(Some("/".into())));
        assert_eq!(
            validate_upload_target_dir("/var/www/html/"),
            Ok(Some("/var/www/html".into()))
        );
        assert_eq!(
            validate_upload_target_dir(" /tmp/a "),
            Ok(Some("/tmp/a".into()))
        );
        assert_eq!(
            validate_upload_target_dir("/tmp/a   "),
            Ok(Some("/tmp/a".into()))
        );
        assert!(validate_upload_target_dir("relative/dir").is_err());
        assert!(validate_upload_target_dir("/home/u/../../etc").is_err());
        assert!(validate_upload_target_dir("/tmp/safe\u{202E}evil").is_err());
        assert!(validate_upload_target_dir("/bad\0path").is_err());
        assert!(validate_upload_target_dir("/bad\npath").is_err());
        let too_long = format!("/{}", "a".repeat(MAX_REMOTE_DIR_BYTES));
        assert!(validate_upload_target_dir(&too_long).is_err());
    }

    #[test]
    fn drop_summary_label_formats_and_sanitizes() {
        assert_eq!(drop_summary_label(&[]), "0 items");
        assert_eq!(
            drop_summary_label(&[PathBuf::from("/tmp/report.pdf")]),
            "report.pdf"
        );
        assert_eq!(
            drop_summary_label(&[PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")]),
            "2 items (a.txt, b.txt)"
        );
        assert_eq!(
            drop_summary_label(&[
                PathBuf::from("/tmp/report.pdf"),
                PathBuf::from("/tmp/two.txt"),
                PathBuf::from("/tmp/three.txt"),
            ]),
            "3 items (report.pdf, ...)"
        );
        let hostile = drop_summary_label(&[PathBuf::from("/tmp/evil\u{202E}gpj.exe\x1b[31m\n")]);
        assert!(!hostile.contains('\u{202E}'));
        assert!(!hostile.contains('\x1b'));
        assert!(!hostile.contains('\n'));
    }
}
