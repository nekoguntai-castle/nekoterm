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

/// The label of one pane: `open_label`, what it was opened as (the shell's short name, the
/// bookmark's title or the quick-connect address), sanitised. Nothing the session reports later
/// changes it: not the program's title, and not the directory a shell reports (OSC 7), which the
/// window title shows instead (rc.4 on-screen item 10: a tab renamed itself to the folder).
pub fn pane_label(open_label: &str) -> String {
    let t = tab_title_text(open_label, "tab");
    display_text(&t, NAME_MAX)
}

/// A name typed by the user for a tab: sanitised, single-line, at most [`NAME_MAX`] characters.
/// `None` for an empty (or all-whitespace) name, which means "use the automatic label".
pub fn clean_name(raw: &str) -> Option<String> {
    let t = display_text(raw, NAME_MAX);
    (!t.is_empty()).then_some(t)
}

/// Longest secondary text on a tab.
pub const SECONDARY_MAX: usize = 24;

/// The program's own title shown after a local tab's label ("PowerShell · vim notes"), so a tab
/// still says what runs in it. Sanitised and short (an ellipsis when cut). `None` when there is
/// nothing to add: no title, the label again, or a shell's default title, which is the shell's
/// own path ("C:\Program Files\PowerShell\7\pwsh.exe") and says nothing a person wants to read.
/// Text for display only, styled below the stable part; it never becomes the label.
pub fn local_secondary(label: &str, shell: &str, osc: &str) -> Option<String> {
    // Judged whole, then cut: a long path must not slip through because its ".exe" was cut off.
    let t = display_text(osc, 200);
    let lower = t.to_ascii_lowercase();
    let drive = t.len() >= 3 && t.as_bytes()[1] == b':' && matches!(t.as_bytes()[2], b'\\' | b'/');
    let pathlike = drive
        || t.starts_with('/')
        || t.starts_with('\\')
        || t.starts_with('~')
        || lower.ends_with(".exe")
        || lower.contains(".exe ");
    if t.is_empty() || pathlike || t.eq_ignore_ascii_case(label) || t.eq_ignore_ascii_case(shell) {
        return None;
    }
    Some(display_text(&t, SECONDARY_MAX))
}

/// The name to keep for an answer in the Rename dialog. `auto` is the tab's automatic label. An
/// empty answer, the automatic label itself, or the automatic label cut short with "…" (a tab
/// that was copied out of the strip) means "no name": the tab keeps following its pane. A cut
/// text is never kept as a name.
pub fn name_to_store(answer: &str, auto: &str) -> Option<String> {
    let name = clean_name(answer)?;
    if name == auto {
        return None;
    }
    if let Some(prefix) = name.strip_suffix('\u{2026}')
        && auto.starts_with(prefix)
    {
        return None;
    }
    Some(name)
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
    /// Another session of the shell-list shell, container or discovered host the local pane was
    /// opened as (its origin). The app rebuilds it from the structured target and validates it;
    /// when that fails the split opens nothing and says why.
    Origin(SplitOrigin),
    /// A Private pane: nothing about it was saved, so there is nothing to open again. The split
    /// is a local shell, and the person is told why.
    PrivateLocalShell,
    /// A pane that was retargeted by "Edit and retry": its bookmark or address is no longer where it
    /// is connected, so the split is a local shell and the person is told why.
    EditedLocalShell,
}

/// What a local pane was opened as, when that is not the default shell. Decided from the pane's
/// origin by the app (`pane_origin::split_origin`); the noun is what the menu says a split opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SplitOrigin {
    /// The default shell (or a pane with no origin of its own): a split opens the default shell.
    #[default]
    DefaultShell,
    /// A shell picked from the shell list.
    Shell,
    /// A container shell.
    Container,
    /// A discovered host (WSL, SSM, Multipass, Lima).
    Host,
}

impl SplitOrigin {
    /// "same shell", "same container", ...: the menu's words for what a split opens.
    pub fn noun(self) -> Option<&'static str> {
        match self {
            SplitOrigin::DefaultShell => None,
            SplitOrigin::Shell => Some("shell"),
            SplitOrigin::Container => Some("container"),
            SplitOrigin::Host => Some("host"),
        }
    }
}

