//! Guards over the words in user-visible strings (scrub 3, stream 8). They read the source files,
//! cut each at its test module, and look at the string literals' text, so a message that names a
//! Settings page that does not exist, or says "private session", fails here and not on a screen.

use std::path::{Path, PathBuf};

fn sources() -> Vec<(PathBuf, String)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs")
                && p.file_name().is_some_and(|n| n != "words_guard.rs")
                && let Ok(text) = std::fs::read_to_string(&p)
            {
                out.push((p, without_test_modules(&text)));
            }
        }
    }
    let mut out = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
    out
}

/// Lines that are not comments and hold a string literal. A string continued with a trailing
/// backslash (`"Open Settings > \` then `Security"` on the next line) is joined into one logical
/// line, numbered by its first line, so a path split across lines is still seen whole.
fn literal_lines(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut lines = text.lines().enumerate();
    while let Some((n, l)) = lines.next() {
        if l.trim_start().starts_with("//") {
            continue;
        }
        let mut joined = l.to_string();
        while joined.trim_end().ends_with('\\') && joined.contains('"') {
            let Some((_, next)) = lines.next() else { break };
            let cut = joined.trim_end().len() - 1;
            joined.truncate(cut);
            joined.push_str(next.trim_start());
        }
        if joined.contains('"') {
            out.push((n, joined));
        }
    }
    out
}

fn hits(pred: impl Fn(&str) -> bool) -> Vec<String> {
    let mut found = Vec::new();
    for (p, text) in sources() {
        for (n, l) in literal_lines(&text) {
            if pred(&l) {
                found.push(format!(
                    "{}:{}: {}",
                    p.file_name().and_then(|f| f.to_str()).unwrap_or("?"),
                    n + 1,
                    l.trim()
                ));
            }
        }
    }
    found
}

/// Does this logical line name a Settings page that is not there? "Settings, X", "Settings > X"
/// and "Settings -> X" must continue with the title of a page of the Settings window.
fn bad_settings_path(line: &str, pages: &[&str]) -> bool {
    let mut rest = line;
    while let Some(i) = rest.find("Settings") {
        rest = &rest[i + "Settings".len()..];
        for sep in [", ", " > ", " -> "] {
            if let Some(after) = rest.strip_prefix(sep)
                && after.chars().next().is_some_and(|c| c.is_uppercase())
                && !pages.iter().any(|p| after.starts_with(p))
            {
                return true;
            }
        }
    }
    false
}

fn settings_pages() -> Vec<&'static str> {
    crate::settings_ui::SECTIONS
        .iter()
        .map(|(_, t)| *t)
        .collect()
}

/// Every "Settings, X", "Settings > X" or "Settings -> X" names a page of the Settings window.
#[test]
fn every_settings_path_in_a_message_names_a_real_page() {
    let pages = settings_pages();
    let bad = hits(|l| bad_settings_path(l, &pages));
    assert!(
        bad.is_empty(),
        "messages name a Settings page that is not there:\n{}",
        bad.join("\n")
    );
    // Not vacuous: the scan does see the pointers that exist.
    assert!(
        hits(|l| l.contains("Settings > ") || l.contains("Settings, ")).len() >= 3,
        "the scan found no Settings path at all"
    );
}

/// The scan itself: it flags a made-up page, a path whose page name sits on the next line of a
/// continued string, and accepts every real page.
#[test]
fn the_settings_path_scan_sees_wrong_and_split_paths() {
    let pages = settings_pages();
    assert!(bad_settings_path(
        "\"Change it in Settings, General.\"",
        &pages
    ));
    assert!(bad_settings_path("\"See Settings > Secrets\"", &pages));
    assert!(bad_settings_path("\"See Settings -> Look\"", &pages));
    let split = "let m = \"Change it in Settings > \\\n        Secrets.\";";
    let joined = literal_lines(split);
    assert_eq!(joined.len(), 1, "{joined:?}");
    assert!(bad_settings_path(&joined[0].1, &pages), "{joined:?}");
    for (_, t) in crate::settings_ui::SECTIONS {
        assert!(!bad_settings_path(&format!("\"Settings > {t}\""), &pages));
    }
    // A placeholder is not a page name; lower case text after the word is prose.
    assert!(!bad_settings_path("\"Settings > {page}\"", &pages));
    assert!(!bad_settings_path("\"edit it in Settings\"", &pages));
}

