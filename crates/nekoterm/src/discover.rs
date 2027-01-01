//! Discoverability, the pure parts: the shortcuts sheet (grouping and filtering of the live
//! keymap), tooltip text with a shortcut, and the lines of the About dialog. No window and no
//! store here, so each rule has a unit test; `discover_ui` draws the dialogs.

use crate::actions::{Action, Keymap};
use nekoterm_core::update::Channel;
use nekoterm_store::settings::UpdateChannel;
use std::collections::HashSet;

/// The areas of the shortcuts sheet, in the order shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    Tabs,
    Panes,
    Terminal,
    Connections,
    Sidebar,
    Vault,
    Application,
}

impl Group {
    pub const ORDER: [Group; 7] = [
        Group::Tabs,
        Group::Panes,
        Group::Terminal,
        Group::Connections,
        Group::Sidebar,
        Group::Vault,
        Group::Application,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Group::Tabs => "Tabs",
            Group::Panes => "Panes",
            Group::Terminal => "Terminal",
            Group::Connections => "Connections",
            Group::Sidebar => "Sidebar and bookmarks",
            Group::Vault => "Passwords and data",
            Group::Application => "Application",
        }
    }
}

/// The area of an action. Exhaustive on purpose: a new action must be put in an area here.
pub fn group_of(a: &Action) -> Group {
    match a {
        Action::NewTab
        | Action::MoveTabToNewWindow
        | Action::SplitWithTab
        | Action::NewTabWithShell
        | Action::CloseTab
        | Action::ReopenClosedTab
        | Action::CycleTab { .. }
        | Action::MoveTab { .. }
        | Action::SwitchToTab { .. }
        | Action::NextTmuxWindow
        | Action::PreviousTmuxWindow
        | Action::RenameTab
        | Action::TogglePinTab
        | Action::AssignTabGroup
        | Action::ToggleVerticalTabs
        | Action::SaveLayout
        | Action::OpenLayout { .. } => Group::Tabs,
        Action::SplitPane { .. }
        | Action::SplitPaneLocal { .. }
        | Action::ClosePane
        | Action::DetachPane
        | Action::FocusPane { .. }
        | Action::ResizePane { .. }
        | Action::SwapPaneNext
        | Action::SwapPanePrev
        | Action::RotateSplit
        | Action::EqualizeSplits
        | Action::ToggleZoom
        | Action::ToggleFloatPane
        | Action::Arrange { .. }
        | Action::SnapPane { .. }
        | Action::ToggleBroadcast { .. }
        | Action::StopBroadcast
        | Action::ToggleFleetDiff
        | Action::ToggleFlightRecorder
        | Action::OpenTmuxSession
        | Action::ToggleObserveMode => Group::Panes,
        Action::ChangeFontSize { .. }
        | Action::PreviousPrompt
        | Action::NextPrompt
        | Action::CopyLastOutput
        | Action::FindInTerminal
        | Action::SearchAllTabs
        | Action::CopyMode
        | Action::QuickSelect
        | Action::ShowShellIntegration
        | Action::ToggleLogging
        | Action::OpenLogFolder
        | Action::ToggleAsciinemaRecord
        | Action::ExportAsciinema
        | Action::OpenCastReplay
        | Action::ClearScrollback
        | Action::SaveOutputText
        | Action::RunQuickCommand { .. }
        | Action::SendText { .. }
        | Action::ManageTriggers
        | Action::InbandSendFile
        | Action::InbandReceiveFile => Group::Terminal,
        Action::QuickConnect
        | Action::OpenBookmark { .. }
        | Action::Reconnect
        | Action::ReconnectFresh
        | Action::OpenFiles
        | Action::OpenFilesPane
        | Action::ToggleTransfers
        | Action::PortForwards
        | Action::FilesArrangement
        | Action::FilesFollowTerminal
        | Action::FilesGoTerminalFolder
        | Action::SerialToggleDtr
        | Action::SerialToggleRts
        | Action::SerialSendBreak
        | Action::SerialBaudUp
        | Action::SerialBaudDown
        | Action::SerialToggleHexView
        | Action::SerialToggleTimestamps
        | Action::SerialResetCounters
        | Action::SerialSendHex
        | Action::SerialSendFile
        | Action::TelnetDetails
        | Action::DismissNotices
        | Action::NoticeHistory
        | Action::Containers
        | Action::DiscoverHosts
        | Action::MultiHostRunner => Group::Connections,
        Action::ToggleSidebar
        | Action::ToggleQuickCommands
        | Action::FocusSidebar
        | Action::FocusSearch
        | Action::FocusPanel { .. }
        | Action::CyclePanelTab { .. }
        | Action::NewBookmark
        | Action::NewGroup => Group::Sidebar,
        Action::Secrets
        | Action::ManageKnownHosts
        | Action::LockVault
        | Action::CancelKeychainWait
        | Action::ImportExport
        | Action::ImportBookmarks
        | Action::SyncNow
        | Action::GenerateSshKey
        | Action::ImportSshConfig => Group::Vault,
        Action::Settings
        | Action::NewWindow
        | Action::ToggleVisor
        | Action::CommandPalette
        | Action::Themes
        | Action::CustomizeToolbar
        | Action::ToggleToolbar
        | Action::Quit
        | Action::CheckForUpdates
        | Action::OpenProfiles
        | Action::ReportProblem
        | Action::ShowShortcuts
        | Action::ShowAbout
        | Action::ToggleAiAssistant
        | Action::ToggleWidgets
        | Action::ManageMcpServers
        | Action::McpBridgeActivity => Group::Application,
    }
}

