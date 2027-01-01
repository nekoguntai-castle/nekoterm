//! The two small menus that give features a visible way in: the side toolbar's "..." (the grip)
//! and the tab bar's Split button. Only the entries are here (pure, unit tested); the window
//! side opens them (`root/left.rs`, `root.rs`).

use crate::actions::{Action, Keymap};
use crate::ui::tiles::SplitDirection;

/// The tooltip of the side toolbar's More button.
pub const MORE_TIP: &str = "More: AI assistant, Widgets, Fleet diff, Multi-host runner, Flight recorder. Drag to move the toolbar.";

/// What the side toolbar's "..." menu offers, top to bottom: the features that had no
/// button (the AI assistant, the Widgets drawer, Fleet Diff) and where the toolbar goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailMore {
    Ai,
    Widgets,
    FleetDiff,
    MultiHostRunner,
    FlightRecorder,
    MoveToolbar,
}

impl RailMore {
    pub const ALL: [RailMore; 6] = [
        RailMore::Ai,
        RailMore::Widgets,
        RailMore::FleetDiff,
        RailMore::MultiHostRunner,
        RailMore::FlightRecorder,
        RailMore::MoveToolbar,
    ];

    pub fn id(self) -> &'static str {
        match self {
            RailMore::Ai => "more-ai",
            RailMore::Widgets => "more-widgets",
            RailMore::FleetDiff => "more-fleet-diff",
            RailMore::MultiHostRunner => "more-multi-runner",
            RailMore::FlightRecorder => "more-flight-recorder",
            RailMore::MoveToolbar => "more-move",
        }
    }

    pub fn from_id(id: &str) -> Option<RailMore> {
        RailMore::ALL.into_iter().find(|m| m.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            RailMore::Ai => "AI assistant",
            RailMore::Widgets => "Widgets",
            RailMore::FleetDiff => "Fleet diff",
            RailMore::MultiHostRunner => "Multi-host runner...",
            RailMore::FlightRecorder => "Flight recorder",
            RailMore::MoveToolbar => "Move side toolbar...",
        }
    }

    /// The action the entry runs; `None` for "Move side toolbar...", which opens the menu of
    /// places.
    pub fn action(self) -> Option<Action> {
        match self {
            RailMore::Ai => Some(Action::ToggleAiAssistant),
            RailMore::Widgets => Some(Action::ToggleWidgets),
            RailMore::FleetDiff => Some(Action::ToggleFleetDiff),
            RailMore::MultiHostRunner => Some(Action::MultiHostRunner),
            RailMore::FlightRecorder => Some(Action::ToggleFlightRecorder),
            RailMore::MoveToolbar => None,
        }
    }
}

/// The entries of the tab bar's Split button, top to bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitEntry {
    Right,
    Down,
    /// Along the longer edge of the pane.
    Auto,
    WithTab,
    /// The three splits with a plain local shell: shown where a plain split opens another
    /// session to the same host (or the same shell again), so a local shell needs its own entry.
    RightLocal,
    DownLocal,
    AutoLocal,
    RotateSplit,
    EqualizeSplits,
    ToggleVerticalTabs,
}

impl SplitEntry {
    pub const ALL: [SplitEntry; 10] = [
        SplitEntry::Right,
        SplitEntry::Down,
        SplitEntry::Auto,
        SplitEntry::WithTab,
        SplitEntry::RightLocal,
        SplitEntry::DownLocal,
        SplitEntry::AutoLocal,
        SplitEntry::RotateSplit,
        SplitEntry::EqualizeSplits,
        SplitEntry::ToggleVerticalTabs,
    ];

