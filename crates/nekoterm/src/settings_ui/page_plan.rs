//! How a Settings page is cut up: which sections of a page are folded, which rows are
//! "Advanced", and what a key row shows. Pure logic, no drawing: the pages in `settings_ui.rs`
//! ask this module, so what is folded can be tested without a window.
//!
//! Folds remember nothing: the open or closed state lives in the dialog only while it is open
//! and starts again when the page is left.

use crate::actions::{Action, Keymap};
use crate::app::SettingsSection;
use crate::discover::Group;

/// One fold of a Settings page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldId {
    /// An area of the Keybindings page.
    KeyGroup(Group),
    /// The quick commands at the end of the Keybindings page.
    KeyQuick,
    /// The "Advanced" fold at the end of a page.
    Advanced(SettingsSection),
}

/// The folds the user has opened or closed since the page was entered; a fold not listed is
/// in its default state.
#[derive(Clone, Debug, Default)]
pub struct Folds {
    set: Vec<(FoldId, bool)>,
}

impl Folds {
    pub fn is_open(&self, id: FoldId, default_open: bool) -> bool {
        self.set
            .iter()
            .find(|(f, _)| *f == id)
            .map_or(default_open, |(_, open)| *open)
    }

    pub fn set_open(&mut self, id: FoldId, open: bool) {
        match self.set.iter_mut().find(|(f, _)| *f == id) {
            Some(e) => e.1 = open,
            None => self.set.push((id, open)),
        }
    }

    pub fn toggle(&mut self, id: FoldId, default_open: bool) {
        let now = self.is_open(id, default_open);
        self.set_open(id, !now);
    }

    /// Forget everything: every fold is in its default state again.
    pub fn clear(&mut self) {
        self.set.clear();
    }

    /// Open the fold that holds the row `key`, if it is in one (a search hit on it).
    pub fn reveal_row(&mut self, key: &str) {
        if let Some(id) = fold_of_row(key) {
            self.set_open(id, true);
        }
    }
}

// ------------------------------------------------------------------------------ Advanced rows

/// The rows kept under "Advanced" on each page: the ones that are rarely changed. Registry keys
/// (or the stored key of a row that has none). Every row stays reachable: the fold opens when a
/// search finds one of them.
pub const ADVANCED: &[(SettingsSection, &[&str])] = &[
    (
        SettingsSection::Terminal,
        &[
            "ui.inband_transfers",
            "ui.terminal_graphics",
            "ui.triggers",
            "ui.osc52",
            "ui.ssh_resource_bar",
            "ui.tmux_cc_mode",
        ],
    ),
    (
        SettingsSection::Connections,
        &[
            "ui.ssh_connect_timeout_secs",
            "ui.ssh_keepalive_secs",
            "ssh.connection_sharing",
            "history_max_connections",
            "history_max_quick_connect",
            "ui.discovery_aws_profile",
            "ui.discovery_aws_region",
            "ui.prod_shield_custom_rules",
            "ui.prod_shield_broadcast_guard",
        ],
    ),
    (
        SettingsSection::Updates,
        &["reopen_tabs_after_update", "update_channel"],
    ),
];

/// The pages that end with an "Advanced" fold. Security has one too: its lists of trusted
/// hosts are not settings with a key, so they are not in [`ADVANCED`].
pub fn has_advanced(section: SettingsSection) -> bool {
    section == SettingsSection::Secrets || ADVANCED.iter().any(|(s, _)| *s == section)
}

/// The keys under "Advanced" on `section`.
pub fn advanced_keys(section: SettingsSection) -> &'static [&'static str] {
    ADVANCED
        .iter()
        .find(|(s, _)| *s == section)
        .map_or(&[], |(_, k)| *k)
}

pub fn is_advanced(section: SettingsSection, key: &str) -> bool {
    advanced_keys(section).contains(&key)
}

/// The fold a row is in, `None` for a row that is always shown.
pub fn fold_of_row(key: &str) -> Option<FoldId> {
    ADVANCED
        .iter()
        .find(|(_, keys)| keys.contains(&key))
        .map(|(s, _)| FoldId::Advanced(*s))
}

// --------------------------------------------------------------------------------- keybindings

/// One fold of the Keybindings page: an area, the number of rows it shows, and whether it is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeySection {
    pub id: FoldId,
    pub title: &'static str,
    pub count: usize,
    pub open: bool,
}