/// Whether choosing the action opens a window, prompt, list or file picker that asks for more
/// (so a label for it ends in "..."). Read from `Root::run_action` (`root.rs`: the arms that call
/// `open_dialog`, a prompt or a picker). Exhaustive on purpose, like [`group_of`]: a new action
/// must be classified here. Used by the UI guard tests (`root/ui_map/guards.rs`).
#[cfg(test)]
pub fn opens_dialog(a: &Action) -> bool {
    match a {
        Action::QuickConnect
        | Action::SplitWithTab
        | Action::NewBookmark
        | Action::NewGroup
        | Action::Settings
        | Action::OpenProfiles
        | Action::Themes
        | Action::ImportExport
        | Action::ImportBookmarks
        | Action::SyncNow
        | Action::ImportSshConfig
        | Action::Secrets
        | Action::ManageKnownHosts
        | Action::RenameTab
        | Action::AssignTabGroup
        | Action::SearchAllTabs
        | Action::SaveLayout
        | Action::PortForwards
        | Action::ShowShellIntegration
        | Action::ReportProblem
        | Action::ShowShortcuts
        | Action::ShowAbout
        | Action::ManageTriggers
        | Action::GenerateSshKey
        | Action::Containers
        | Action::DiscoverHosts
        | Action::MultiHostRunner
        | Action::ManageMcpServers
        | Action::McpBridgeActivity
        | Action::ExportAsciinema
        | Action::OpenCastReplay
        | Action::SaveOutputText
        | Action::InbandSendFile
        | Action::InbandReceiveFile
        | Action::SerialSendFile => true,
        Action::NewTab
        | Action::ToggleVisor
        | Action::MoveTabToNewWindow
        | Action::NewTabWithShell
        | Action::CloseTab
        | Action::ReopenClosedTab
        | Action::CycleTab { .. }
        | Action::MoveTab { .. }
        | Action::SwitchToTab { .. }
        | Action::NextTmuxWindow
        | Action::PreviousTmuxWindow
        | Action::OpenLayout { .. }
        | Action::SplitPane { .. }
        | Action::SplitPaneLocal { .. }
        | Action::ClosePane
        | Action::DetachPane
        | Action::FocusPane { .. }
        | Action::ResizePane { .. }
        | Action::ToggleZoom
        | Action::ToggleFloatPane
        | Action::Arrange { .. }
        | Action::SnapPane { .. }
        | Action::ToggleBroadcast { .. }
        | Action::StopBroadcast
        | Action::ToggleFleetDiff
        | Action::ToggleFlightRecorder
        | Action::OpenTmuxSession
        | Action::ToggleObserveMode
        | Action::ChangeFontSize { .. }
        | Action::PreviousPrompt
        | Action::NextPrompt
        | Action::CopyLastOutput
        | Action::FindInTerminal
        | Action::CopyMode
        | Action::QuickSelect
        | Action::SwapPaneNext
        | Action::SwapPanePrev
        | Action::RotateSplit
        | Action::EqualizeSplits
        | Action::TogglePinTab
        | Action::ToggleVerticalTabs
        | Action::ToggleLogging
        | Action::OpenLogFolder
        | Action::ToggleAsciinemaRecord
        | Action::ClearScrollback
        | Action::RunQuickCommand { .. }
        | Action::SendText { .. }
        | Action::OpenBookmark { .. }
        | Action::Reconnect
        | Action::ReconnectFresh
        | Action::OpenFiles
        | Action::OpenFilesPane
        | Action::ToggleTransfers
        | Action::FilesArrangement
        | Action::FilesFollowTerminal
        | Action::FilesGoTerminalFolder
        | Action::SerialToggleDtr
        | Action::SerialToggleRts
        | Action::SerialSendBreak
        | Action::SerialBaudUp
        | Action::SerialBaudDown
        | Action::SerialToggleHexView
        | Action::SerialToggleTimestamps
        | Action::SerialResetCounters
        | Action::SerialSendHex
        | Action::TelnetDetails
        | Action::DismissNotices
        | Action::NoticeHistory
        | Action::ToggleSidebar
        | Action::ToggleQuickCommands
        | Action::FocusSidebar
        | Action::FocusSearch
        | Action::FocusPanel { .. }
        | Action::CyclePanelTab { .. }
        | Action::LockVault
        | Action::CancelKeychainWait
        | Action::NewWindow
        | Action::CommandPalette
        | Action::CustomizeToolbar
        | Action::ToggleToolbar
        | Action::Quit
        | Action::CheckForUpdates
        | Action::ToggleAiAssistant
        | Action::ToggleWidgets => false,
    }
}

