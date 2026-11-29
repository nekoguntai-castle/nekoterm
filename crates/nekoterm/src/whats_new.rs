//! The "What's new" tab that opens by itself after the app was updated.
//!
//! The notes are part of the program: `CHANGES.md` at the repository root is compiled in, one
//! section per version, and the tab shows the section of the version that is running. The
//! decision to open it is made from one stored value, `last_run_version`, so it does not depend
//! on how the update was installed (from inside the app, by hand, by a package manager) and needs
//! no network. Everything that decides is a pure function here; the window only calls it.

use nekoterm_core::update::Version;

/// The notes of every version, compiled in.
pub const CHANGES: &str = include_str!("../../../CHANGES.md");

/// The notes the tab shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhatsNew {
    pub version: String,
    pub notes: String,
}

/// Open the tab at this start? `last` is the stored `last_run_version`, `running` this build's
/// version, `profile_existed` whether the profile had settings or bookmarks before this start.
///
/// - No stored version and a profile that existed: an update from a build that did not store it
///   (rc.2 and older). Show.
/// - No stored version and no profile: a fresh install. Show nothing (a welcome tab is a separate
///   feature).
/// - A stored version older than the running one (release candidates order before the final
///   release, `rc.2` before `rc.3`): show. The same or a newer one (a downgrade): do not.
/// - A stored value that does not parse counts as missing; a running version that does not parse
///   (a development build) never shows it.
pub fn should_show(last: Option<&str>, running: &str, profile_existed: bool) -> bool {
    let Some(running) = Version::parse(running) else {
        return false;
    };
    match last.and_then(Version::parse) {
        Some(last) => last < running,
        None => profile_existed,
    }
}

/// The version to write as `last_run_version` at this start: the running one, unless it is
/// already stored or is not a release version (a development build stores nothing).
pub fn version_to_store(last: Option<&str>, running: &str) -> Option<String> {
    let v = Version::parse(running)?;
    (last.and_then(Version::parse) != Some(v)).then(|| running.to_string())
}

/// The section of `changes` for `version`: the lines under the heading `## <version>`, up to the
/// next `## ` heading, trimmed. None when there is no such section or it is empty.
pub fn section_for(changes: &str, version: &str) -> Option<String> {
    let mut body: Vec<&str> = Vec::new();
    let mut inside = false;
    for line in changes.lines() {
        if let Some(h) = line.strip_prefix("## ") {
            if inside {
                break;
            }
            inside = h.trim() == version;
            continue;
        }
        if inside {
            body.push(line.trim_end());
        }
    }
    let text = body.join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The tab to open at this start, if any.
pub fn for_start(last: Option<&str>, running: &str, profile_existed: bool) -> Option<WhatsNew> {
    if !should_show(last, running, profile_existed) {
        return None;
    }
    let notes = section_for(CHANGES, running)?;
    Some(WhatsNew {
        version: running.to_string(),
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_install_shows_nothing() {
        assert!(!should_show(None, "0.1.0-rc.3", false));
    }

    #[test]
    fn an_existing_profile_without_a_stored_version_shows_it() {
        assert!(should_show(None, "0.1.0-rc.3", true));
        // A value nobody wrote counts as missing.
        assert!(should_show(Some("garbage"), "0.1.0-rc.3", true));
        assert!(!should_show(Some("garbage"), "0.1.0-rc.3", false));
        assert!(!should_show(Some(""), "0.1.0-rc.3", false));
    }

    #[test]
    fn an_older_stored_version_shows_it_with_release_candidates_ordered() {
        assert!(should_show(Some("0.1.0-rc.2"), "0.1.0-rc.3", false));
        assert!(should_show(Some("0.1.0-rc.3"), "0.1.0", false));
        assert!(should_show(Some("0.1.0"), "0.1.1-rc.1", true));
        assert!(should_show(Some("0.0.9"), "0.1.0-rc.1", false));
        assert!(
            should_show(Some("0.1.0-rc.9"), "0.1.0-rc.10", false),
            "numeric, not text"
        );
    }

    #[test]
    fn the_same_or_a_newer_stored_version_shows_nothing() {
        assert!(!should_show(Some("0.1.0-rc.3"), "0.1.0-rc.3", true));
        assert!(!should_show(Some("0.1.0"), "0.1.0-rc.3", true), "downgrade");
        assert!(!should_show(Some("0.2.0"), "0.1.0", true));
    }

    #[test]
    fn a_development_build_never_shows_it() {
        assert!(!should_show(None, "dev", true));
        assert!(!should_show(Some("0.1.0"), "nightly", true));
    }

    #[test]
    fn the_running_version_is_stored_once() {
        assert_eq!(
            version_to_store(None, "0.1.0-rc.3").as_deref(),
            Some("0.1.0-rc.3")
        );
        assert_eq!(
            version_to_store(Some("0.1.0-rc.2"), "0.1.0-rc.3").as_deref(),
            Some("0.1.0-rc.3")
        );
        assert_eq!(
            version_to_store(Some("0.1.0-rc.3"), "0.1.0-rc.3"),
            None,
            "no write at every start"
        );
        // A downgrade is remembered too, so the next upgrade shows the notes again.
        assert_eq!(
            version_to_store(Some("0.2.0"), "0.1.0").as_deref(),
            Some("0.1.0")
        );
        assert_eq!(version_to_store(None, "dev"), None);
    }
    #[test]
    fn a_section_runs_to_the_next_heading() {
        let c = "# Changes\n\nintro\n\n## 0.1.0-rc.3\n\nThree.\n- a\n- b\n\n## 0.1.0-rc.2\nTwo.\n";
        assert_eq!(
            section_for(c, "0.1.0-rc.3").as_deref(),
            Some("Three.\n- a\n- b")
        );
        assert_eq!(section_for(c, "0.1.0-rc.2").as_deref(), Some("Two."));
        assert_eq!(section_for(c, "0.1.0"), None);
        assert_eq!(
            section_for("## 1.0.0\n\n\n## 0.9.0\nx", "1.0.0"),
            None,
            "empty"
        );
        // A version that is only the start of another heading does not match.
        assert_eq!(section_for("## 0.1.0-rc.31\nx", "0.1.0-rc.3"), None);
    }

    #[test]
    fn the_compiled_in_notes_are_not_behind_the_version_that_is_running() {
        // The first section is the newest. The version is bumped in the release change, so the
        // notes may be a step ahead of the build, never behind it: a release without notes would
        // open nothing.
        let first = CHANGES
            .lines()
            .find_map(|l| l.strip_prefix("## "))
            .map(str::trim)
            .expect("CHANGES.md has a version section");
        let newest = Version::parse(first).expect("the first heading is a version");
        let running = Version::parse(env!("CARGO_PKG_VERSION")).expect("a release version");
        assert!(newest >= running, "CHANGES.md stops at {first}");
        assert!(section_for(CHANGES, first).is_some(), "{first} has no text");
        let v = env!("CARGO_PKG_VERSION");
        if first == v {
            assert!(for_start(Some("0.0.1"), v, true).is_some());
            assert_eq!(for_start(Some(v), v, true), None);
        }
    }
}