/// The first problem in the "Menu > A > B" pointers of a line: the first part must be a row of the
/// top list of the app menu, the second a row of the list that row opens. Labels are compared
/// with the trailing "..." left out, so prose may end the path with a full stop.
fn bad_menu_path(line: &str) -> Option<String> {
    use crate::entry_menus::AppMenuPage;
    fn plain(label: &str) -> &str {
        label.trim_end_matches("...")
    }
    let mut rest = line;
    while let Some(i) = rest.find("Menu > ") {
        rest = &rest[i + "Menu > ".len()..];
        let top = AppMenuPage::Top
            .entries()
            .iter()
            .filter(|e| rest.starts_with(plain(e.label())))
            .max_by_key(|e| e.label().len());
        let Some(top) = top else {
            let word: String = rest.chars().take(30).collect();
            return Some(format!("\"Menu > {word}\" is not a row of the menu"));
        };
        let mut after = &rest[plain(top.label()).len()..];
        after = after.strip_prefix("...").unwrap_or(after);
        if let Some(sub) = after.strip_prefix(" > ") {
            let Some(page) = top.opens() else {
                return Some(format!("\"{}\" opens no list", top.label()));
            };
            if !page
                .entries()
                .iter()
                .any(|e| sub.starts_with(plain(e.label())))
            {
                let word: String = sub.chars().take(30).collect();
                return Some(format!("\"{}\" has no row \"{word}\"", top.label()));
            }
        }
    }
    None
}

/// Every "Menu > A > B" pointer in a message names rows that the app menu has.
#[test]
fn every_menu_pointer_in_a_message_names_real_menu_rows() {
    let bad = hits(|l| bad_menu_path(l).is_some());
    assert!(
        bad.is_empty(),
        "messages point at a menu row that is not there:\n{}",
        bad.join("\n")
    );
    assert!(
        hits(|l| l.contains("Menu > ")).len() >= 3,
        "the scan found no Menu pointer at all"
    );
}

#[test]
fn the_menu_pointer_scan_sees_wrong_rows() {
    let ok = "\"Open Menu > Passwords, keys and hosts > Saved passwords... and press Try again.\"";
    assert_eq!(bad_menu_path(ok), None);
    assert_eq!(bad_menu_path("\"See Menu > Import / export.\""), None);
    assert!(bad_menu_path("\"See Menu > Secrets > Saved passwords\"").is_some());
    assert!(bad_menu_path("\"See Menu > Passwords, keys and hosts > Vault\"").is_some());
    assert!(bad_menu_path("\"See Menu > Sync now... > Apply\"").is_some());
    let split = "let m = \"Open Menu > Passwords, keys and hosts > \\\n    Old name...\";";
    let joined = literal_lines(split);
    assert!(bad_menu_path(&joined[0].1).is_some(), "{joined:?}");
}

/// "profile" means the look presets of Settings > Profiles; the whole data set is the data folder.
#[test]
fn a_profile_in_a_message_is_a_look_preset_not_the_data_folder() {
    let bad = hits(|l| {
        [
            "temporary profile",
            "throwaway profile",
            "Temporary profile",
            "belong to this profile",
            "This profile has no",
        ]
        .iter()
        .any(|w| l.contains(w))
    });
    assert!(bad.is_empty(), "say \"data folder\":\n{}", bad.join("\n"));
}

