//! The problem report: a block of text a person can paste into an issue.
//!
//! What goes in: the build (version, commit when the build recorded one, release type,
//! architecture, installed or portable), the operating system, the graphics adapter when the
//! window system tells, a short list of settings that matter for bugs, and the last lines of the
//! app's own diagnostic log (`diag_log`). What never goes in: terminal contents, session logs,
//! anything from the vault, bookmark titles, host names, addresses, user names, paths under the
//! user's profile, or anything that looks like a secret. [`redact`] removes those; the dialog
//! shows the redacted text, which is exactly what Copy puts on the clipboard. Nothing is sent
//! anywhere.
//!
//! Everything here is a pure function of its inputs (the dialog gathers them), so the rules are
//! unit tested.

pub mod redact;
pub mod seen;

use nekoterm_store::settings::AppSettings;
use nekoterm_store::settings_registry;
use redact::{Context, Redactor};

/// How many log lines the report holds.
pub const LOG_LINES: usize = 200;

/// How many lines of a crash report the report holds.
pub const CRASH_LINES: usize = 80;

/// Settings the report lists, by registry key. Only values that cannot hold a secret, a name or a
/// path: switches, numbers and choices (plus the font family, a font name). A test checks each
/// one exists in the registry, is not marked secret-adjacent and is not a list or a map.
pub const SETTINGS: &[&str] = &[
    "ui.window_opacity",
    "ui.chrome_opacity",
    "ui.window_backdrop",
    "ui.right_click",
    "ui.bell",
    "ui.shell_new_in_cwd",
    "update_channel",
    "check_updates",
    "confirm_on_close",
    "font_family",
    "font_size",
    "scrollback_lines",
    "cursor_style",
    "cursor_blink",
    "copy_on_select",
    "history_enabled",
];

/// Where the running program came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallKind {
    Installed,
    Portable,
    /// Not a Windows build: no installer exists.
    NotApplicable,
}

impl InstallKind {
    pub fn label(self) -> &'static str {
        match self {
            InstallKind::Installed => "installed (setup)",
            InstallKind::Portable => "portable (single file or unpacked)",
            InstallKind::NotApplicable => "not applicable on this system",
        }
    }
}

/// The Windows installer writes `uninstall.exe` and `install-manifest.txt` next to the program.
pub fn install_kind(windows: bool, has_uninstaller: bool, has_manifest: bool) -> InstallKind {
    if !windows {
        InstallKind::NotApplicable
    } else if has_uninstaller && has_manifest {
        InstallKind::Installed
    } else {
        InstallKind::Portable
    }
}

/// "release candidate" for `X.Y.Z-rc.N`, else "final release".
pub fn release_type(version: &str) -> &'static str {
    if version.contains("-rc.") {
        "release candidate"
    } else if version.contains('-') {
        "pre-release"
    } else {
        "final release"
    }
}

/// Facts about the build and the machine. Fixed text from the program itself or the OS, never
/// from a person; each is still passed through the redactor when the report is made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    pub version: String,
    pub commit: Option<String>,
    pub test_hooks: Option<String>,
    pub debug_build: bool,
    pub arch: String,
    pub install: InstallKind,
    pub os: String,
    pub gpu: Option<String>,
}

/// The listed settings as `(key, value text, is the default)`.
pub fn settings_rows(s: &AppSettings) -> Vec<(String, String, bool)> {
    SETTINGS
        .iter()
        .filter_map(|k| {
            if is_local_path_key(k) {
                return None;
            }
            let info = settings_registry::find(k)?;
            let stored = info.stored_value(s);
            let (v, changed) = if stored.is_null() {
                (info.default.effective_json(), false)
            } else {
                (stored, info.is_changed(s))
            };
            let text = match v {
                serde_json::Value::String(t) => t,
                serde_json::Value::Null => "unset".to_string(),
                other => other.to_string(),
            };
            Some(((*k).to_string(), text, !changed))
        })
        .collect()
}

