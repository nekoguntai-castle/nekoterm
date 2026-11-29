//! The left panel's state and decisions, as plain data (the window side is `root/left.rs`).
//!
//! The panel under the tab bar shows the bookmark list, the Files view, or both stacked with a
//! draggable divider. The Files view has a remote browser (for the host of the active SSH tab)
//! and a local one (this computer's folders), shown one at a time or both stacked.
//!
//! Everything here is decided from facts the root gathers; nothing is remembered between calls
//! except what is written to the settings ([`PanelState::to_settings`]).

use crate::files_toggle::HostKey;

/// Settings keys (all in the store's `extra`, next to the sidebar's width).
pub mod keys {
    pub const MODE: &str = "ui.left_panel";
    pub const SPLIT: &str = "ui.left_split";
    pub const SIDE: &str = "ui.files_side";
    pub const FILES_SPLIT: &str = "ui.files_split";
}

/// What the left panel shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PanelMode {
    #[default]
    Bookmarks,
    Files,
    /// Both stacked: the bookmarks above, the files below.
    Both,
}

impl PanelMode {
    #[cfg(test)]
    pub const ALL: [PanelMode; 3] = [PanelMode::Bookmarks, PanelMode::Files, PanelMode::Both];

    pub fn as_str(self) -> &'static str {
        match self {
            PanelMode::Bookmarks => "bookmarks",
            PanelMode::Files => "files",
            PanelMode::Both => "both",
        }
    }

    /// Anything unknown (a settings file from another version) is the bookmark list.
    pub fn parse(s: &str) -> PanelMode {
        match s {
            "files" => PanelMode::Files,
            "both" => PanelMode::Both,
            _ => PanelMode::Bookmarks,
        }
    }

    /// The label of its segment: words, never a colour or an icon alone.
    pub fn label(self) -> &'static str {
        match self {
            PanelMode::Bookmarks => "Bookmarks",
            PanelMode::Files => "Files",
            PanelMode::Both => "Both",
        }
    }

    pub fn shows_bookmarks(self) -> bool {
        matches!(self, PanelMode::Bookmarks | PanelMode::Both)
    }

    pub fn shows_files(self) -> bool {
        matches!(self, PanelMode::Files | PanelMode::Both)
    }
}

/// Which browsers the Files view shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FilesSide {
    /// The server of the active SSH tab.
    #[default]
    Remote,
    /// This computer.
    Local,
    /// Both stacked, the local one above: the layout drag and drop needs.
    Both,
}

impl FilesSide {
    #[cfg(test)]
    pub const ALL: [FilesSide; 3] = [FilesSide::Local, FilesSide::Remote, FilesSide::Both];

    pub fn as_str(self) -> &'static str {
        match self {
            FilesSide::Remote => "remote",
            FilesSide::Local => "local",
            FilesSide::Both => "both",
        }
    }

    pub fn parse(s: &str) -> FilesSide {
        match s {
            "local" => FilesSide::Local,
            "both" => FilesSide::Both,
            _ => FilesSide::Remote,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FilesSide::Local => "Local",
            FilesSide::Remote => "Remote",
            FilesSide::Both => "Both",
        }
    }

    pub fn shows_local(self) -> bool {
        matches!(self, FilesSide::Local | FilesSide::Both)
    }

    pub fn shows_remote(self) -> bool {
        matches!(self, FilesSide::Remote | FilesSide::Both)
    }
}

/// Least and most of the height one half of a stacked pair keeps.
pub const MIN_SPLIT: f32 = 0.15;
pub const MAX_SPLIT: f32 = 0.85;

/// A split fraction kept inside its limits; anything that is not a number is the middle.
pub fn clamp_split(f: f64) -> f32 {
    if !f.is_finite() {
        return 0.5;
    }
    (f as f32).clamp(MIN_SPLIT, MAX_SPLIT)
}

/// The fraction the first half should get when the divider is dragged to `pointer` (a position
/// along the stack, in window coordinates) in a stack that starts at `top` and is `height` long.
pub fn split_from_pointer(pointer: f32, top: f32, height: f32) -> f32 {
    if !(height.is_finite() && height > 1.0) || !pointer.is_finite() || !top.is_finite() {
        return 0.5;
    }
    clamp_split(f64::from((pointer - top) / height))
}

/// Everything the panel remembers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelState {
    pub mode: PanelMode,
    /// The bookmarks' share of the height when both are shown.
    pub split: f32,
    pub side: FilesSide,
    /// The local browser's share of the Files view when both browsers are shown.
    pub files_split: f32,
}

impl Default for PanelState {
    fn default() -> Self {
        PanelState {
            mode: PanelMode::Bookmarks,
            split: 0.5,
            side: FilesSide::Remote,
            files_split: 0.45,
        }
    }
}

