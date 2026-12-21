//! What the Updates page of Settings says about the automatic check and a skipped version: pure
//! decisions over plain values, so the text can be tested without gpui. The controller
//! (`UpdateController`) supplies the values; the page only draws what is here.

use nekoterm_core::update::Version;

/// Why automatic checks are not running (all that apply; empty means they run).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffReason {
    /// "Check for updates automatically" is off.
    Setting,
    /// `NEKOTERM_DATA_DIR` is set: a test or throwaway data folder never checks on its own.
    DataDir,
    /// A temporary session: nothing is saved, so nothing checks.
    Temporary,
}

/// The reasons the automatic check is off, in the order the page says them. `env_blocks` is the
/// data-folder rule (`NEKOTERM_DATA_DIR` set and no test server asked for); a build with updating
/// switched off is handled by the page before this.
pub fn checks_off(auto_setting: bool, env_blocks: bool, temporary: bool) -> Vec<OffReason> {
    let mut v = Vec::new();
    if !auto_setting {
        v.push(OffReason::Setting);
    }
    if env_blocks {
        v.push(OffReason::DataDir);
    }
    if temporary {
        v.push(OffReason::Temporary);
    }
    v
}

impl OffReason {
    fn text(self) -> &'static str {
        match self {
            OffReason::Setting => "\"Check for updates automatically\" is turned off",
            OffReason::DataDir => {
                "NEKOTERM_DATA_DIR is set (a test or throwaway data folder does not check on its own)"
            }
            OffReason::Temporary => "this is a temporary session",
        }
    }
}

/// The line under the Updates row. `None` when the automatic check runs (the row says when it
/// last did).
pub fn checks_text(reasons: &[OffReason]) -> Option<String> {
    if reasons.is_empty() {
        return None;
    }
    let why: Vec<&str> = reasons.iter().map(|r| r.text()).collect();
    Some(format!(
        "Automatic checks are off: {}. \"Check now\" still works.",
        why.join("; ")
    ))
}

/// The skipped-version row: what it says, `None` when no version is skipped (no row).
pub fn skipped_text(skipped: Option<Version>) -> Option<String> {
    skipped.map(|v| {
        format!("Version {v} is skipped: the automatic check does not announce it. Reset to be told about it again.")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_that_run_say_nothing() {
        assert_eq!(checks_off(true, false, false), vec![]);
        assert_eq!(checks_text(&[]), None);
    }

    #[test]
    fn the_setting_being_off_is_said_with_its_name() {
        let r = checks_off(false, false, false);
        assert_eq!(r, vec![OffReason::Setting]);
        let t = checks_text(&r).unwrap();
        assert!(t.contains("Automatic checks are off"));
        assert!(t.contains("Check for updates automatically"));
        assert!(t.contains("Check now"));
    }

    #[test]
    fn the_data_dir_is_named_as_the_reason_even_with_the_setting_on() {
        let r = checks_off(true, true, false);
        assert_eq!(r, vec![OffReason::DataDir]);
        let t = checks_text(&r).unwrap();
        assert!(t.contains("NEKOTERM_DATA_DIR"), "{t}");
        assert!(!t.contains("turned off"), "the setting is on: {t}");
    }

    #[test]
    fn every_reason_that_applies_is_said() {
        let r = checks_off(false, true, true);
        assert_eq!(
            r,
            vec![OffReason::Setting, OffReason::DataDir, OffReason::Temporary]
        );
        let t = checks_text(&r).unwrap();
        assert!(
            t.contains("turned off") && t.contains("NEKOTERM_DATA_DIR") && t.contains("temporary")
        );
    }

    #[test]
    fn a_skipped_version_is_named_and_none_means_no_row() {
        assert_eq!(skipped_text(None), None);
        let t = skipped_text(Some(Version::new(0, 2, 0))).unwrap();
        assert!(t.contains("0.2.0") && t.contains("Reset"));
    }
}
