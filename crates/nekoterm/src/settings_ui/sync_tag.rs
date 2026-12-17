//! The small "Synced" / "This computer only" tag at the end of every Settings row. Whether a
//! setting travels with sync is decided in one place, `nekoterm_store::settings::is_exchanged`
//! (an allow-list: a setting added later stays on this computer until someone decides otherwise);
//! this module only reads it, so the tag cannot disagree with what sync does.

use nekoterm_store::settings::is_exchanged;
use nekoterm_store::settings_registry as registry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncTag {
    /// Sync carries this setting to the other computers.
    Synced,
    /// Sync leaves this setting on this computer.
    ThisComputerOnly,
}

impl SyncTag {
    pub fn label(self) -> &'static str {
        match self {
            SyncTag::Synced => "Synced",
            SyncTag::ThisComputerOnly => "This computer only",
        }
    }
}

/// The tag of the Settings row for `key` (a registry key). A key the registry does not know is
/// not exchanged.
pub fn sync_tag(key: &str) -> SyncTag {
    // A registry key is judged by its stored row; a stored key the registry does not list (the
    // keybindings, the environment labels) by itself.
    let exchanged = match registry::find(key) {
        Some(i) => is_exchanged(i.row),
        None => is_exchanged(key),
    };
    if exchanged {
        SyncTag::Synced
    } else {
        SyncTag::ThisComputerOnly
    }
}

/// The scope a section of rows is said to have, once, in its header: the one most of its rows
/// have (a tie reads Synced). A row that differs says so itself ([`row_tag_shown`]).
pub fn section_scope(keys: &[&str]) -> SyncTag {
    let synced = keys
        .iter()
        .filter(|k| sync_tag(k) == SyncTag::Synced)
        .count();
    if synced * 2 >= keys.len() {
        SyncTag::Synced
    } else {
        SyncTag::ThisComputerOnly
    }
}

/// Does a row carry its own tag? Only when it differs from the section it is in; a row in a
/// section with no stated scope (`None`) always does.
pub fn row_tag_shown(row: SyncTag, section: Option<SyncTag>) -> bool {
    section != Some(row)
}
/// A Settings page (or part of one) whose content is not rows of registry settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncedPage {
    Keybindings,
    EnvLabels,
    /// Saved quick commands, themes and profiles are synced entities (`SyncEntityKind`).
    QuickCommands,
    Themes,
    Profiles,
}

/// The tag for a page header: the settings by the exchange list, the saved entities (which sync
/// carries as groups of their own) always.
pub fn page_tag(page: SyncedPage) -> SyncTag {
    match page {
        SyncedPage::Keybindings => sync_tag("keybindings"),
        SyncedPage::EnvLabels => sync_tag(nekoterm_store::env_label::SETTING_KEY),
        SyncedPage::QuickCommands | SyncedPage::Themes | SyncedPage::Profiles => SyncTag::Synced,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::settings::{EXCHANGE_ONLY_SETTINGS, PORTABLE_SETTINGS};

    #[test]
    fn the_tag_follows_the_function_sync_uses_for_every_row() {
        let mut rows = 0;
        for info in registry::all().iter().filter(|i| i.page.is_some()) {
            rows += 1;
            let want = if is_exchanged(info.row) {
                SyncTag::Synced
            } else {
                SyncTag::ThisComputerOnly
            };
            assert_eq!(sync_tag(info.key), want, "{}", info.key);
            assert!(!sync_tag(info.key).label().is_empty());
        }
        assert!(rows > 20, "the registry lists the Settings rows ({rows})");
    }

    #[test]
    fn every_exchanged_setting_that_has_a_row_reads_synced_and_the_rest_do_not() {
        for key in PORTABLE_SETTINGS.iter().chain(EXCHANGE_ONLY_SETTINGS) {
            if let Some(info) = registry::find(key).filter(|i| i.page.is_some()) {
                assert_eq!(sync_tag(info.key), SyncTag::Synced, "{key}");
            }
        }
        assert_eq!(sync_tag("font_size"), SyncTag::Synced);
        assert_eq!(sync_tag("ui.window_opacity"), SyncTag::ThisComputerOnly);
        assert_eq!(sync_tag("no.such.setting"), SyncTag::ThisComputerOnly);
    }

    #[test]
    fn the_pages_without_registry_rows_say_synced_from_the_same_source() {
        use nekoterm_store::{env_label, settings::is_exchanged};
        assert!(is_exchanged("keybindings") && is_exchanged(env_label::SETTING_KEY));
        for page in [
            SyncedPage::Keybindings,
            SyncedPage::EnvLabels,
            SyncedPage::QuickCommands,
            SyncedPage::Themes,
            SyncedPage::Profiles,
        ] {
            assert_eq!(page_tag(page), SyncTag::Synced, "{page:?}");
        }
        // The key-based answer works for a stored key the registry does not list.
        assert_eq!(sync_tag(env_label::SETTING_KEY), SyncTag::Synced);
        assert_eq!(sync_tag("keybindings"), SyncTag::Synced);
    }

    #[test]
    fn the_registry_portable_flag_agrees_with_the_exchange_list() {
        for info in registry::all() {
            if info.portable {
                assert!(
                    is_exchanged(info.row),
                    "{} is portable but not exchanged",
                    info.key
                );
            }
        }
    }

    #[test]
    fn a_section_says_its_scope_once_and_rows_say_only_when_they_differ() {
        // All the rows share one scope: the header says it, no row repeats it.
        let synced = ["font_size", "scrollback_lines"];
        assert_eq!(section_scope(&synced), SyncTag::Synced);
        assert!(
            synced
                .iter()
                .all(|k| !row_tag_shown(sync_tag(k), Some(section_scope(&synced))))
        );
        let local = ["ui.window_opacity", "default_shell"];
        assert_eq!(section_scope(&local), SyncTag::ThisComputerOnly);
        assert!(
            local
                .iter()
                .all(|k| !row_tag_shown(sync_tag(k), Some(section_scope(&local))))
        );
        // A mixed section takes the scope most rows have; the other row is marked.
        let mixed = ["font_size", "scrollback_lines", "ui.font_ligatures"];
        let scope = section_scope(&mixed);
        assert_eq!(scope, SyncTag::Synced);
        let shown: Vec<&str> = mixed
            .iter()
            .copied()
            .filter(|k| row_tag_shown(sync_tag(k), Some(scope)))
            .collect();
        assert_eq!(shown, ["ui.font_ligatures"]);
        // No stated scope: every row says its own, as before.
        assert!(row_tag_shown(SyncTag::Synced, None));
        assert!(row_tag_shown(SyncTag::ThisComputerOnly, None));
        // Nothing in the section: nothing to compare, and the tie rule reads Synced.
        assert_eq!(section_scope(&[]), SyncTag::Synced);
    }

    #[test]
    fn the_tie_between_two_scopes_reads_synced_and_marks_the_local_row() {
        let two = ["font_size", "ui.window_opacity"];
        let scope = section_scope(&two);
        assert_eq!(scope, SyncTag::Synced);
        assert!(row_tag_shown(sync_tag("ui.window_opacity"), Some(scope)));
        assert!(!row_tag_shown(sync_tag("font_size"), Some(scope)));
    }
}
