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
}