/// Whether the action is a pure keyboard move (editing or navigation: step to the next tab or
/// panel, jump to a numbered tab, focus a pane or the sidebar, quit) that needs no button. The
/// owner's rule: only these may lack a visible way in; a Settings page is not a way in. Exhaustive
/// on purpose. Used by the UI guard tests.
#[cfg(test)]
pub fn keyboard_only(a: &Action) -> bool {
    match a {
        Action::CycleTab { .. }
        | Action::SwitchToTab { .. }
        | Action::FocusPane { .. }
        | Action::FocusPanel { .. }
        | Action::CyclePanelTab { .. }
        | Action::FocusSidebar
        | Action::Quit => true,
        Action::NewTab
        | Action::ToggleVisor
        | Action::MoveTabToNewWindow
        | Action::SplitWithTab
        | Action::NewTabWithShell
        | Action::CloseTab
        | Action::ReopenClosedTab
        | Action::MoveTab { .. }
        | Action::NextTmuxWindow
        | Action::PreviousTmuxWindow
        | Action::RenameTab
        | Action::SaveLayout
        | Action::OpenLayout { .. }
        | Action::SplitPane { .. }
        | Action::SplitPaneLocal { .. }
        | Action::ClosePane
        | Action::DetachPane
        | Action::ResizePane { .. }
        | Action::ToggleZoom
        | Action::ToggleFloatPane
        | Action::Arrange { .. }
        | Action::SnapPane { .. }
        | Action::ToggleBroadcast { .. }
        | Action::StopBroadcast
        | Action::ToggleFleetDiff
        | Action::ToggleFlightRecorder
        | Action::OpenTmuxSession
        | Action::ToggleObserveMode
        | Action::ChangeFontSize { .. }
        | Action::PreviousPrompt
        | Action::NextPrompt
        | Action::CopyLastOutput
        | Action::FindInTerminal
        | Action::SearchAllTabs
        | Action::CopyMode
        | Action::QuickSelect
        | Action::SwapPaneNext
        | Action::SwapPanePrev
        | Action::RotateSplit
        | Action::EqualizeSplits
        | Action::TogglePinTab
        | Action::AssignTabGroup
        | Action::ToggleVerticalTabs
        | Action::ShowShellIntegration
        | Action::ToggleLogging
        | Action::OpenLogFolder
        | Action::ToggleAsciinemaRecord
        | Action::ExportAsciinema
        | Action::OpenCastReplay
        | Action::ClearScrollback
        | Action::SaveOutputText
        | Action::RunQuickCommand { .. }
        | Action::SendText { .. }
        | Action::ManageTriggers
        | Action::InbandSendFile
        | Action::InbandReceiveFile
        | Action::QuickConnect
        | Action::OpenBookmark { .. }
        | Action::Reconnect
        | Action::ReconnectFresh
        | Action::OpenFiles
        | Action::OpenFilesPane
        | Action::ToggleTransfers
        | Action::PortForwards
        | Action::FilesArrangement
        | Action::FilesFollowTerminal
        | Action::FilesGoTerminalFolder
        | Action::SerialToggleDtr
        | Action::SerialToggleRts
        | Action::SerialSendBreak
        | Action::SerialBaudUp
        | Action::SerialBaudDown
        | Action::SerialToggleHexView
        | Action::SerialToggleTimestamps
        | Action::SerialResetCounters
        | Action::SerialSendHex
        | Action::SerialSendFile
        | Action::TelnetDetails
        | Action::DismissNotices
        | Action::NoticeHistory
        | Action::Containers
        | Action::DiscoverHosts
        | Action::MultiHostRunner
        | Action::ToggleSidebar
        | Action::ToggleQuickCommands
        | Action::FocusSearch
        | Action::NewBookmark
        | Action::NewGroup
        | Action::Secrets
        | Action::ManageKnownHosts
        | Action::LockVault
        | Action::CancelKeychainWait
        | Action::ImportExport
        | Action::ImportBookmarks
        | Action::SyncNow
        | Action::GenerateSshKey
        | Action::ImportSshConfig
        | Action::Settings
        | Action::NewWindow
        | Action::CommandPalette
        | Action::Themes
        | Action::CustomizeToolbar
        | Action::ToggleToolbar
        | Action::CheckForUpdates
        | Action::OpenProfiles
        | Action::ReportProblem
        | Action::ShowShortcuts
        | Action::ShowAbout
        | Action::ToggleAiAssistant
        | Action::ToggleWidgets
        | Action::ManageMcpServers
        | Action::McpBridgeActivity => false,
    }
}
/// One line of the sheet: what the action is called and the keys that run it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub action: Action,
    pub title: String,
    /// All chords bound to the action, as shown ("Ctrl+Shift+T"), in binding order.
    pub keys: Vec<String>,
    /// A key of this action is also bound to another action: neither runs.
    pub conflict: bool,
}