    pub fn id(self) -> &'static str {
        match self {
            SplitEntry::Right => "split-right",
            SplitEntry::Down => "split-down",
            SplitEntry::Auto => "split-auto",
            SplitEntry::WithTab => "split-with-tab",
            SplitEntry::RightLocal => "split-right-local",
            SplitEntry::DownLocal => "split-down-local",
            SplitEntry::AutoLocal => "split-auto-local",
            SplitEntry::RotateSplit => "rotate-split",
            SplitEntry::EqualizeSplits => "equalize-splits",
            SplitEntry::ToggleVerticalTabs => "toggle-vertical-tabs",
        }
    }

    pub fn from_id(id: &str) -> Option<SplitEntry> {
        SplitEntry::ALL.into_iter().find(|m| m.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            SplitEntry::Right => "Split right",
            SplitEntry::Down => "Split down",
            SplitEntry::Auto => "Split along longer edge",
            SplitEntry::WithTab => "Split right with tab...",
            SplitEntry::RightLocal => "Split right with local shell",
            SplitEntry::DownLocal => "Split down with local shell",
            SplitEntry::AutoLocal => "Split along longer edge with local shell",
            SplitEntry::RotateSplit => "Rotate split",
            SplitEntry::EqualizeSplits => "Equalize splits",
            SplitEntry::ToggleVerticalTabs => "Toggle vertical tabs",
        }
    }

    pub fn action(self) -> Action {
        let split = |direction| Action::SplitPane { direction };
        let local = |direction| Action::SplitPaneLocal { direction };
        match self {
            SplitEntry::Right => split(SplitDirection::Right),
            SplitEntry::Down => split(SplitDirection::Down),
            SplitEntry::Auto => split(SplitDirection::Auto),
            SplitEntry::WithTab => Action::SplitWithTab,
            SplitEntry::RightLocal => local(SplitDirection::Right),
            SplitEntry::DownLocal => local(SplitDirection::Down),
            SplitEntry::AutoLocal => local(SplitDirection::Auto),
            SplitEntry::RotateSplit => Action::RotateSplit,
            SplitEntry::EqualizeSplits => Action::EqualizeSplits,
            SplitEntry::ToggleVerticalTabs => Action::ToggleVerticalTabs,
        }
    }

    /// Whether this entry is a local-shell split.
    pub fn is_local(self) -> bool {
        matches!(
            self,
            SplitEntry::RightLocal | SplitEntry::DownLocal | SplitEntry::AutoLocal
        )
    }

    /// The entries the menu shows: the local-shell ones only when `plain_split_is_not_local`
    /// (the active pane is remote, or splits to its own shell again), so a local pane's menu has
    /// no second entry that does the same thing.
    pub fn shown(plain_split_is_not_local: bool) -> Vec<SplitEntry> {
        SplitEntry::ALL
            .into_iter()
            .filter(|e| plain_split_is_not_local || !e.is_local())
            .collect()
    }

    /// The key bound to the action now, for the menu's shortcut column.
    pub fn key(self, keymap: &Keymap) -> Option<String> {
        keymap.label(&self.action())
    }
}

/// The tab bar's menu button: the features that have no button of their own. It is the way in for
/// the sidebar toggle, text size, themes and profiles, triggers, saved passwords, known hosts, SSH
/// keys, logging, sync, "Report a problem" and "About" (rule R2: every feature has a visible way in;
/// Settings pages and the palette do not count).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppMenu {
    // The menu itself.
    Sidebar,
    TextSize,
    Themes,
    Profiles,
    Triggers,
    Security,
    ImportExport,
    Sync,
    Report,
    About,
    // Text size...
    FontIncrease,
    FontDecrease,
    FontReset,
    // Security...
    Secrets,
    KnownHosts,
    GenerateKey,
    // Logging (rows of the menu itself)
    ToggleLogging,
    OpenLogFolder,
}

/// Which list of the menu is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppMenuPage {
    Top,
    TextSize,
    Security,
}

impl AppMenuPage {
    #[cfg(test)]
    pub const ALL: [AppMenuPage; 3] = [
        AppMenuPage::Top,
        AppMenuPage::TextSize,
        AppMenuPage::Security,
    ];

    /// The label of the row of the top list that opens this one (a list's back row names it).
    pub fn parent_label(self) -> Option<&'static str> {
        match self {
            AppMenuPage::Top => None,
            AppMenuPage::TextSize => Some(AppMenu::TextSize.label()),
            AppMenuPage::Security => Some(AppMenu::Security.label()),
        }
    }

    /// The entries of the list, top to bottom (at most 12: the UI guard `long-menu`).
    pub fn entries(self) -> &'static [AppMenu] {
        match self {
            AppMenuPage::Top => &[
                // View
                AppMenu::Sidebar,
                AppMenu::TextSize,
                AppMenu::Themes,
                // Setup
                AppMenu::Profiles,
                AppMenu::Triggers,
                AppMenu::Security,
                AppMenu::ImportExport,
                AppMenu::ToggleLogging,
                AppMenu::OpenLogFolder,
                AppMenu::Sync,
                // Help
                AppMenu::Report,
                AppMenu::About,
            ],
            AppMenuPage::TextSize => &[
                AppMenu::FontIncrease,
                AppMenu::FontDecrease,
                AppMenu::FontReset,
            ],
            AppMenuPage::Security => &[AppMenu::Secrets, AppMenu::KnownHosts, AppMenu::GenerateKey],
        }
    }
}