/// What the pane being split is.
#[derive(Clone, Copy, Debug)]
pub struct SplitSource<'a> {
    pub kind: PaneKind,
    /// A file browser pane: its split is a shell like a local pane's.
    pub files: bool,
    pub private: bool,
    /// The pane was retargeted by "Edit and retry" (it is connected somewhere else than its
    /// bookmark or address says).
    pub edited: bool,
    pub bookmark_id: Option<&'a str>,
    /// The address a (non-private) quick connect was opened from.
    pub quick_text: Option<&'a str>,
    /// What a local pane was opened as (`DefaultShell` for every other pane).
    pub origin: SplitOrigin,
}

/// The target of a plain "Split right / down" on `src`. A remote pane opens another session to
/// the same host (its bookmark, or its quick-connect address); a Private one gets a local shell
/// (it has no saved address, and a second Private connection is the person's to ask for); local
/// panes and Files panes keep opening a local shell. `local_only` is the explicit local-shell
/// action: always a local shell.
pub fn split_target(src: &SplitSource, local_only: bool) -> SplitTarget {
    if local_only || src.files || !matches!(src.kind, PaneKind::Remote | PaneKind::Local) {
        return SplitTarget::LocalShell;
    }
    let local = src.kind == PaneKind::Local;
    if src.private && !local {
        return SplitTarget::PrivateLocalShell;
    }
    if src.edited && !local {
        return SplitTarget::EditedLocalShell;
    }
    // A bookmark outranks everything, as in `pane_origin::origin_record`.
    if let Some(b) = src.bookmark_id {
        return SplitTarget::Bookmark(b.to_string());
    }
    if local {
        return match src.origin {
            SplitOrigin::DefaultShell => SplitTarget::LocalShell,
            o => SplitTarget::Origin(o),
        };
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

/// The word the right-click menu puts in "Split right (same ...)" for a local pane that splits to
/// its own shell-list shell, container or discovered host.
pub fn splits_to_same_target(src: &SplitSource) -> Option<&'static str> {
    match split_target(src, false) {
        SplitTarget::Origin(o) => o.noun(),
        _ => None,
    }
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
        let l = pane_label("PowerShell");
        assert_eq!(l, "PowerShell");
        assert!(!l.contains('\\') && !l.contains(".exe"));
    }

    #[test]
    fn a_local_label_stays_the_shell_name_when_the_shell_reports_its_directory() {
        // rc.4 on-screen item 10: the tab was renamed to the folder once OSC 7 arrived. The
        // directory belongs in the window title; the tab keeps what it was opened as.
        assert_eq!(pane_label("bash"), "bash");
        assert_eq!(pane_label("PowerShell"), "PowerShell");
    }

    #[test]
    fn a_remote_label_is_the_bookmark_title_or_the_address_and_nothing_else() {
        assert_eq!(pane_label("prod web"), "prod web");
        assert_eq!(
            pane_label("me@host:2222"),
            "me@host:2222",
            "a directory never replaces a remote label"
        );
    }

    #[test]
    fn a_label_is_one_clean_line_ending_in_an_ellipsis_when_cut() {
        let long = "x".repeat(200);
        let l = pane_label(&long);
        assert_eq!(l.chars().count(), NAME_MAX);
        assert!(l.ends_with('\u{2026}'));
        let l = pane_label("a\u{202e}b\nc\x1b");
        assert_eq!(l, "ab c");
        assert_eq!(pane_label("  "), "tab");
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
            edited: false,
            bookmark_id: None,
            quick_text: None,
            origin: SplitOrigin::DefaultShell,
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
    fn files_and_other_panes_keep_opening_a_local_shell() {
        assert_eq!(
            split_target(&src(PaneKind::Local), false),
            SplitTarget::LocalShell
        );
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
        assert!(!splits_to_same_host(&src(PaneKind::Local)));
        assert_eq!(splits_to_same_target(&src(PaneKind::Local)), None);
    }

    #[test]
    fn a_split_of_a_local_bookmark_pane_opens_the_same_bookmark_like_an_ssh_one() {
        let l = SplitSource {
            bookmark_id: Some("local-profile"),
            ..src(PaneKind::Local)
        };
        assert_eq!(
            split_target(&l, false),
            SplitTarget::Bookmark("local-profile".into())
        );
        assert!(splits_to_same_host(&l));
        // The explicit local split is still a local shell.
        assert_eq!(split_target(&l, true), SplitTarget::LocalShell);
    }

    #[test]
    fn a_split_of_a_shell_list_container_or_host_pane_opens_the_same_target() {
        for origin in [
            SplitOrigin::Shell,
            SplitOrigin::Container,
            SplitOrigin::Host,
        ] {
            let s = SplitSource {
                origin,
                ..src(PaneKind::Local)
            };
            assert_eq!(split_target(&s, false), SplitTarget::Origin(origin));
            assert_eq!(splits_to_same_target(&s), origin.noun());
            assert!(!splits_to_same_host(&s));
            assert_eq!(split_target(&s, true), SplitTarget::LocalShell);
        }
        // A bookmark id outranks the origin, as in `origin_record`.
        let b = SplitSource {
            origin: SplitOrigin::Shell,
            bookmark_id: Some("b1"),
            ..src(PaneKind::Local)
        };
        assert_eq!(split_target(&b, false), SplitTarget::Bookmark("b1".into()));
        // The default shell keeps today's behaviour.
        let d = SplitSource {
            origin: SplitOrigin::DefaultShell,
            ..src(PaneKind::Local)
        };
        assert_eq!(split_target(&d, false), SplitTarget::LocalShell);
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

    #[test]
    fn a_local_tab_shows_the_programs_title_as_secondary_text() {
        assert_eq!(
            local_secondary("PowerShell", "PowerShell", "vim notes"),
            Some("vim notes".into())
        );
        // Nothing to add: empty, the label itself, or a shell's default title (its path).
        assert_eq!(local_secondary("PowerShell", "PowerShell", ""), None);
        assert_eq!(
            local_secondary("PowerShell", "PowerShell", "powershell"),
            None
        );
        // The shell's own name (the default title of the tab) is not a program: "~ · bash" says nothing.
        assert_eq!(local_secondary("~", "bash", "bash"), None);
        for path in [
            "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
            "C:/Windows/System32/cmd.exe",
            "/usr/bin/bash",
            "~/src",
            "Administrator: C:\\Windows\\system32\\cmd.exe",
        ] {
            // Only a leading path or a ".exe" is dropped; the last form ends in ".exe".
            assert_eq!(local_secondary("x", "x", path), None, "{path}");
        }
    }

    #[test]
    fn the_secondary_text_is_sanitised_and_cut_with_an_ellipsis() {
        let s = local_secondary("bash", "bash", &"y".repeat(100)).expect("text");
        assert_eq!(s.chars().count(), SECONDARY_MAX);
        assert!(s.ends_with('\u{2026}'));
        assert_eq!(
            local_secondary("bash", "bash", "a\u{202e}b\nc\x1b"),
            Some("ab c".into())
        );
    }

    #[test]
    fn an_answer_that_is_the_automatic_label_is_no_name() {
        assert_eq!(name_to_store("db", "prod"), Some("db".into()));
        assert_eq!(name_to_store("", "prod"), None);
        assert_eq!(name_to_store("  ", "prod"), None);
        assert_eq!(name_to_store("prod", "prod"), None, "the label itself");
        assert_eq!(name_to_store(" prod ", "prod"), None);
        let long = "z".repeat(100);
        let auto = pane_label(&long);
        assert!(auto.ends_with('\u{2026}'));
        assert_eq!(
            name_to_store(&auto, &auto),
            None,
            "a cut label is not a name"
        );
        let cut = format!("{}\u{2026}", &auto[..10]);
        assert_eq!(name_to_store(&cut, &auto), None, "nor a shorter cut of it");
        assert_eq!(
            name_to_store("zzz\u{2026}", "other"),
            Some("zzz\u{2026}".into()),
            "an ellipsis the person typed in a name that is not a cut label stays"
        );
    }

    #[test]
    fn an_edited_retry_pane_does_not_split_to_its_old_target() {
        let b = SplitSource {
            edited: true,
            bookmark_id: Some("b1"),
            ..src(PaneKind::Remote)
        };
        assert_eq!(split_target(&b, false), SplitTarget::EditedLocalShell);
        assert!(
            !splits_to_same_host(&b),
            "the menu does not promise the old host"
        );
        let q = SplitSource {
            edited: true,
            quick_text: Some("me@host"),
            ..src(PaneKind::Remote)
        };
        assert_eq!(split_target(&q, false), SplitTarget::EditedLocalShell);
        // The explicit local split is a local shell all the same.
        assert_eq!(split_target(&q, true), SplitTarget::LocalShell);
    }
}
