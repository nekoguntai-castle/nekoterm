//! The two small menus that give features a visible way in: the side toolbar's "..." (the grip)
//! and the tab bar's Split button. Only the entries are here (pure, unit tested); the window
//! side opens them (`root/left.rs`, `root.rs`).

use crate::actions::{Action, Keymap};
use crate::ui::tiles::SplitDirection;

/// The tooltip of the side toolbar's More button.
pub const MORE_TIP: &str = "More: AI assistant, Widgets, Fleet diff. Drag to move the toolbar.";

/// What the side toolbar's "..." menu offers, top to bottom: the three features that had no
/// button (the AI assistant, the Widgets drawer, Fleet Diff) and where the toolbar goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RailMore {
    Ai,
    Widgets,
    FleetDiff,
    MoveToolbar,
}

impl RailMore {
    pub const ALL: [RailMore; 4] = [
        RailMore::Ai,
        RailMore::Widgets,
        RailMore::FleetDiff,
        RailMore::MoveToolbar,
    ];

    pub fn id(self) -> &'static str {
        match self {
            RailMore::Ai => "more-ai",
            RailMore::Widgets => "more-widgets",
            RailMore::FleetDiff => "more-fleet-diff",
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
            RailMore::MoveToolbar => None,
        }
    }
}

/// The entries of the tab bar's Split button, top to bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitEntry {
    Right,
    Down,
    WithTab,
}

impl SplitEntry {
    pub const ALL: [SplitEntry; 3] = [SplitEntry::Right, SplitEntry::Down, SplitEntry::WithTab];

    pub fn id(self) -> &'static str {
        match self {
            SplitEntry::Right => "split-right",
            SplitEntry::Down => "split-down",
            SplitEntry::WithTab => "split-with-tab",
        }
    }

    pub fn from_id(id: &str) -> Option<SplitEntry> {
        SplitEntry::ALL.into_iter().find(|m| m.id() == id)
    }

    pub fn label(self) -> &'static str {
        match self {
            SplitEntry::Right => "Split right",
            SplitEntry::Down => "Split down",
            SplitEntry::WithTab => "Split right with tab...",
        }
    }

    pub fn action(self) -> Action {
        match self {
            SplitEntry::Right => Action::SplitPane {
                direction: SplitDirection::Right,
            },
            SplitEntry::Down => Action::SplitPane {
                direction: SplitDirection::Down,
            },
            SplitEntry::WithTab => Action::SplitWithTab,
        }
    }

    /// The key bound to the action now, for the menu's shortcut column.
    pub fn key(self, keymap: &Keymap) -> Option<String> {
        keymap.label(&self.action())
    }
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
                "Move side toolbar..."
            ]
        );
        assert_eq!(RailMore::Ai.action(), Some(Action::ToggleAiAssistant));
        assert_eq!(RailMore::Widgets.action(), Some(Action::ToggleWidgets));
        assert_eq!(RailMore::FleetDiff.action(), Some(Action::ToggleFleetDiff));
        assert_eq!(RailMore::MoveToolbar.action(), None);
        for m in RailMore::ALL {
            assert_eq!(RailMore::from_id(m.id()), Some(m), "{m:?}");
        }
        assert_eq!(RailMore::from_id("nope"), None);
    }

    #[test]
    fn the_split_menu_is_right_down_and_beside_a_tab() {
        let labels: Vec<&str> = SplitEntry::ALL.iter().map(|m| m.label()).collect();
        assert_eq!(
            labels,
            ["Split right", "Split down", "Split right with tab..."]
        );
        assert_eq!(
            SplitEntry::Right.action(),
            Action::SplitPane {
                direction: SplitDirection::Right
            }
        );
        assert_eq!(
            SplitEntry::Down.action(),
            Action::SplitPane {
                direction: SplitDirection::Down
            }
        );
        assert_eq!(SplitEntry::WithTab.action(), Action::SplitWithTab);
        for m in SplitEntry::ALL {
            assert_eq!(SplitEntry::from_id(m.id()), Some(m), "{m:?}");
        }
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
}