/// The folds of the Keybindings page, in order: the areas (`groups`: area and row count, empty
/// ones left out), then the quick commands (`quick`: their row count). The first one is open
/// and the others closed until the user opens them; while the filter has text every section
/// that has a match is open, since a closed one would hide what was asked for.
pub fn key_sections(
    groups: &[(Group, usize)],
    quick: usize,
    filtering: bool,
    folds: &Folds,
) -> Vec<KeySection> {
    let mut out: Vec<KeySection> = groups
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(g, n)| KeySection {
            id: FoldId::KeyGroup(*g),
            title: g.title(),
            count: *n,
            open: false,
        })
        .collect();
    if quick > 0 {
        out.push(KeySection {
            id: FoldId::KeyQuick,
            title: "Quick commands",
            count: quick,
            open: false,
        });
    }
    for (i, s) in out.iter_mut().enumerate() {
        s.open = filtering || folds.is_open(s.id, i == 0);
    }
    out
}

/// What the key column of a Keybindings row shows: the chord, and for a chord the action does
/// not have of its own, whose it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownKey {
    pub chord: Option<String>,
    /// "via Close pane": the chord belongs to another action that does this one's work.
    pub via: Option<&'static str>,
}

/// The chord to show for `a`. Close tab has none of its own by design: Ctrl+Shift+W is Close
/// pane, and in a tab with one pane that closes the tab (the pane menu shows the same key
/// under "Close tab"). The page shows that chord with its owner named, not "unbound", so it
/// agrees with the menu and a user looking for the key to close a tab finds it. A chord of its
/// own, when the user gave one, wins.
pub fn shown_key(keymap: &Keymap, a: &Action) -> ShownKey {
    if let Some(chord) = keymap.label(a) {
        return ShownKey {
            chord: Some(chord),
            via: None,
        };
    }
    if *a == Action::CloseTab
        && let Some(chord) = keymap.label(&Action::ClosePane)
    {
        return ShownKey {
            chord: Some(chord),
            via: Some("via Close pane"),
        };
    }
    ShownKey {
        chord: None,
        via: None,
    }
}