impl AppMenu {
    pub const ALL: [AppMenu; 18] = [
        AppMenu::Sidebar,
        AppMenu::TextSize,
        AppMenu::Themes,
        AppMenu::Profiles,
        AppMenu::Triggers,
        AppMenu::Security,
        AppMenu::ImportExport,
        AppMenu::Sync,
        AppMenu::Report,
        AppMenu::About,
        AppMenu::FontIncrease,
        AppMenu::FontDecrease,
        AppMenu::FontReset,
        AppMenu::Secrets,
        AppMenu::KnownHosts,
        AppMenu::GenerateKey,
        AppMenu::ToggleLogging,
        AppMenu::OpenLogFolder,
    ];

    pub fn id(self) -> &'static str {
        match self {
            AppMenu::Sidebar => "app-sidebar",
            AppMenu::TextSize => "app-text-size",
            AppMenu::Themes => "app-themes",
            AppMenu::Profiles => "app-profiles",
            AppMenu::Triggers => "app-triggers",
            AppMenu::Security => "app-security",
            AppMenu::ImportExport => "app-import-export",
            AppMenu::Sync => "app-sync",
            AppMenu::Report => "app-report",
            AppMenu::About => "app-about",
            AppMenu::FontIncrease => "app-font-increase",
            AppMenu::FontDecrease => "app-font-decrease",
            AppMenu::FontReset => "app-font-reset",
            AppMenu::Secrets => "app-secrets",
            AppMenu::KnownHosts => "app-known-hosts",
            AppMenu::GenerateKey => "app-generate-key",
            AppMenu::ToggleLogging => "app-toggle-logging",
            AppMenu::OpenLogFolder => "app-open-log-folder",
        }
    }

    pub fn from_id(id: &str) -> Option<AppMenu> {
        AppMenu::ALL.into_iter().find(|m| m.id() == id)
    }

    /// The action an entry runs; `None` for an entry that opens another list.
    pub fn action(self) -> Option<Action> {
        use crate::actions::FontChange;
        Some(match self {
            AppMenu::Sidebar => Action::ToggleSidebar,
            AppMenu::Themes => Action::Themes,
            AppMenu::Profiles => Action::OpenProfiles,
            AppMenu::Triggers => Action::ManageTriggers,
            AppMenu::Sync => Action::SyncNow,
            AppMenu::ImportExport => Action::ImportExport,
            AppMenu::Report => Action::ReportProblem,
            AppMenu::About => Action::ShowAbout,
            AppMenu::FontIncrease => Action::ChangeFontSize {
                change: FontChange::Increase,
            },
            AppMenu::FontDecrease => Action::ChangeFontSize {
                change: FontChange::Decrease,
            },
            AppMenu::FontReset => Action::ChangeFontSize {
                change: FontChange::Reset,
            },
            AppMenu::Secrets => Action::Secrets,
            AppMenu::KnownHosts => Action::ManageKnownHosts,
            AppMenu::GenerateKey => Action::GenerateSshKey,
            AppMenu::ToggleLogging => Action::ToggleLogging,
            AppMenu::OpenLogFolder => Action::OpenLogFolder,
            AppMenu::TextSize | AppMenu::Security => return None,
        })
    }

    /// The list an entry opens, if it opens one.
    pub fn opens(self) -> Option<AppMenuPage> {
        match self {
            AppMenu::TextSize => Some(AppMenuPage::TextSize),
            AppMenu::Security => Some(AppMenuPage::Security),
            _ => None,
        }
    }

    /// The words: an action's entry is named as its palette title (which may add context words);
    /// an entry that opens a list ends in "...".
    pub fn label(self) -> &'static str {
        match self {
            AppMenu::Sidebar => "Show or hide sidebar",
            AppMenu::TextSize => "Text size...",
            AppMenu::Themes => "Themes...",
            AppMenu::Profiles => "Profiles...",
            AppMenu::Triggers => "Highlights & triggers...",
            AppMenu::Security => "Passwords, keys and hosts...",
            AppMenu::ImportExport => "Import / export...",
            AppMenu::Sync => "Sync now...",
            AppMenu::Report => "Report a problem...",
            AppMenu::About => "About NekoTerm...",
            AppMenu::FontIncrease => "Increase font size",
            AppMenu::FontDecrease => "Decrease font size",
            AppMenu::FontReset => "Reset font size",
            AppMenu::Secrets => "Saved passwords...",
            AppMenu::KnownHosts => "Manage known hosts...",
            AppMenu::GenerateKey => "Generate SSH key...",
            // The row says what the next click does; `app_menu_items` swaps it while logging.
            AppMenu::ToggleLogging => START_LOGGING_LABEL,
            AppMenu::OpenLogFolder => "Open the log folder",
        }
    }
}

