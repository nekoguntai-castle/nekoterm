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

/// Lines that are not comments and hold a string literal.
fn literal_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim_start().starts_with("//") && l.contains('"'))
}

fn hits(pred: impl Fn(&str) -> bool) -> Vec<String> {
    let mut found = Vec::new();
    for (p, text) in sources() {
        for (n, l) in literal_lines(&text) {
            if pred(l) {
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

/// Every "Settings, X", "Settings > X" or "Settings -> X" names a page of the Settings window.
#[test]
fn every_settings_path_in_a_message_names_a_real_page() {
    let pages: Vec<&str> = crate::settings_ui::SECTIONS
        .iter()
        .map(|(_, t)| *t)
        .collect();
    let bad = hits(|l| {
        let mut rest = l;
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
    });
    assert!(
        bad.is_empty(),
        "messages name a Settings page that is not there:\n{}",
        bad.join("\n")
    );
}

/// "profile" means the look presets of Settings > Profiles; the whole data set is the data folder.
#[test]
fn a_profile_in_a_message_is_a_look_preset_not_the_data_folder() {
    let bad = hits(|l| {
        [
            "temporary profile",
            "Temporary profile",
            "belong to this profile",
            "This profile has no",
        ]
        .iter()
        .any(|w| l.contains(w))
    });
    assert!(bad.is_empty(), "say \"data folder\":\n{}", bad.join("\n"));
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