/// Where a user-visible string may say "profile" (any case): `(file under src/, text the line must
/// contain or "" for any line of the file, exact number of lines, why)`. A line goes to the first
/// entry of its file whose text it contains. Every use is the look preset (Settings > Profiles), or
/// a different thing named by someone else (AWS, PowerShell), or the report folder / the
/// single-instance message the owner decision D13 left alone. A line no entry takes fails: if the
/// new text means the whole data set, say "data folder"; if it is a real preset, add it. The counts
/// are exact, so a removed use must be removed here too.
const PROFILE_USES: &[(&str, &str, usize, &str)] = &[
    (
        "bg_effect.rs",
        "",
        1,
        "a tab's look layer is named after its preset",
    ),
    (
        "edit_merge.rs",
        "",
        1,
        "the editor's Profile field name in a merge list",
    ),
    (
        "editor/inherit.rs",
        "",
        3,
        "'inherited from profile' in the editor: the preset a bookmark uses",
    ),
    (
        "editor/mod.rs",
        "",
        4,
        "the editor's Profile field and its not-found text: the preset",
    ),
    (
        "entry_menus.rs",
        "",
        1,
        "the menu row that opens Settings > Profiles",
    ),
    (
        "host_discovery_ui.rs",
        "",
        3,
        "the AWS credentials profile (a different thing, named by AWS)",
    ),
    ("i18n.rs", "", 1, "the Japanese label of the Profiles page"),
    (
        "import_export.rs",
        "",
        2,
        "the count of look presets in an import summary",
    ),
    (
        "lib.rs",
        "",
        1,
        "single-instance message; owner decision D13 left the --profile / instance wording as it is",
    ),
    (
        "pane_origin.rs",
        "",
        2,
        "the AWS credentials profile (a different thing, named by AWS)",
    ),
    (
        "profile_events.rs",
        "",
        1,
        "log line about reading the presets list",
    ),
    (
        "report_ui.rs",
        "",
        1,
        "report text: the profile folder is removed from reports (the report folder)",
    ),
    (
        "root.rs",
        "",
        1,
        "the Settings page title Profiles in a layout table",
    ),
    (
        "root/ui_map.rs",
        "",
        1,
        "the Profiles page row name in the ways-in dump",
    ),
    (
        "root/ui_map/needles.rs",
        "",
        1,
        "a source needle (code text, not shown)",
    ),
    (
        "settings_ui.rs",
        "SettingsSection::Profiles",
        1,
        "the Profiles page title",
    ),
    (
        "settings_ui.rs",
        "AWS profile",
        2,
        "the AWS credentials profile (a different thing, named by AWS)",
    ),
    (
        "settings_ui.rs",
        "AWS settings files",
        1,
        "the AWS credentials profile (a different thing, named by AWS)",
    ),
    (
        "settings_ui.rs",
        "A profile or bookmark can use its own",
        1,
        "the font setting: a preset can set its own font",
    ),
    (
        "settings_ui.rs",
        "the default profile sets its own value",
        1,
        "the copy-on-select note: the default preset",
    ),
    (
        "settings_ui/background.rs",
        "",
        1,
        "a picture can be used by a preset",
    ),
    (
        "settings_ui/env_labels.rs",
        "",
        4,
        "a label can be set on a bookmark, a group or a preset",
    ),
    (
        "settings_ui/overflow_report.rs",
        "",
        1,
        "the Profiles page title in the overflow report",
    ),
    (
        "settings_ui/pickers.rs",
        "",
        1,
        "parses the picker's 'profile NAME' value (code text, not shown)",
    ),
    (
        "settings_ui/profiles.rs",
        "",
        25,
        "the Settings > Profiles page itself: every line names the look presets",
    ),
    (
        "settings_ui/search.rs",
        "",
        9,
        "search entries of the Profiles page: every line names the look presets",
    ),
    (
        "settings_ui/ui_map.rs",
        "aws_profile_select",
        1,
        "the AWS profile select in the Settings dump",
    ),
    (
        "settings_ui/ui_map.rs",
        "",
        5,
        "the Profiles page rows in the Settings dump",
    ),
    (
        "shell_picker.rs",
        "",
        1,
        "internal panic text about a shell definition (not shown)",
    ),
    (
        "shell_ui.rs",
        "",
        2,
        "the PowerShell $PROFILE start file (a different thing, named by PowerShell)",
    ),
    ("sync_ui.rs", "", 1, "sync carries the look presets"),
];