/// The text a filter on the Keybindings page matches for the key of `a`, as shown.
pub fn key_search_text(keymap: &Keymap, a: &Action) -> String {
    shown_key(keymap, a).chord.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn default_map() -> Keymap {
        Keymap::from_overrides(&BTreeMap::new())
    }

    fn groups() -> Vec<(Group, usize)> {
        vec![
            (Group::Tabs, 13),
            (Group::Panes, 9),
            (Group::Terminal, 7),
            (Group::Application, 4),
        ]
    }

    #[test]
    fn keybinding_areas_are_folded_except_the_first_with_a_count_each() {
        let s = key_sections(&groups(), 0, false, &Folds::default());
        assert_eq!(s.len(), 4);
        assert_eq!(
            s.iter().map(|s| (s.title, s.count)).collect::<Vec<_>>(),
            [
                ("Tabs", 13),
                ("Panes", 9),
                ("Terminal", 7),
                ("Application", 4)
            ]
        );
        assert_eq!(
            s.iter().map(|s| s.open).collect::<Vec<_>>(),
            [true, false, false, false]
        );
    }

    #[test]
    fn an_empty_area_has_no_fold_and_the_next_one_is_the_first() {
        let g = [(Group::Tabs, 0), (Group::Panes, 3)];
        let s = key_sections(&g, 0, false, &Folds::default());
        assert_eq!(s.len(), 1);
        assert!(s[0].open, "the first shown section is the open one");
    }

    #[test]
    fn quick_commands_come_last_and_closed() {
        let s = key_sections(&groups(), 5, false, &Folds::default());
        let last = s.last().unwrap();
        assert_eq!(
            (last.id, last.count, last.open),
            (FoldId::KeyQuick, 5, false)
        );
        assert!(
            key_sections(&groups(), 0, false, &Folds::default())
                .iter()
                .all(|s| s.id != FoldId::KeyQuick)
        );
    }

    #[test]
    fn the_user_can_open_and_close_any_fold_including_the_first() {
        let mut f = Folds::default();
        f.toggle(FoldId::KeyGroup(Group::Panes), false);
        f.toggle(FoldId::KeyGroup(Group::Tabs), true);
        let s = key_sections(&groups(), 0, false, &f);
        assert_eq!(
            s.iter().map(|s| s.open).collect::<Vec<_>>(),
            [false, true, false, false]
        );
        f.clear();
        let s = key_sections(&groups(), 0, false, &f);
        assert_eq!(
            s.iter().map(|s| s.open).collect::<Vec<_>>(),
            [true, false, false, false],
            "a cleared page starts again"
        );
    }

    #[test]
    fn typing_in_the_filter_opens_every_section_that_matches() {
        let mut f = Folds::default();
        f.set_open(FoldId::KeyGroup(Group::Tabs), false);
        let s = key_sections(&groups()[1..], 2, true, &f);
        assert!(s.iter().all(|s| s.open), "{s:?}");
        // Without a filter the same call keeps them closed again.
        let s = key_sections(&groups()[1..], 2, false, &f);
        assert!(s[0].open && s[1..].iter().all(|s| !s.open));
    }

    #[test]
    fn close_tab_shows_the_chord_of_close_pane_instead_of_unbound() {
        let km = default_map();
        assert_eq!(km.label(&Action::CloseTab), None, "by design");
        let shown = shown_key(&km, &Action::CloseTab);
        assert_eq!(shown.chord, km.label(&Action::ClosePane));
        assert_eq!(shown.chord.as_deref(), Some("Ctrl+Shift+W"));
        assert_eq!(shown.via, Some("via Close pane"));
        // Close pane itself shows its own key, with nothing said about whose it is.
        let own = shown_key(&km, &Action::ClosePane);
        assert_eq!(
            (own.chord.as_deref(), own.via),
            (Some("Ctrl+Shift+W"), None)
        );
    }

    #[test]
    fn a_chord_of_its_own_wins_and_nothing_is_invented_when_close_pane_is_unbound() {
        let mut o = BTreeMap::new();
        o.insert("close_tab".to_string(), "ctrl-alt-w".to_string());
        let km = Keymap::from_overrides(&o);
        let shown = shown_key(&km, &Action::CloseTab);
        assert_eq!(
            (shown.chord.as_deref(), shown.via),
            (Some("Ctrl+Alt+W"), None)
        );

        let mut o = BTreeMap::new();
        o.insert("close_pane".to_string(), String::new());
        let km = Keymap::from_overrides(&o);
        let shown = shown_key(&km, &Action::CloseTab);
        assert_eq!((shown.chord, shown.via), (None, None), "unbound is unbound");
        // An action with no key and no stand-in stays unbound.
        let rename = shown_key(&default_map(), &Action::RenameTab);
        assert_eq!((rename.chord, rename.via), (None, None));
    }

    #[test]
    fn the_filter_finds_close_tab_by_the_key_the_page_shows() {
        let km = default_map();
        assert!(key_search_text(&km, &Action::CloseTab).contains("Ctrl+Shift+W"));
        assert_eq!(key_search_text(&km, &Action::RenameTab), "");
    }

    #[test]
    fn an_advanced_row_belongs_to_the_page_it_is_folded_on() {
        for (section, keys) in ADVANCED {
            for key in *keys {
                if let Some(info) = nekoterm_store::settings_registry::find(key)
                    && let Some(page) = info.page
                {
                    assert_eq!(super::super::search::section_of(page), *section, "{key}");
                }
            }
        }
    }

    #[test]
    fn no_row_is_advanced_twice_and_the_long_pages_have_the_fold() {
        let mut seen = std::collections::HashSet::new();
        for (_, keys) in ADVANCED {
            for k in *keys {
                assert!(seen.insert(*k), "{k} is listed twice");
            }
        }
        for s in [
            SettingsSection::Terminal,
            SettingsSection::Connections,
            SettingsSection::Secrets,
            SettingsSection::Updates,
        ] {
            assert!(has_advanced(s), "{s:?}");
        }
        assert!(!has_advanced(SettingsSection::Keybindings));
        assert!(!has_advanced(SettingsSection::Shell));
    }

    #[test]
    fn rarely_changed_rows_are_advanced_and_everyday_ones_are_not() {
        let t = SettingsSection::Terminal;
        for k in ["ui.osc52", "ui.tmux_cc_mode", "ui.inband_transfers"] {
            assert!(is_advanced(t, k), "{k}");
        }
        for k in [
            "scrollback_lines",
            "copy_on_select",
            "ui.bell",
            "ui.right_click",
        ] {
            assert!(!is_advanced(t, k), "{k}");
        }
        // The Prod Shield switches stay in view next to the labels; the rules fold away.
        let c = SettingsSection::Connections;
        assert!(!is_advanced(c, "ui.prod_shield_firewall"));
        assert!(!is_advanced(c, "ui.prod_shield_sftp_lock"));
        assert!(is_advanced(c, "ui.prod_shield_custom_rules"));
        // A row is advanced on its own page only.
        assert!(!is_advanced(SettingsSection::Window, "ui.osc52"));
    }

    #[test]
    fn a_search_hit_on_an_advanced_row_opens_its_fold() {
        let mut f = Folds::default();
        let id = FoldId::Advanced(SettingsSection::Terminal);
        assert!(!f.is_open(id, false));
        f.reveal_row("scrollback_lines");
        assert!(!f.is_open(id, false), "an everyday row opens nothing");
        f.reveal_row("ui.osc52");
        assert!(f.is_open(id, false));
        assert_eq!(
            fold_of_row("update_channel"),
            Some(FoldId::Advanced(SettingsSection::Updates))
        );
        f.clear();
        assert!(!f.is_open(id, false), "folds remember nothing");
    }
}