impl PanelState {
    /// Read from the settings' extra values (a missing or wrong value is the default).
    pub fn from_settings(
        get_str: impl Fn(&str) -> Option<String>,
        get_f64: impl Fn(&str) -> Option<f64>,
    ) -> PanelState {
        let d = PanelState::default();
        PanelState {
            mode: get_str(keys::MODE).map_or(d.mode, |s| PanelMode::parse(&s)),
            split: get_f64(keys::SPLIT).map_or(d.split, clamp_split),
            side: get_str(keys::SIDE).map_or(d.side, |s| FilesSide::parse(&s)),
            files_split: get_f64(keys::FILES_SPLIT).map_or(d.files_split, clamp_split),
        }
    }

    /// The four values as the settings store them.
    pub fn to_settings(&self) -> [(&'static str, serde_json::Value); 4] {
        [
            (keys::MODE, self.mode.as_str().into()),
            (keys::SPLIT, f64::from(self.split).into()),
            (keys::SIDE, self.side.as_str().into()),
            (keys::FILES_SPLIT, f64::from(self.files_split).into()),
        ]
    }

    /// The heights of the two halves of a stack of `total` px, a divider of `grip` px between
    /// them, split at `fraction`. Each half keeps at least `min` px when there is room.
    pub fn halves(total: f32, grip: f32, fraction: f32, min: f32) -> (f32, f32) {
        let room = (total - grip).max(0.0);
        if room <= 0.0 {
            return (0.0, 0.0);
        }
        let min = min.min(room / 2.0);
        let first = (room * clamp_split(f64::from(fraction))).clamp(min, room - min);
        (first, room - first)
    }
}

/// What the docked Files view shows for the remote side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remote {
    /// The active tab is not an SSH session: say so, and offer Connect or the local browser.
    NotSsh,
    /// The active tab's host has a browser here (its index in the list of open ones).
    Shown(usize),
    /// An SSH tab whose host has no browser yet: one button opens it.
    Closed(HostKey),
}

/// Which remote browser the docked view shows. `active` is the host of the active pane when that
/// is an SSH session (a Files pane counts for its host); `open` are the hosts that have a
/// browser in the panel, in the order they were opened. Nothing is remembered: switching tabs
/// back and forth shows each host's own browser again, with its listing and transfers.
pub fn remote_for(active: Option<&HostKey>, open: &[HostKey]) -> Remote {
    match active {
        None => Remote::NotSsh,
        Some(h) => match open.iter().position(|k| k == h) {
            Some(i) => Remote::Shown(i),
            None => Remote::Closed(h.clone()),
        },
    }
}

/// What Ctrl+Shift+Y (the action "Open files for this host") does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesKey {
    /// The keyboard is in the docked Files view: give it back to the terminal.
    LeaveDock,
    /// Open (if needed) and focus the docked view for the active host.
    FocusDock,
    /// The pane toggle, as before the panel existed (see `files_toggle`).
    Pane,
}

/// The rule, in order:
/// 1. With the keyboard in the docked view the key leaves it (it toggles, as the pane does).
/// 2. A Files pane for this host in the tab keeps the key: it toggles that pane.
/// 3. With the Files view showing in the left panel and an SSH pane active, the key opens and
///    focuses the docked view for that host.
/// 4. Otherwise a Files pane opens in a split, as before.
///
/// So nobody who never touches the panel's switch sees a change, and whoever has the Files view
/// on screen gets that one.
pub fn files_key(
    keyboard_in_dock: bool,
    pane_for_host: bool,
    dock_visible: bool,
    active_is_ssh: bool,
) -> FilesKey {
    if keyboard_in_dock {
        FilesKey::LeaveDock
    } else if pane_for_host {
        FilesKey::Pane
    } else if dock_visible && active_is_ssh {
        FilesKey::FocusDock
    } else {
        FilesKey::Pane
    }
}

/// Below this window width (logical px) the left panel collapses by itself.
pub const AUTO_COLLAPSE_WIDTH: f32 = 900.0;

/// Is the left panel shown? `pref` is the user's own choice (remembered); `forced_open` says the
/// user opened it while the window was narrow. A narrow window hides the panel unless the user
/// opened it there; a wide one follows the user's choice.
pub fn sidebar_shown(pref: bool, forced_open: bool, window_width: f32) -> bool {
    if window_width < AUTO_COLLAPSE_WIDTH {
        pref && forced_open
    } else {
        pref
    }
}