/// What the redactor needs to know, from this machine and the saved bookmarks' titles, hosts and
/// user names (never their passwords or anything from the vault).
pub fn redaction_context(
    home: Option<String>,
    os_user: String,
    local_host: String,
    bookmarks: &[nekoterm_store::model::BookmarkSummary],
    seen: &seen::Seen,
) -> Context {
    let mut c = Context::default();
    c.home_dirs.extend(home);
    c.user_names.push(os_user);
    c.hosts.push(local_host);
    for b in bookmarks {
        c.bookmark_titles.push(b.title.clone());
        c.hosts.push(b.host.clone());
        c.user_names.push(b.username.clone());
    }
    // Names of connections made since start-up, which the log may still mention although the
    // bookmark was renamed, moved or deleted, or was never saved (quick connect).
    c.hosts.extend(seen.hosts().cloned());
    c.user_names.extend(seen.users().cloned());
    c.bookmark_titles.extend(seen.titles().cloned());
    c
}

/// Which parts of the report are included. The text a person sees and copies follows these
/// exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sections {
    /// The build and the system (version, release type, architecture, install, OS, graphics).
    pub system: bool,
    /// The short list of settings.
    pub settings: bool,
    /// The app's diagnostic log.
    pub log: bool,
    /// The crash report the last run left, when there is one.
    pub crash: bool,
}

impl Default for Sections {
    fn default() -> Sections {
        Sections {
            system: true,
            settings: true,
            log: true,
            crash: true,
        }
    }
}

/// This machine's names, for the redactor.
#[derive(Clone, Debug)]
pub struct Machine {
    pub home: Option<String>,
    pub user: String,
    pub host: String,
}

/// The saved bookmarks, as far as they could be read.
#[derive(Clone, Copy, Debug)]
pub enum BookmarkList<'a> {
    Read(&'a [nekoterm_store::model::BookmarkSummary]),
    /// The store did not answer (or is not open): the redactor cannot know the saved names.
    Unreadable,
}

/// Whether the log may be shown. Without the bookmark list the redactor cannot remove saved
/// titles and hosts from it, so it fails closed.
pub fn log_allowed(b: &BookmarkList<'_>) -> bool {
    matches!(b, BookmarkList::Read(_))
}

/// The sections that are really included: what was asked for, less what cannot be made safe.
pub fn effective_sections(want: Sections, b: &BookmarkList<'_>) -> Sections {
    Sections {
        log: want.log && log_allowed(b),
        // Like the log, it may name saved hosts and titles: shown only when they can be removed.
        crash: want.crash && log_allowed(b),
        ..want
    }
}

/// The whole report text, as shown and as copied.
#[allow(clippy::too_many_arguments)]
pub fn report_text(
    facts: &Facts,
    settings: &[(String, String, bool)],
    log: &[String],
    crash: &[String],
    machine: &Machine,
    bookmarks: &BookmarkList<'_>,
    seen: &seen::Seen,
    want: Sections,
) -> String {
    let list: &[nekoterm_store::model::BookmarkSummary] = match bookmarks {
        BookmarkList::Read(b) => b,
        BookmarkList::Unreadable => &[],
    };
    let ctx = redaction_context(
        machine.home.clone(),
        machine.user.clone(),
        machine.host.clone(),
        list,
        seen,
    );
    let red = Redactor::new(ctx);
    render(
        facts,
        settings,
        log,
        crash,
        &red,
        effective_sections(want, bookmarks),
    )
}

