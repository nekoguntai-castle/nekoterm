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

use nekoterm_store::settings::AppSettings;
use nekoterm_store::settings_registry;
use redact::{Context, Redactor};

/// How many log lines the report holds.
pub const LOG_LINES: usize = 200;

/// Settings the report lists, by registry key. Only values that cannot hold a secret, a name or a
/// path: switches, numbers and choices (plus the font family, a font name). A test checks each
/// one exists in the registry, is not marked secret-adjacent and is not a list or a map.
pub const SETTINGS: &[&str] = &[
    "ui.window_backdrop",
    "ui.right_click",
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
    c
}

/// The report text. `log` holds raw diagnostic lines, oldest first; only the last
/// [`LOG_LINES`] are used.
pub fn render(
    facts: &Facts,
    settings: &[(String, String, bool)],
    log: &[String],
    red: &Redactor,
) -> String {
    let mut o = String::new();
    let mut put = |line: String| {
        o.push_str(&line);
        o.push('\n');
    };
    put("NekoTerm problem report".into());
    put("Review this text. Nothing was sent anywhere; Copy only puts it on your clipboard.".into());
    put(String::new());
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
    put("== Settings (only those that matter for bugs) ==".into());
    for (k, v, default) in settings {
        put(format!(
            "{k} = {}{}",
            red.line(v),
            if *default { " (default)" } else { "" }
        ));
    }
    put(String::new());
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
    o
}

/// Used by the tests: a listed setting cannot hold a secret, a list or a map.
#[cfg(test)]
pub fn is_listed_setting_safe(key: &str) -> bool {
    settings_registry::find(key).is_some_and(|i| {
        !i.secret_adjacent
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
        }
    }

    fn red() -> Redactor {
        Redactor::new(redaction_context(
            Some(r"C:\Users\alice".into()),
            "alice".into(),
            "ALICE-PC".into(),
            &[summary("Payroll DB", "payroll-db", "svc-payroll")],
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
            &red(),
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
            "ui.window_backdrop = none (default)",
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
        let t = render(&f, &settings_rows(&AppSettings::default()), &log, &red());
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
        let t = render(&facts(), &[], &log, &red());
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
        );
        assert_eq!(c.bookmark_titles, vec!["T"]);
        assert!(c.hosts.contains(&"h.example.com".to_string()));
        assert!(c.user_names.contains(&"u".to_string()));
    }
}
