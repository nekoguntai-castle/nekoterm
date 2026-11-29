//! What a tab is called, and what a split opens. Plain functions with no window state, so the
//! rules are tested directly.
//!
//! A tab's label is stable: it is the name the user gave it, else what its first (origin) pane was
//! opened as (the shell's short name, the bookmark's title, the quick-connect address). It never
//! follows the focused pane and never takes the shell's own terminal title (OSC 0 and 2), which a
//! program chooses and which is often a long path or a command line. That title is shown as
//! secondary text in the tab's tooltip only, sanitised by `ui::display`.

use crate::ui::display::{display_text, tab_title_text};

/// Longest tab name the user can give, and the longest label the strip builds.
pub const NAME_MAX: usize = 60;

/// The short name of a shell program: "PowerShell", "Command Prompt", "Git Bash", "bash", the file
/// name without its extension for any other. `exec` is the program as configured (a path or a bare
/// name); only its text is looked at, nothing is read from disk.
pub fn shell_short_name(exec: &str) -> String {
    let norm = exec.trim().replace('\\', "/");
    let base = norm.rsplit('/').next().unwrap_or("").trim();
    let lower = base.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match stem {
        "" => "shell".to_string(),
        "powershell" | "pwsh" => "PowerShell".to_string(),
        "cmd" => "Command Prompt".to_string(),
        "git-bash" => "Git Bash".to_string(),
        "bash" if is_git_path(&norm) => "Git Bash".to_string(),
        "wsl" => "WSL".to_string(),
        other => {
            // Keep the file's own spelling, minus the extension.
            let keep = base.len() - (lower.len() - other.len());
            display_text(&base[..keep], NAME_MAX)
        }
    }
}

/// A path with a `Git` folder in it (Git for Windows keeps its `bash.exe` under it).
fn is_git_path(norm: &str) -> bool {
    norm.to_ascii_lowercase().split('/').any(|p| p == "git")
}

/// What kind of session a pane holds, for its label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneKind {
    Local,
    /// SSH, telnet or serial (and the file browser, which is an SSH pane).
    Remote,
    /// A tab with no session.
    Other,
}

/// The label of one pane. `open_label` is what it was opened as (the shell's short name, the
/// bookmark's title or the quick-connect address). A local pane whose shell has reported its
/// directory (shell integration) shows the directory's last name instead; `dir_leaf` is that,
/// already sanitised. A remote pane never takes anything but its open label: neither the server's
/// title nor its directory.
pub fn pane_label(kind: PaneKind, open_label: &str, dir_leaf: Option<&str>) -> String {
    let leaf = dir_leaf.map(str::trim).filter(|l| !l.is_empty());
    let text = match (kind, leaf) {
        (PaneKind::Local, Some(l)) => l,
        _ => open_label,
    };
    let t = tab_title_text(text, "tab");
    display_text(&t, NAME_MAX)
}

/// A name typed by the user for a tab: sanitised, single-line, at most [`NAME_MAX`] characters.
/// `None` for an empty (or all-whitespace) name, which means "use the automatic label".
pub fn clean_name(raw: &str) -> Option<String> {
    let t = display_text(raw, NAME_MAX);
    (!t.is_empty()).then_some(t)
}

/// The tooltip of a tab: its full label, and the shell's own title under it when that says
/// something else. `secondary` is the focused pane's terminal title, untrusted: sanitised here.
pub fn tooltip(label: &str, secondary: &str) -> String {
    let s = display_text(secondary, 200);
    if s.is_empty() || s == label {
        label.to_string()
    } else {
        format!("{label}\n{s}")
    }
}

/// What a split of a pane opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitTarget {
    /// A local shell (the default profile).
    LocalShell,
    /// Another session of the bookmark the pane was opened from.
    Bookmark(String),
    /// Another session of the quick-connect address the pane was opened from.
    Quick(String),
    /// A Private pane: nothing about it was saved, so there is nothing to open again. The split
    /// is a local shell, and the person is told why.
    PrivateLocalShell,
}