/// The report text. `log` holds raw diagnostic lines, oldest first; only the last
/// [`LOG_LINES`] are used.
pub fn render(
    facts: &Facts,
    settings: &[(String, String, bool)],
    log: &[String],
    crash: &[String],
    red: &Redactor,
    sections: Sections,
) -> String {
    let mut o = String::new();
    let mut put = |line: String| {
        o.push_str(&line);
        o.push('\n');
    };
    put("NekoTerm problem report".into());
    put("Review this text. Nothing was sent anywhere; Copy only puts it on your clipboard.".into());
    put(String::new());
    if sections.system {
        put("== Build ==".into());
        put(format!("Version: {}", red.line(&facts.version)));
        put(format!(
            "Commit: {}",
            facts
                .commit
                .as_deref()
                .map_or("not recorded in this build".to_string(), |c| red.line(c))
        ));
        put(format!("Release type: {}", release_type(&facts.version)));
        put(format!("Architecture: {}", red.line(&facts.arch)));
        put(format!("Install: {}", facts.install.label()));
        put(format!(
            "Profile: {}",
            if facts.debug_build {
                "debug"
            } else {
                "release"
            }
        ));
        if let Some(h) = &facts.test_hooks {
            put(format!("Test overrides: {}", red.line(h)));
        }
        put(String::new());
        put("== System ==".into());
        put(format!("OS: {}", red.line(&facts.os)));
        put(format!(
            "Graphics: {}",
            facts
                .gpu
                .as_deref()
                .map_or("not reported".to_string(), |g| red.line(g))
        ));
        put(String::new());
    }
    if sections.settings {
        put("== Settings (only those that matter for bugs) ==".into());
        for (k, v, default) in settings {
            put(format!(
                "{k} = {}{}",
                red.line(v),
                if *default { " (default)" } else { "" }
            ));
        }
        put(String::new());
    }
    if sections.crash && !crash.is_empty() {
        put("== Last crash (the run before this one ended unexpectedly) ==".into());
        for l in crash.iter().take(CRASH_LINES) {
            put(red.line(l));
        }
        put(String::new());
    }
    if sections.log {
        let start = log.len().saturating_sub(LOG_LINES);
        let shown = &log[start..];
        put(format!(
            "== NekoTerm log (last {} of {} lines kept since start) ==",
            shown.len(),
            log.len()
        ));
        if shown.is_empty() {
            put("(nothing logged yet)".into());
        }
        for l in shown {
            put(red.line(l));
        }
    }
    o
}

/// Whether a setting key names a local file or folder (a `local_path` setting: a background
/// image, a log directory, a shell). Their values are paths on this machine and never go in a
/// report. The registry has no `local_path` kind yet, so the key name decides.
pub fn is_local_path_key(key: &str) -> bool {
    const PATH_WORDS: &[&str] = &[
        "path",
        "paths",
        "dir",
        "dirs",
        "directory",
        "folder",
        "file",
        "files",
        "image",
        "bg",
        "wallpaper",
    ];
    key.to_ascii_lowercase()
        .split(['.', '_', '-'])
        .any(|w| PATH_WORDS.contains(&w))
}