/// The text added to a row that is in a conflict.
pub const CONFLICT_NOTE: &str = "(conflict: does nothing)";

/// An area with its rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub group: Group,
    pub rows: Vec<Row>,
}

/// The sheet for the keymap as it is now: only actions that have a key (an unbound action is
/// reached through the palette and the menus), grouped by area, rows in the keymap's order, areas
/// with nothing left after the filter left out. `query` is split into words; every word must occur
/// in the action's title, in one of its keys or in the area's name (case ignored).
pub fn sections(km: &Keymap, query: &str) -> Vec<Section> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut out: Vec<Section> = Group::ORDER
        .iter()
        .map(|g| Section {
            group: *g,
            rows: Vec::new(),
        })
        .collect();
    let conflicted: HashSet<Action> = km
        .conflicts()
        .into_iter()
        .flat_map(|(a, b, _)| [a, b])
        .collect();
    for a in km.rows() {
        let keys: Vec<String> = km.chords(&a).iter().map(|c| c.pretty()).collect();
        if keys.is_empty() {
            continue;
        }
        let group = group_of(&a);
        let title = a.title();
        let hay = format!("{} {} {}", title, keys.join(" "), group.title()).to_lowercase();
        if !words.iter().all(|w| hay.contains(w.as_str())) {
            continue;
        }
        if let Some(s) = out.iter_mut().find(|s| s.group == group) {
            s.rows.push(Row {
                conflict: conflicted.contains(&a),
                title,
                keys,
                action: a,
            });
        }
    }
    out.retain(|s| !s.rows.is_empty());
    out
}

pub use crate::actions::action_tip;

/// What the About dialog needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AboutInfo {
    pub version: String,
    pub commit: Option<String>,
    /// The channel a check goes to now.
    pub channel: Channel,
    /// What the setting says (`Follow`: the channel follows this build).
    pub choice: UpdateChannel,
    /// Seconds since the epoch of the last completed check.
    pub last_check: Option<u64>,
    /// Does the automatic check run (updating on in this build, the setting on, not a temporary or
    /// test profile)?
    pub auto_checks: bool,
    pub now: u64,
}

/// The label of a channel.
pub fn channel_name(c: Channel) -> &'static str {
    match c {
        Channel::Stable => "Stable",
        Channel::ReleaseCandidates => "Release candidates",
    }
}