/// What the pane being split is.
#[derive(Clone, Copy, Debug)]
pub struct SplitSource<'a> {
    pub kind: PaneKind,
    /// A file browser pane: its split is a shell like a local pane's.
    pub files: bool,
    pub private: bool,
    pub bookmark_id: Option<&'a str>,
    /// The address a (non-private) quick connect was opened from.
    pub quick_text: Option<&'a str>,
}

/// The target of a plain "Split right / down" on `src`. A remote pane opens another session to
/// the same host (its bookmark, or its quick-connect address); a Private one gets a local shell
/// (it has no saved address, and a second Private connection is the person's to ask for); local
/// panes and Files panes keep opening a local shell. `local_only` is the explicit local-shell
/// action: always a local shell.
pub fn split_target(src: &SplitSource, local_only: bool) -> SplitTarget {
    if local_only || src.kind != PaneKind::Remote || src.files {
        return SplitTarget::LocalShell;
    }
    if src.private {
        return SplitTarget::PrivateLocalShell;
    }
    if let Some(b) = src.bookmark_id {
        return SplitTarget::Bookmark(b.to_string());
    }
    match src.quick_text.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => SplitTarget::Quick(t.to_string()),
        None => SplitTarget::LocalShell,
    }
}

/// Does the right-click menu offer "Split right (same host)"? Where a plain split would open a
/// session to the same host.
pub fn splits_to_same_host(src: &SplitSource) -> bool {
    matches!(
        split_target(src, false),
        SplitTarget::Bookmark(_) | SplitTarget::Quick(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_path_becomes_its_short_name() {
        for (exec, want) in [
            ("C:\\Program Files\\PowerShell\\7\\pwsh.exe", "PowerShell"),
            ("pwsh", "PowerShell"),
            (
                "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
                "PowerShell",
            ),
            ("C:\\Windows\\System32\\cmd.exe", "Command Prompt"),
            ("CMD.EXE", "Command Prompt"),
            ("C:\\Program Files\\Git\\bin\\bash.exe", "Git Bash"),
            ("C:\\Program Files\\Git\\git-bash.exe", "Git Bash"),
            ("/usr/bin/bash", "bash"),
            ("bash", "bash"),
            ("/usr/bin/zsh", "zsh"),
            ("/usr/bin/fish", "fish"),
            ("C:\\Windows\\System32\\wsl.exe", "WSL"),
            ("C:\\tools\\Nu.exe", "Nu"),
            ("", "shell"),
            ("/", "shell"),
        ] {
            assert_eq!(shell_short_name(exec), want, "{exec}");
        }
    }

    #[test]
    fn a_local_tab_never_shows_a_path() {
        // The shell's own title (PowerShell sets its install path) is not an input of the label.
        let l = pane_label(PaneKind::Local, "PowerShell", None);
        assert_eq!(l, "PowerShell");
        assert!(!l.contains('\\') && !l.contains(".exe"));
    }

    #[test]
    fn a_local_pane_with_a_known_directory_shows_its_last_name() {
        assert_eq!(pane_label(PaneKind::Local, "bash", Some("src")), "src");
        assert_eq!(pane_label(PaneKind::Local, "bash", Some("  ")), "bash");
    }

    #[test]
    fn a_remote_label_is_the_bookmark_title_or_the_address_and_nothing_else() {
        assert_eq!(pane_label(PaneKind::Remote, "prod web", None), "prod web");
        assert_eq!(
            pane_label(PaneKind::Remote, "me@host:2222", Some("etc")),
            "me@host:2222",
            "a directory never replaces a remote label"
        );
    }

    #[test]
    fn a_label_is_one_clean_line_ending_in_an_ellipsis_when_cut() {
        let long = "x".repeat(200);
        let l = pane_label(PaneKind::Remote, &long, None);
        assert_eq!(l.chars().count(), NAME_MAX);
        assert!(l.ends_with('\u{2026}'));
        let l = pane_label(PaneKind::Remote, "a\u{202e}b\nc\x1b", None);
        assert_eq!(l, "ab c");
        assert_eq!(pane_label(PaneKind::Other, "  ", None), "tab");
    }

    #[test]
    fn a_name_is_cleaned_and_empty_means_automatic() {
        assert_eq!(clean_name("  db \n"), Some("db".into()));
        assert_eq!(clean_name("   "), None);
        assert_eq!(clean_name(""), None);
        assert_eq!(clean_name("a\u{202e}b"), Some("ab".into()));
        let n = clean_name(&"y".repeat(500)).expect("name");
        assert_eq!(n.chars().count(), NAME_MAX);
    }

    #[test]
    fn the_tooltip_adds_the_shell_title_only_when_it_differs() {
        assert_eq!(tooltip("prod", ""), "prod");
        assert_eq!(tooltip("prod", "prod"), "prod");
        assert_eq!(tooltip("prod", "me@host: ~"), "prod\nme@host: ~");
        assert_eq!(
            tooltip("prod", "x\u{202e}\ny"),
            "prod\nx y",
            "an untrusted title is sanitised"
        );
    }

    fn src<'a>(kind: PaneKind) -> SplitSource<'a> {
        SplitSource {
            kind,
            files: false,
            private: false,
            bookmark_id: None,
            quick_text: None,
        }
    }

    #[test]
    fn a_split_of_a_bookmark_pane_opens_the_same_bookmark() {
        let s = SplitSource {
            bookmark_id: Some("b1"),
            ..src(PaneKind::Remote)
        };
        assert_eq!(split_target(&s, false), SplitTarget::Bookmark("b1".into()));
        assert!(splits_to_same_host(&s));
    }

    #[test]
    fn a_split_of_a_quick_connect_pane_opens_the_same_address() {
        let s = SplitSource {
            quick_text: Some(" me@host:2222 "),
            ..src(PaneKind::Remote)
        };
        assert_eq!(
            split_target(&s, false),
            SplitTarget::Quick("me@host:2222".into())
        );
        assert!(splits_to_same_host(&s));
    }

    #[test]
    fn a_private_pane_splits_to_a_local_shell() {
        let s = SplitSource {
            private: true,
            quick_text: Some("me@host"),
            ..src(PaneKind::Remote)
        };
        assert_eq!(split_target(&s, false), SplitTarget::PrivateLocalShell);
        assert!(!splits_to_same_host(&s));
        let b = SplitSource {
            private: true,
            bookmark_id: Some("b1"),
            ..src(PaneKind::Remote)
        };
        assert_eq!(split_target(&b, false), SplitTarget::PrivateLocalShell);
    }

    #[test]
    fn local_and_files_panes_keep_opening_a_local_shell() {
        assert_eq!(
            split_target(&src(PaneKind::Local), false),
            SplitTarget::LocalShell
        );
        let l = SplitSource {
            bookmark_id: Some("local-profile"),
            ..src(PaneKind::Local)
        };
        assert_eq!(split_target(&l, false), SplitTarget::LocalShell);
        let f = SplitSource {
            files: true,
            bookmark_id: Some("b1"),
            ..src(PaneKind::Remote)
        };
        assert_eq!(split_target(&f, false), SplitTarget::LocalShell);
        assert_eq!(
            split_target(&src(PaneKind::Other), false),
            SplitTarget::LocalShell
        );
        assert!(!splits_to_same_host(&l));
    }

    #[test]
    fn a_remote_pane_with_no_address_falls_back_to_a_local_shell() {
        let s = SplitSource {
            quick_text: Some("  "),
            ..src(PaneKind::Remote)
        };
        assert_eq!(split_target(&s, false), SplitTarget::LocalShell);
    }

    #[test]
    fn the_explicit_local_split_is_always_a_local_shell() {
        let s = SplitSource {
            bookmark_id: Some("b1"),
            ..src(PaneKind::Remote)
        };
        assert_eq!(split_target(&s, true), SplitTarget::LocalShell);
        let p = SplitSource {
            private: true,
            ..src(PaneKind::Remote)
        };
        assert_eq!(split_target(&p, true), SplitTarget::LocalShell);
    }
}