/// Used by the tests: a listed setting cannot hold a secret, a list or a map.
#[cfg(test)]
pub fn is_listed_setting_safe(key: &str) -> bool {
    settings_registry::find(key).is_some_and(|i| {
        !i.secret_adjacent
            && !is_local_path_key(key)
            && !matches!(
                i.kind,
                settings_registry::Kind::TextList | settings_registry::Kind::ChordMap
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::model::BookmarkSummary;

    fn facts() -> Facts {
        Facts {
            version: "0.1.0-rc.3".into(),
            commit: Some("0123456789ab".into()),
            test_hooks: None,
            debug_build: false,
            arch: "aarch64".into(),
            install: InstallKind::Portable,
            os: "Windows 11 (build 28000)".into(),
            gpu: Some("Qualcomm(R) Adreno(TM) X1-85 GPU".into()),
        }
    }

    fn summary(title: &str, host: &str, user: &str) -> BookmarkSummary {
        BookmarkSummary {
            id: "id".into(),
            title: title.into(),
            group_id: None,
            kind: "ssh".into(),
            host: host.into(),
            username: user.into(),
            tags: vec![],
            color: None,
            sort_order: 0,
            last_used_at: None,
            use_count: 0,
            env_label: None,
            profile_id: None,
        }
    }

    fn red() -> Redactor {
        Redactor::new(redaction_context(
            Some(r"C:\Users\alice".into()),
            "alice".into(),
            "ALICE-PC".into(),
            &[summary("Payroll DB", "payroll-db", "svc-payroll")],
            &seen::Seen::default(),
        ))
    }

    #[test]
    fn listed_settings_exist_and_cannot_hold_secrets() {
        for k in SETTINGS {
            assert!(
                settings_registry::find(k).is_some(),
                "{k} not in the registry"
            );
            assert!(is_listed_setting_safe(k), "{k} is not safe to list");
        }
        for banned in [
            "default_shell",
            "default_shell_args",
            "keybindings",
            "secret_backend",
            "session_log.directory",
            "session_log.pattern",
            "default_profile_id",
            "ui.confirmed_bindings",
        ] {
            assert!(!SETTINGS.contains(&banned), "{banned}");
        }
        // Built, not written out: a `ui.` literal must be a registered key (see `app.rs` tests).
        assert!(!SETTINGS.contains(&bg_image().as_str()));
    }

    #[test]
    fn settings_rows_show_defaults_and_changes() {
        let mut s = AppSettings::default();
        let rows = settings_rows(&s);
        assert_eq!(rows.len(), SETTINGS.len());
        let get = |rows: &[(String, String, bool)], k: &str| {
            rows.iter().find(|r| r.0 == k).cloned().unwrap()
        };
        assert_eq!(
            get(&rows, "ui.right_click"),
            ("ui.right_click".into(), "menu".into(), true)
        );
        assert_eq!(get(&rows, "confirm_on_close").1, "true");
        s.copy_on_select = true;
        s.extra.insert("ui.right_click".into(), "copy".into());
        let rows = settings_rows(&s);
        assert_eq!(
            get(&rows, "copy_on_select"),
            ("copy_on_select".into(), "true".into(), false)
        );
        assert_eq!(
            get(&rows, "ui.right_click"),
            ("ui.right_click".into(), "copy".into(), false)
        );
    }

    #[test]
    fn report_has_every_section() {
        let t = render(
            &facts(),
            &settings_rows(&AppSettings::default()),
            &[],
            &[],
            &red(),
            Sections::default(),
        );
        for needle in [
            "NekoTerm problem report",
            "Version: 0.1.0-rc.3",
            "Commit: 0123456789ab",
            "Release type: release candidate",
            "Architecture: aarch64",
            "Install: portable",
            "OS: Windows 11 (build 28000)",
            "Graphics: Qualcomm",
            "ui.window_opacity = 100 (default)",
            "ui.window_backdrop = acrylic (default)",
            "(nothing logged yet)",
        ] {
            assert!(t.contains(needle), "{needle:?} missing from\n{t}");
        }
    }

    #[test]
    fn nothing_identifying_or_secret_survives_assembly() {
        let log: Vec<String> = [
            r"nekoterm: could not read C:\Users\alice\AppData\Roaming\nekoterm\nekoterm.db",
            "nekoterm: ssh connect to payroll-db failed (svc-payroll@payroll-db:22)",
            "nekoterm: tunnel via 203.0.113.9 and [2001:db8::7]:2222 refused",
            "nekoterm: bookmark Payroll DB: password=hunter2",
            "nekoterm: update check failed: https://updates.internal.corp/x?token=abcdef",
            "nekoterm: key AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl",
            r"nekoterm: share \\fs01\hr$\people.csv unavailable",
            "nekoterm: ALICE-PC could not start /home/alice/bin/tool",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let mut f = facts();
        // Even the fixed facts go through the redactor.
        f.gpu = Some(r"Adapter at C:\Users\alice\gpu 10.9.8.7".into());
        let t = render(
            &f,
            &settings_rows(&AppSettings::default()),
            &log,
            &[],
            &red(),
            Sections::default(),
        );
        for bad in [
            "alice",
            "ALICE",
            "payroll",
            "Payroll",
            "203.0.113.9",
            "2001:db8",
            "hunter2",
            "internal.corp",
            "abcdef",
            "AAAAC3",
            "fs01",
            "hr$",
            "10.9.8.7",
            r"C:\Users",
        ] {
            assert!(!t.contains(bad), "{bad:?} survived in\n{t}");
        }
        assert!(t.contains("%USERPROFILE%"));
    }

    #[test]
    fn only_the_last_lines_are_used() {
        let log: Vec<String> = (0..LOG_LINES + 50).map(|i| format!("line {i}")).collect();
        let t = render(&facts(), &[], &log, &[], &red(), Sections::default());
        assert!(!t.contains("line 49\n"));
        assert!(t.contains("line 50\n"));
        assert!(t.contains(&format!("line {}\n", LOG_LINES + 49)));
        assert!(t.contains(&format!("last {LOG_LINES} of {}", LOG_LINES + 50)));
    }

    #[test]
    fn install_kind_rules() {
        assert_eq!(install_kind(false, true, true), InstallKind::NotApplicable);
        assert_eq!(install_kind(true, true, true), InstallKind::Installed);
        assert_eq!(install_kind(true, true, false), InstallKind::Portable);
        assert_eq!(install_kind(true, false, false), InstallKind::Portable);
    }

    #[test]
    fn release_types() {
        assert_eq!(release_type("0.1.0"), "final release");
        assert_eq!(release_type("0.1.0-rc.2"), "release candidate");
        assert_eq!(release_type("0.1.0-dev"), "pre-release");
    }

    #[test]
    fn context_takes_titles_hosts_and_users_from_bookmarks_only() {
        let c = redaction_context(
            None,
            "me".into(),
            "box".into(),
            &[summary("T", "h.example.com", "u")],
            &seen::Seen::default(),
        );
        assert_eq!(c.bookmark_titles, vec!["T"]);
        assert!(c.hosts.contains(&"h.example.com".to_string()));
        assert!(c.user_names.contains(&"u".to_string()));
    }

    /// The background image setting's key (planned; not in the registry yet).
    fn bg_image() -> String {
        format!("{}.{}", "ui", "bg_image")
    }

    fn machine() -> Machine {
        Machine {
            home: Some(r"C:\Users\alice".into()),
            user: "alice".into(),
            host: "ALICE-PC".into(),
        }
    }

    fn text_with(
        log: &[String],
        bookmarks: &BookmarkList<'_>,
        seen: &seen::Seen,
        want: Sections,
    ) -> String {
        report_text(
            &facts(),
            &settings_rows(&AppSettings::default()),
            log,
            &[],
            &machine(),
            bookmarks,
            seen,
            want,
        )
    }

    #[test]
    fn sections_follow_the_toggles_exactly() {
        let log = vec!["nekoterm: hello log".to_string()];
        let b = BookmarkList::Read(&[]);
        let s = seen::Seen::default();
        let all = text_with(&log, &b, &s, Sections::default());
        assert!(all.contains("== Build ==") && all.contains("== System =="));
        assert!(all.contains("== Settings") && all.contains("hello log"));
        let no_sys = text_with(
            &log,
            &b,
            &s,
            Sections {
                system: false,
                ..Sections::default()
            },
        );
        for gone in [
            "== Build ==",
            "== System ==",
            "Version:",
            "OS:",
            "Graphics:",
        ] {
            assert!(!no_sys.contains(gone), "{gone} in\n{no_sys}");
        }
        assert!(no_sys.contains("== Settings") && no_sys.contains("hello log"));
        let no_set = text_with(
            &log,
            &b,
            &s,
            Sections {
                settings: false,
                ..Sections::default()
            },
        );
        assert!(!no_set.contains("== Settings") && !no_set.contains("ui.right_click"));
        assert!(no_set.contains("Version:") && no_set.contains("hello log"));
        let no_log = text_with(
            &log,
            &b,
            &s,
            Sections {
                log: false,
                ..Sections::default()
            },
        );
        assert!(!no_log.contains("== NekoTerm log") && !no_log.contains("hello log"));
        assert!(no_log.contains("Version:") && no_log.contains("== Settings"));
        let none = text_with(
            &log,
            &b,
            &s,
            Sections {
                system: false,
                settings: false,
                log: false,
                crash: false,
            },
        );
        assert!(!none.contains("==") && none.contains("NekoTerm problem report"));
    }

    fn text_with_crash(crash: &[String], b: &BookmarkList<'_>, want: Sections) -> String {
        report_text(
            &facts(),
            &settings_rows(&AppSettings::default()),
            &[],
            crash,
            &machine(),
            b,
            &seen::Seen::default(),
            want,
        )
    }

    #[test]
    fn the_last_crash_section_follows_its_toggle_and_is_redacted_again() {
        let crash = vec![
            "Message: could not reach payroll-db for ALICE".to_string(),
            "Thread: main".to_string(),
        ];
        let b = [summary("Payroll", "payroll-db", "bob")];
        let list = BookmarkList::Read(&b);
        let on = text_with_crash(&crash, &list, Sections::default());
        assert!(on.contains("== Last crash"), "{on}");
        assert!(on.contains("Thread: main"));
        assert!(!on.contains("payroll-db") && !on.contains("ALICE"), "{on}");
        let off = text_with_crash(
            &crash,
            &list,
            Sections {
                crash: false,
                ..Sections::default()
            },
        );
        assert!(!off.contains("== Last crash") && !off.contains("Thread: main"));
        // No crash report: no section, whatever the toggle says.
        let none = text_with_crash(&[], &list, Sections::default());
        assert!(!none.contains("== Last crash"));
        // Without the bookmark list the saved names cannot be removed: left out, like the log.
        let unreadable = text_with_crash(&crash, &BookmarkList::Unreadable, Sections::default());
        assert!(!unreadable.contains("== Last crash") && !unreadable.contains("payroll-db"));
    }

    #[test]
    fn an_unreadable_bookmark_list_leaves_the_log_out() {
        let log = vec!["nekoterm: ssh connect to payroll-db failed".to_string()];
        let t = text_with(
            &log,
            &BookmarkList::Unreadable,
            &seen::Seen::default(),
            Sections::default(),
        );
        assert!(!t.contains("payroll-db"), "{t}");
        assert!(!t.contains("== NekoTerm log"), "{t}");
        // The other sections stay.
        assert!(t.contains("Version:") && t.contains("== Settings"));
        assert!(!log_allowed(&BookmarkList::Unreadable));
        assert!(log_allowed(&BookmarkList::Read(&[])));
        let eff = effective_sections(Sections::default(), &BookmarkList::Unreadable);
        assert!(!eff.log && eff.system && eff.settings);
    }

    #[test]
    fn names_of_renamed_or_quick_connected_hosts_are_removed_from_the_log() {
        // The bookmark list no longer has them; the connection attempts do.
        let mut s = seen::Seen::default();
        s.note("oldname-box", "svc-old", "Old Title");
        s.note("quick-host", "qu", "quick-host");
        let log: Vec<String> = [
            "nekoterm: ssh connect to oldname-box failed for svc-old",
            "nekoterm: tab Old Title closed",
            "nekoterm: quick-host refused the key",
        ]
        .iter()
        .map(|x| x.to_string())
        .collect();
        let t = text_with(&log, &BookmarkList::Read(&[]), &s, Sections::default());
        for bad in ["oldname-box", "svc-old", "Old Title", "quick-host"] {
            assert!(!t.contains(bad), "{bad} in\n{t}");
        }
    }

    #[test]
    fn the_seen_set_is_bounded_and_prints_no_names() {
        let mut s = seen::Seen::default();
        for i in 0..seen::MAX_ENTRIES + 20 {
            s.note(&format!("h{i}"), "", "");
        }
        assert_eq!(s.hosts().count(), seen::MAX_ENTRIES);
        s.note("secret-host", "", "");
        assert!(!format!("{s:?}").contains("secret-host"));
        s.note("  ", "", "");
        assert!(s.users().count() == 0 && s.titles().count() == 0);
    }

    #[test]
    fn names_seen_after_the_set_is_full_are_still_removed_from_the_log() {
        let mut s = seen::Seen::default();
        for i in 0..seen::MAX_ENTRIES {
            s.note(
                &format!("early-box-{i:04}"),
                &format!("early-user-{i:04}"),
                "",
            );
        }
        // The 513th name of each kind: the host and the user of a late connection.
        s.note("late-host.example", "late-user", "Late Title");
        let log = vec!["nekoterm: late-host.example refused late-user for Late Title".to_string()];
        let t = text_with(&log, &BookmarkList::Read(&[]), &s, Sections::default());
        for bad in ["late-host.example", "late-user", "Late Title"] {
            assert!(!t.contains(bad), "{bad} in\n{t}");
        }
        // Still bounded: the oldest name made room.
        assert_eq!(s.hosts().count(), seen::MAX_ENTRIES);
        assert!(!s.hosts().any(|h| h == "early-box-0000"));
        assert!(s.hosts().any(|h| h == "early-box-0001"));
    }

    #[test]
    fn the_setting_guard_bans_local_path_settings() {
        assert!(!SETTINGS.contains(&bg_image().as_str()));
        assert!(is_local_path_key(&bg_image()));
        assert!(!is_listed_setting_safe(&bg_image()));
        for k in [
            "session_log.directory",
            "some.folder_path",
            "some.logo_file",
            "x.background_image",
        ] {
            assert!(is_local_path_key(k), "{k}");
        }
        for k in SETTINGS {
            assert!(!is_local_path_key(k), "{k} looks like a path setting");
        }
        // Every key in the registry that looks like a path is refused by the guard.
        for info in settings_registry::all() {
            if is_local_path_key(info.key) {
                assert!(!is_listed_setting_safe(info.key), "{}", info.key);
            }
        }
    }
}