/// The two names of the logging row (the palette says both: "Start / stop logging this tab").
pub const START_LOGGING_LABEL: &str = "Start logging this tab";
pub const STOP_LOGGING_LABEL: &str = "Stop logging this tab";

/// The tooltip of the tab bar's menu button.
pub const APP_MENU_TIP: &str = "Menu";

/// The rows of one list of the menu, with the keys bound now.
pub fn app_menu_items(
    page: AppMenuPage,
    keymap: &Keymap,
    logging_on: bool,
) -> Vec<crate::ui::menu::MenuItem> {
    page.entries()
        .iter()
        .map(|m| {
            let label = match (m, logging_on) {
                (AppMenu::ToggleLogging, true) => STOP_LOGGING_LABEL,
                _ => m.label(),
            };
            let mut item = crate::ui::menu::MenuItem::new(m.id(), label);
            // The three groups: View, Setup, Help.
            if matches!(m, AppMenu::Profiles | AppMenu::Report) {
                item = item.separator();
            }
            if let Some(k) = m.action().and_then(|a| keymap.label(&a)) {
                item = item.shortcut(k);
            }
            item
        })
        .collect()
}

/// The Split button's tooltip: what it does and its keys, one line.
pub fn split_tooltip(right: Option<&str>, down: Option<&str>) -> String {
    match (right, down) {
        (Some(r), Some(d)) => {
            format!("Split the pane: right ({r}), down ({d}) or beside another tab")
        }
        (Some(k), None) | (None, Some(k)) => {
            format!("Split the pane: right, down or beside another tab ({k})")
        }
        (None, None) => "Split the pane: right, down or beside another tab".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn the_more_tooltip_says_the_button_is_also_the_drag_handle() {
        // One button opens the menu and moves the toolbar (no second dotted grip), so the one
        // tooltip must say both, in one line.
        assert!(MORE_TIP.contains("Drag to move the toolbar"));
        assert!(!MORE_TIP.contains('\n'));
    }

    #[test]
    fn the_rail_menu_lists_the_three_hidden_features_then_the_move() {
        let labels: Vec<&str> = RailMore::ALL.iter().map(|m| m.label()).collect();
        assert_eq!(
            labels,
            [
                "AI assistant",
                "Widgets",
                "Fleet diff",
                "Multi-host runner...",
                "Flight recorder",
                "Move side toolbar..."
            ]
        );
        assert_eq!(RailMore::Ai.action(), Some(Action::ToggleAiAssistant));
        assert_eq!(RailMore::Widgets.action(), Some(Action::ToggleWidgets));
        assert_eq!(RailMore::FleetDiff.action(), Some(Action::ToggleFleetDiff));
        assert_eq!(
            RailMore::MultiHostRunner.action(),
            Some(Action::MultiHostRunner)
        );
        assert_eq!(
            RailMore::FlightRecorder.action(),
            Some(Action::ToggleFlightRecorder)
        );
        assert_eq!(RailMore::MoveToolbar.action(), None);
        for m in RailMore::ALL {
            assert_eq!(RailMore::from_id(m.id()), Some(m), "{m:?}");
        }
        assert_eq!(RailMore::from_id("nope"), None);
    }

    #[test]
    fn the_split_menu_is_right_down_longer_edge_beside_a_tab_and_local_shell_splits() {
        let labels: Vec<&str> = SplitEntry::ALL.iter().map(|m| m.label()).collect();
        assert_eq!(
            labels,
            [
                "Split right",
                "Split down",
                "Split along longer edge",
                "Split right with tab...",
                "Split right with local shell",
                "Split down with local shell",
                "Split along longer edge with local shell",
                "Rotate split",
                "Equalize splits",
                "Toggle vertical tabs"
            ]
        );
        assert_eq!(
            SplitEntry::Right.action(),
            Action::SplitPane {
                direction: SplitDirection::Right
            }
        );
        assert_eq!(
            SplitEntry::Auto.action(),
            Action::SplitPane {
                direction: SplitDirection::Auto
            }
        );
        assert_eq!(
            SplitEntry::DownLocal.action(),
            Action::SplitPaneLocal {
                direction: SplitDirection::Down
            }
        );
        assert_eq!(SplitEntry::WithTab.action(), Action::SplitWithTab);
        assert_eq!(SplitEntry::RotateSplit.action(), Action::RotateSplit);
        assert_eq!(SplitEntry::EqualizeSplits.action(), Action::EqualizeSplits);
        assert_eq!(
            SplitEntry::ToggleVerticalTabs.action(),
            Action::ToggleVerticalTabs
        );
        for m in SplitEntry::ALL {
            assert_eq!(SplitEntry::from_id(m.id()), Some(m), "{m:?}");
        }
        // A local pane has no second entry that does what the plain split does.
        let plain: Vec<SplitEntry> = SplitEntry::shown(false);
        assert!(plain.iter().all(|e| !e.is_local()));
        assert_eq!(plain.len(), 7);
        assert_eq!(SplitEntry::shown(true).len(), 10);
    }

    #[test]
    fn the_split_entries_show_the_keys_bound_now() {
        let k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(SplitEntry::Right.key(&k).as_deref(), Some("Ctrl+Shift+D"));
        assert_eq!(SplitEntry::Down.key(&k).as_deref(), Some("Ctrl+Shift+S"));
        assert_eq!(
            split_tooltip(Some("Ctrl+Shift+D"), Some("Ctrl+Shift+S")),
            "Split the pane: right (Ctrl+Shift+D), down (Ctrl+Shift+S) or beside another tab"
        );
        assert!(!split_tooltip(None, None).contains('('));
    }

    #[test]
    fn the_app_menu_lists_are_short_and_every_entry_is_reachable_and_runs_something() {
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        let mut seen = Vec::new();
        for page in AppMenuPage::ALL {
            let items = app_menu_items(page, &km, false);
            assert!(items.len() <= 12, "{page:?} has {} rows", items.len());
            assert_eq!(items.len(), page.entries().len());
            for e in page.entries() {
                seen.push(*e);
                // Each entry either runs one action or opens a list, never both, never neither.
                assert_ne!(e.action().is_some(), e.opens().is_some(), "{e:?}");
                if e.opens().is_some() {
                    assert!(e.label().ends_with("..."), "{}", e.label());
                }
            }
        }
        // Every entry is in exactly one list, and ids round-trip.
        assert_eq!(seen.len(), AppMenu::ALL.len());
        for m in AppMenu::ALL {
            assert!(seen.contains(&m), "{m:?} is in no list");
            assert_eq!(AppMenu::from_id(m.id()), Some(m));
        }
        let ids: std::collections::BTreeSet<_> = AppMenu::ALL.iter().map(|m| m.id()).collect();
        assert_eq!(ids.len(), AppMenu::ALL.len());
    }

    #[test]
    fn the_app_menu_is_the_way_in_for_the_sidebar_and_text_size() {
        let top = AppMenuPage::Top.entries();
        assert!(top.contains(&AppMenu::Sidebar));
        assert_eq!(AppMenu::Sidebar.action(), Some(Action::ToggleSidebar));
        assert_eq!(AppMenu::TextSize.opens(), Some(AppMenuPage::TextSize));
        assert_eq!(AppMenuPage::TextSize.entries().len(), 3);
    }
}