/// The user's toggle: the new `(pref, forced_open)`.
/// * Hiding it in a wide window is the user's choice and is remembered.
/// * Hiding what they opened in a narrow window only ends that opening: wide again, their
///   remembered choice shows it.
/// * Showing it remembers the choice, and in a narrow window marks it as opened there.
pub fn sidebar_toggled(pref: bool, forced_open: bool, window_width: f32) -> (bool, bool) {
    let narrow = window_width < AUTO_COLLAPSE_WIDTH;
    if sidebar_shown(pref, forced_open, window_width) {
        if narrow {
            (pref, false)
        } else {
            (false, forced_open)
        }
    } else {
        (true, narrow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bm(s: &str) -> HostKey {
        HostKey::Bookmark(s.into())
    }

    #[test]
    fn modes_round_trip_and_unknown_text_is_the_bookmark_list() {
        for m in PanelMode::ALL {
            assert_eq!(PanelMode::parse(m.as_str()), m);
        }
        assert_eq!(PanelMode::parse(""), PanelMode::Bookmarks);
        assert_eq!(PanelMode::parse("Files"), PanelMode::Bookmarks);
        assert_eq!(PanelMode::parse("rail"), PanelMode::Bookmarks);
        for s in FilesSide::ALL {
            assert_eq!(FilesSide::parse(s.as_str()), s);
        }
        assert_eq!(FilesSide::parse("x"), FilesSide::Remote);
    }

    #[test]
    fn what_each_mode_shows() {
        assert!(PanelMode::Bookmarks.shows_bookmarks() && !PanelMode::Bookmarks.shows_files());
        assert!(!PanelMode::Files.shows_bookmarks() && PanelMode::Files.shows_files());
        assert!(PanelMode::Both.shows_bookmarks() && PanelMode::Both.shows_files());
        assert!(FilesSide::Local.shows_local() && !FilesSide::Local.shows_remote());
        assert!(!FilesSide::Remote.shows_local() && FilesSide::Remote.shows_remote());
        assert!(FilesSide::Both.shows_local() && FilesSide::Both.shows_remote());
    }

    #[test]
    fn every_segment_has_a_word_for_a_label() {
        let mut seen = std::collections::HashSet::new();
        for m in PanelMode::ALL {
            assert!(m.label().chars().all(|c| c.is_alphabetic()));
            assert!(seen.insert(m.label()));
        }
        for s in FilesSide::ALL {
            assert!(!s.label().is_empty());
        }
    }

    #[test]
    fn a_split_stays_inside_its_limits_and_a_nan_is_the_middle() {
        assert_eq!(clamp_split(0.0), MIN_SPLIT);
        assert_eq!(clamp_split(1.0), MAX_SPLIT);
        assert_eq!(clamp_split(f64::NAN), 0.5);
        assert_eq!(clamp_split(f64::INFINITY), 0.5);
        assert_eq!(clamp_split(0.4), 0.4);
    }

    #[test]
    fn dragging_the_divider_gives_the_fraction_under_the_pointer() {
        assert_eq!(split_from_pointer(300.0, 100.0, 400.0), 0.5);
        assert_eq!(split_from_pointer(0.0, 100.0, 400.0), MIN_SPLIT);
        assert_eq!(split_from_pointer(900.0, 100.0, 400.0), MAX_SPLIT);
        // A stack that has no height yet (not painted): the middle, never a division by zero.
        assert_eq!(split_from_pointer(10.0, 0.0, 0.0), 0.5);
        assert_eq!(split_from_pointer(f32::NAN, 0.0, 100.0), 0.5);
    }

    #[test]
    fn the_state_is_remembered_in_the_settings_and_read_back() {
        let s = PanelState {
            mode: PanelMode::Both,
            split: 0.3,
            side: FilesSide::Both,
            files_split: 0.6,
        };
        let stored: std::collections::HashMap<&str, serde_json::Value> =
            s.to_settings().into_iter().collect();
        let back = PanelState::from_settings(
            |k| stored.get(k).and_then(|v| v.as_str()).map(str::to_string),
            |k| stored.get(k).and_then(|v| v.as_f64()),
        );
        assert_eq!(back.mode, s.mode);
        assert_eq!(back.side, s.side);
        assert!((back.split - 0.3).abs() < 1e-6);
        assert!((back.files_split - 0.6).abs() < 1e-6);
    }

    #[test]
    fn missing_or_wild_settings_are_the_defaults() {
        let d = PanelState::default();
        let none = PanelState::from_settings(|_| None, |_| None);
        assert_eq!(none, d);
        let wild = PanelState::from_settings(|_| Some("zzz".into()), |_| Some(f64::NAN));
        assert_eq!(wild.mode, PanelMode::Bookmarks);
        assert_eq!(wild.side, FilesSide::Remote);
        assert_eq!(wild.split, 0.5);
        let huge = PanelState::from_settings(|_| None, |_| Some(1e9));
        assert_eq!(huge.split, MAX_SPLIT);
    }

    #[test]
    fn the_halves_add_up_and_each_keeps_its_minimum() {
        let (a, b) = PanelState::halves(500.0, 5.0, 0.5, 80.0);
        assert!((a + b + 5.0 - 500.0).abs() < 1e-3);
        let (a, b) = PanelState::halves(500.0, 5.0, 0.15, 120.0);
        assert!(a >= 120.0 && b >= 120.0, "{a} {b}");
        // Too little room for two minimums: they share what there is.
        let (a, b) = PanelState::halves(100.0, 5.0, 0.2, 80.0);
        assert!(a > 0.0 && b > 0.0 && (a + b - 95.0).abs() < 1e-3, "{a} {b}");
        assert_eq!(PanelState::halves(0.0, 5.0, 0.5, 80.0), (0.0, 0.0));
        assert_eq!(PanelState::halves(3.0, 5.0, 0.5, 80.0), (0.0, 0.0));
    }

    #[test]
    fn a_tab_that_is_not_ssh_says_so() {
        assert_eq!(remote_for(None, &[bm("a")]), Remote::NotSsh);
        assert_eq!(remote_for(None, &[]), Remote::NotSsh);
    }

    #[test]
    fn the_docked_view_follows_the_host_of_the_active_tab() {
        let open = [bm("a"), bm("b")];
        assert_eq!(remote_for(Some(&bm("b")), &open), Remote::Shown(1));
        assert_eq!(remote_for(Some(&bm("a")), &open), Remote::Shown(0));
        // Going back and forth finds the same entry again (nothing was closed or replaced).
        assert_eq!(remote_for(Some(&bm("b")), &open), Remote::Shown(1));
    }

    #[test]
    fn a_host_without_a_browser_is_offered_one_not_connected_unasked() {
        assert_eq!(
            remote_for(Some(&bm("c")), &[bm("a")]),
            Remote::Closed(bm("c"))
        );
        let t = |user: &str, port: u16, private: bool| HostKey::Target {
            user: user.into(),
            host: "h".into(),
            port,
            private,
        };
        // The same address with another user, port or privacy is another host.
        let open = [t("u", 22, false)];
        assert_eq!(
            remote_for(Some(&t("u", 22, false)), &open),
            Remote::Shown(0)
        );
        for other in [t("v", 22, false), t("u", 2222, false), t("u", 22, true)] {
            assert_eq!(
                remote_for(Some(&other), &open),
                Remote::Closed(other.clone())
            );
        }
    }

    #[test]
    fn the_key_leaves_the_docked_view_first() {
        assert_eq!(files_key(true, true, true, true), FilesKey::LeaveDock);
        assert_eq!(files_key(true, false, false, false), FilesKey::LeaveDock);
    }

    #[test]
    fn a_files_pane_of_the_host_keeps_the_key() {
        assert_eq!(files_key(false, true, true, true), FilesKey::Pane);
    }

    #[test]
    fn with_the_files_view_showing_the_key_opens_and_focuses_it() {
        assert_eq!(files_key(false, false, true, true), FilesKey::FocusDock);
    }

    #[test]
    fn without_the_files_view_the_key_works_as_it_always_did() {
        assert_eq!(files_key(false, false, false, true), FilesKey::Pane);
        // Not an SSH pane: the pane path tells the user what to do.
        assert_eq!(files_key(false, false, true, false), FilesKey::Pane);
        assert_eq!(files_key(false, false, false, false), FilesKey::Pane);
    }
}

#[cfg(test)]
mod sidebar_tests {
    use super::*;

    #[test]
    fn a_narrow_window_hides_the_panel_unless_the_user_opened_it_there() {
        assert!(!sidebar_shown(true, false, 899.0));
        assert!(sidebar_shown(true, true, 899.0));
        assert!(sidebar_shown(true, false, 900.0));
        assert!(!sidebar_shown(false, false, 1400.0));
        // An opening made in a narrow window does nothing for a user who turned the panel off.
        assert!(!sidebar_shown(false, true, 700.0));
    }

    #[test]
    fn opening_in_a_narrow_window_is_remembered_as_the_users_choice() {
        let (pref, forced) = sidebar_toggled(true, false, 700.0);
        assert!(sidebar_shown(pref, forced, 700.0));
        assert!(pref);
        // Closing it again ends the opening only: a wide window shows it as the user had it.
        let (pref, forced) = sidebar_toggled(pref, forced, 700.0);
        assert!(!sidebar_shown(pref, forced, 700.0));
        assert!(sidebar_shown(pref, forced, 1200.0));
    }

    #[test]
    fn hiding_in_a_wide_window_is_remembered_and_survives_a_narrow_trip() {
        let (pref, forced) = sidebar_toggled(true, false, 1200.0);
        assert!(!pref);
        assert!(!sidebar_shown(pref, forced, 1200.0));
        assert!(!sidebar_shown(pref, forced, 700.0));
        let (pref, forced) = sidebar_toggled(pref, forced, 1200.0);
        assert!(pref && sidebar_shown(pref, forced, 1200.0));
    }
}