/// Does a string literal on this line say "profile" as words a person reads? Identifiers and keys
/// (`"profile-size"`, `"profiles.default"`: lower case, no space) are not text.
fn says_profile(line: &str) -> bool {
    line.split('"').skip(1).step_by(2).any(|lit| {
        lit.to_lowercase().contains("profile")
            && (lit.contains(' ') || lit.starts_with(|c: char| c.is_uppercase()))
    })
}

/// The lines of user-visible strings that say "profile", per file (outside test modules).
fn profile_lines() -> std::collections::BTreeMap<String, Vec<String>> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for (p, text) in sources() {
        let rel = p
            .strip_prefix(&src)
            .unwrap_or(&p)
            .to_string_lossy()
            .replace('\\', "/");
        for (n, l) in literal_lines(&text) {
            if says_profile(&l) {
                out.entry(rel.clone())
                    .or_default()
                    .push(format!("{rel}:{}: {}", n + 1, l.trim()));
            }
        }
    }
    out
}

/// "profile" in a message is on the explicit list above, line by line, with an exact count each.
#[test]
fn the_word_profile_appears_only_where_the_list_says() {
    let found = profile_lines();
    let mut problems = Vec::new();
    let mut taken = vec![0usize; PROFILE_USES.len()];
    for (file, lines) in &found {
        for line in lines {
            let slot = PROFILE_USES
                .iter()
                .position(|(f, needle, _, _)| f == file && line.contains(needle));
            match slot {
                Some(i) => taken[i] += 1,
                None => problems.push(format!(
                    "not in PROFILE_USES (use \"data folder\" if it means the whole data set): {line}"
                )),
            }
        }
    }
    for (i, (file, needle, count, reason)) in PROFILE_USES.iter().enumerate() {
        if reason.trim().len() < 12 || *count == 0 {
            problems.push(format!(
                "{file} {needle:?}: give a reason and a count above 0"
            ));
        } else if taken[i] != *count {
            problems.push(format!(
                "{file} {needle:?}: {} lines say \"profile\", the list says {count}. If lines were \
                 removed, lower the count in PROFILE_USES (remove the entry at 0); if lines were \
                 added, check each means a look preset, then raise it.",
                taken[i]
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// One name for the do-not-save mode, one for a fresh connection, one for a group.
#[test]
fn one_word_for_private_separate_and_group() {
    let bad = hits(|l| {
        [
            "Private session",
            "private session",
            "private connection",
            "independent SSH",
            "bookmark, folder",
            "bookmarks, folders",
        ]
        .iter()
        .any(|w| l.contains(w))
    });
    assert!(
        bad.is_empty(),
        "use Private tab / separate connection / group:\n{}",
        bad.join("\n")
    );
}

/// The log mark is LOG; REC would read as the asciicast recording.
#[test]
fn the_logging_mark_does_not_say_rec() {
    let bad = hits(|l| l.contains("REC\"") || l.contains(" REC\""));
    assert!(
        bad.is_empty(),
        "logging is not recording:\n{}",
        bad.join("\n")
    );
}

/// The keychain failure is told once, in one short line; the how-to is one place.
#[test]
fn a_keychain_failure_toast_is_one_short_line() {
    use nekoterm_store::Error as E;
    for e in [
        E::KeychainNotAnswering,
        E::KeychainNotRunning,
        E::KeychainCancelled,
        E::KeychainStillWaiting,
        E::KeychainUnavailable("no bus".into()),
    ] {
        let brief = crate::app::keychain_brief(&e).expect("brief line");
        assert!(brief.chars().count() <= 70, "{brief}");
        assert!(
            !brief.contains("Settings") && !brief.contains("Menu"),
            "{brief}"
        );
        let (toast, out) = crate::app::save_failure_text(&e);
        assert!(toast.chars().count() <= 90, "{toast}");
        assert!(out, "the offer is withdrawn when the keychain is out");
        // The prompt line does not start with the toast's words.
        let line = crate::lasting_status::keychain_prompt_line(Some(brief)).unwrap();
        assert!(!line.starts_with("Could not save"));
        assert!(line.contains("Menu > Passwords, keys and hosts > Saved passwords"));
    }
    let (t, out) = crate::app::save_failure_text(&E::VaultLocked);
    assert!(!out && t.starts_with("Could not save the password: "));
}

#[test]
fn the_keychain_wait_bar_is_one_short_line() {
    let t = crate::lasting_status::KEYCHAIN_WAIT_LINE;
    assert!(t.chars().count() <= 70 && !t.contains('\n'), "{t}");
}

#[test]
fn import_export_has_a_visible_menu_entry() {
    use crate::entry_menus::{AppMenu, AppMenuPage};
    assert!(AppMenuPage::Top.entries().contains(&AppMenu::ImportExport));
    assert!(AppMenuPage::Top.entries().len() <= 12);
    assert_eq!(AppMenu::ImportExport.label(), "Import / export...");
}

/// The file without its `#[cfg(test)] mod ... { ... }` blocks (tests may quote wrong words on
/// purpose). A block ends at the first line that is just `}` at the indent of its attribute.
fn without_test_modules(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        let t = l.trim_start();
        let is_test_mod = t == "#[cfg(test)]"
            && lines.get(i + 1).is_some_and(|n| {
                n.trim_start().starts_with("mod ") || n.trim_start().starts_with("pub mod ")
            });
        if is_test_mod {
            let indent = &l[..l.len() - t.len()];
            let close = format!("{indent}}}");
            i += 2;
            while i < lines.len() && lines[i] != close {
                i += 1;
            }
            i += 1;
            continue;
        }
        out.push_str(l);
        out.push('\n');
        i += 1;
    }
    out
}

fn has_word(line: &str, word: &str) -> bool {
    line.match_indices(word).any(|(i, _)| {
        let before = line[..i].chars().next_back();
        let after = line[i + word.len()..].chars().next();
        !before.is_some_and(|c| c.is_alphanumeric()) && !after.is_some_and(|c| c.is_alphanumeric())
    })
}

/// Taking an entry out of a trust list (known hosts, pinned certificates, X11 and agent
/// forwarding hosts) is "Remove", in labels and in messages. "Forget" stays only for the queued
/// keychain copies ("Retry and Forget", "Forget these"), a different action.
#[test]
fn trust_lists_say_remove_not_forget_or_revoke() {
    let bad = hits(|l| {
        (has_word(l, "Forget") || has_word(l, "Revoke"))
            && !l.contains("Retry and Forget")
            && !l.contains("Forget these")
    });
    assert!(bad.is_empty(), "use Remove:\n{}", bad.join("\n"));
}

#[test]
fn the_keychain_prompt_line_is_short() {
    for e in [
        nekoterm_store::Error::KeychainNotAnswering,
        nekoterm_store::Error::KeychainNotRunning,
        nekoterm_store::Error::KeychainCancelled,
        nekoterm_store::Error::KeychainStillWaiting,
        nekoterm_store::Error::KeychainUnavailable("x".into()),
    ] {
        let brief = crate::app::keychain_brief(&e).unwrap();
        let line = crate::lasting_status::keychain_prompt_line(Some(brief)).unwrap();
        assert!(line.chars().count() <= 155, "{line}");
    }
}