/// The rows of the About dialog as (label, value).
pub fn about_rows(i: &AboutInfo) -> Vec<(&'static str, String)> {
    let kind = crate::report::release_type(&i.version);
    let channel = match i.choice {
        UpdateChannel::Follow => format!("{} (follows this build)", channel_name(i.channel)),
        _ => channel_name(i.channel).to_string(),
    };
    vec![
        ("Version", format!("{} ({kind})", i.version)),
        (
            "Build",
            i.commit
                .clone()
                .unwrap_or_else(|| "commit not recorded in this build".into()),
        ),
        ("Update channel", channel),
        ("Last update check", last_check_line(i)),
    ]
}

/// The last-check line: when automatic checks are off it says so (a time that never changes would
/// suggest they run).
fn last_check_line(i: &AboutInfo) -> String {
    let when = crate::update::mark::last_check_text(i.now, i.last_check);
    match (i.auto_checks, i.last_check) {
        (true, _) => when,
        (false, None) => "Automatic checks are off".into(),
        (false, Some(_)) => format!("Automatic checks are off (last check {when})"),
    }
}

/// The About rows as plain text (what Copy puts on the clipboard).
pub fn about_text(i: &AboutInfo) -> String {
    about_rows(i)
        .into_iter()
        .map(|(l, v)| format!("{l}: {v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::tip;
    use std::collections::BTreeMap;

    fn default_map() -> Keymap {
        Keymap::from_overrides(&BTreeMap::new())
    }

    fn find<'a>(s: &'a [Section], a: &Action) -> Option<&'a Row> {
        s.iter().flat_map(|s| &s.rows).find(|r| &r.action == a)
    }

    #[test]
    fn the_sheet_is_grouped_in_a_fixed_order_and_holds_only_bound_actions() {
        let s = sections(&default_map(), "");
        let order: Vec<Group> = s.iter().map(|s| s.group).collect();
        let mut sorted = order.clone();
        sorted.sort();
        assert_eq!(order, sorted, "areas come in their fixed order");
        assert!(s.iter().all(|s| !s.rows.is_empty()));
        assert!(
            s.iter().flat_map(|s| &s.rows).all(|r| !r.keys.is_empty()),
            "an unbound action is not on the sheet"
        );
        let new_tab = find(&s, &Action::NewTab).expect("new tab is bound by default");
        #[cfg(not(target_os = "macos"))]
        assert_eq!(new_tab.keys, vec!["Ctrl+Shift+T".to_string()]);
        #[cfg(target_os = "macos")]
        assert_eq!(
            new_tab.keys,
            vec!["Cmd+T".to_string(), "Ctrl+Shift+T".to_string()]
        );
        let new_win = find(&s, &Action::NewWindow).expect("new window is bound by default");
        assert_eq!(new_win.keys, vec!["Ctrl+Shift+N".to_string()]);
        let tabs = s.iter().find(|s| s.group == Group::Tabs).unwrap();
        assert!(tabs.rows.iter().any(|r| r.action == Action::NewTab));
        // Check for updates has no default key.
        assert!(find(&s, &Action::CheckForUpdates).is_none());
    }

    #[test]
    fn a_rebind_shows_the_new_key_and_not_the_old() {
        let mut o = BTreeMap::new();
        o.insert("new_tab".to_string(), "ctrl-alt-n".to_string());
        let km = Keymap::from_overrides(&o);
        let s = sections(&km, "");
        let r = find(&s, &Action::NewTab).unwrap();
        assert_eq!(r.keys, vec!["Ctrl+Alt+N".to_string()]);
        assert!(
            find(&sections(&km, "ctrl+shift+t"), &Action::NewTab).is_none(),
            "the old default key no longer finds it"
        );
    }

    #[test]
    fn a_user_bound_action_appears_in_its_area() {
        let mut o = BTreeMap::new();
        o.insert("check_for_updates".to_string(), "ctrl-alt-u".to_string());
        let s = sections(&Keymap::from_overrides(&o), "");
        let r = find(&s, &Action::CheckForUpdates).expect("bound by the user");
        assert_eq!(r.keys, vec!["Ctrl+Alt+U".to_string()]);
        let app = s.iter().find(|s| s.group == Group::Application).unwrap();
        assert!(app.rows.iter().any(|r| r.action == Action::CheckForUpdates));
    }

    #[test]
    fn the_filter_matches_title_keys_and_area_with_every_word() {
        let km = default_map();
        let by_title = sections(&km, "new local");
        assert!(find(&by_title, &Action::NewTab).is_some());
        assert!(find(&by_title, &Action::CloseTab).is_none());
        // Case is ignored; the key text is searched as shown.
        assert!(find(&sections(&km, "CTRL+SHIFT+T"), &Action::NewTab).is_some());
        // Words may be in different fields: a title word and a key word.
        assert!(find(&sections(&km, "tab ctrl"), &Action::NewTab).is_some());
        assert!(find(&sections(&km, "tab zzz"), &Action::NewTab).is_none());
        // The area name matches every row of the area.
        let panes = sections(&km, "panes");
        assert!(panes.iter().all(|s| s.group == Group::Panes));
        assert!(!panes.is_empty());
        // Nothing matches: no sections at all.
        assert!(sections(&km, "qqqq").is_empty());
        // Blank is the whole sheet.
        assert_eq!(sections(&km, "   "), sections(&km, ""));
    }

    #[test]
    fn two_actions_on_one_key_are_marked_as_a_conflict() {
        let mut o = BTreeMap::new();
        o.insert("new_tab".to_string(), "ctrl-alt-n".to_string());
        o.insert("close_tab".to_string(), "ctrl-alt-n".to_string());
        let km = Keymap::from_overrides(&o);
        let s = sections(&km, "");
        if let (Some(a), Some(b)) = (find(&s, &Action::NewTab), find(&s, &Action::CloseTab)) {
            assert!(a.conflict && b.conflict);
        } else {
            panic!("both rows are listed");
        }
        let other = find(&s, &Action::Settings).unwrap();
        assert!(!other.conflict);
        assert!(
            sections(&default_map(), "")
                .iter()
                .flat_map(|s| &s.rows)
                .all(|r| !r.conflict)
        );
    }

    #[test]
    fn the_sheet_has_its_own_key_and_f1_stays_free() {
        let s = sections(&default_map(), "");
        let r = find(&s, &Action::ShowShortcuts).expect("the sheet is bound");
        assert_eq!(
            r.keys,
            vec!["Ctrl+Shift+/".to_string(), "Ctrl+?".to_string()]
        );
        // Plain F1 is free (and Ctrl+Shift+F1 is unbound by default).
        let f1 = crate::actions::Chord::parse("f1").expect("chord");
        assert_eq!(default_map().lookup(&f1), None, "F1 is not bound");
    }

    #[test]
    fn tooltips_carry_the_shortcut_when_there_is_one() {
        assert_eq!(
            tip("New tab", Some("Ctrl+Shift+T")),
            "New tab (Ctrl+Shift+T)"
        );
        assert_eq!(tip("New tab", None), "New tab");
        assert_eq!(tip("New tab", Some("")), "New tab");
        let km = default_map();
        assert_eq!(
            action_tip(&km, "Settings", &Action::Settings),
            format!("Settings ({})", km.label(&Action::Settings).unwrap())
        );
        assert_eq!(
            action_tip(&km, "Check", &Action::CheckForUpdates),
            "Check",
            "no key, no parentheses"
        );
    }

    fn info() -> AboutInfo {
        AboutInfo {
            version: "0.1.0-rc.3".into(),
            commit: Some("0123456789ab".into()),
            channel: Channel::ReleaseCandidates,
            choice: UpdateChannel::Follow,
            last_check: Some(1_000),
            auto_checks: true,
            now: 1_000 + 3 * 3600,
        }
    }

    #[test]
    fn the_about_text_names_version_build_channel_and_last_check() {
        assert_eq!(
            about_text(&info()),
            "Version: 0.1.0-rc.3 (release candidate)\n\
             Build: 0123456789ab\n\
             Update channel: Release candidates (follows this build)\n\
             Last update check: 3 hours ago"
        );
    }

    #[test]
    fn the_about_text_says_when_things_are_missing() {
        let mut i = info();
        i.version = "0.2.0".into();
        i.commit = None;
        i.choice = UpdateChannel::Stable;
        i.channel = Channel::Stable;
        i.last_check = None;
        i.auto_checks = false;
        assert_eq!(
            about_text(&i),
            "Version: 0.2.0 (final release)\n\
             Build: commit not recorded in this build\n\
             Update channel: Stable\n\
             Last update check: Automatic checks are off"
        );
        i.last_check = Some(1_000);
        assert!(about_text(&i).ends_with("Automatic checks are off (last check 3 hours ago)"));
        i.auto_checks = true;
        i.last_check = None;
        assert!(about_text(&i).ends_with("Last update check: never"));
    }
}
