//! Small line icons drawn with paths (like the magnifier of the settings search), so they look the
//! same on every system: a font glyph may fall back to a colour emoji or read as another
//! platform's key. An icon is a list of line segments in a 16 x 16 box; the geometry is plain data
//! so a test can check it.

use gpui::{Canvas, Hsla, PathBuilder, Styled, canvas, point, px};

/// Side of the box every icon is drawn in, in pixels.
pub const SIZE: f32 = 16.0;

pub type Seg = ((f32, f32), (f32, f32));

/// A keyboard: the outline, two rows of keys and a space bar.
pub const KEYBOARD: &[Seg] = &[
    // outline
    ((1.0, 3.5), (15.0, 3.5)),
    ((15.0, 3.5), (15.0, 12.5)),
    ((15.0, 12.5), (1.0, 12.5)),
    ((1.0, 12.5), (1.0, 3.5)),
    // top row of keys
    ((3.5, 6.0), (4.5, 6.0)),
    ((6.5, 6.0), (7.5, 6.0)),
    ((9.5, 6.0), (10.5, 6.0)),
    ((12.0, 6.0), (13.0, 6.0)),
    // second row
    ((3.5, 8.5), (4.5, 8.5)),
    ((6.5, 8.5), (7.5, 8.5)),
    ((9.5, 8.5), (10.5, 8.5)),
    ((12.0, 8.5), (13.0, 8.5)),
    // space bar
    ((4.5, 10.8), (11.5, 10.8)),
];

/// The command palette: a window with a field on top and two rows of commands under it.
pub const PALETTE: &[Seg] = &[
    // outline
    ((1.5, 2.5), (14.5, 2.5)),
    ((14.5, 2.5), (14.5, 13.5)),
    ((14.5, 13.5), (1.5, 13.5)),
    ((1.5, 13.5), (1.5, 2.5)),
    // the field's underline
    ((1.5, 6.0), (14.5, 6.0)),
    // commands
    ((4.0, 8.5), (11.0, 8.5)),
    ((4.0, 11.0), (9.0, 11.0)),
];

/// Settings: a gear (a ring with eight teeth and a hub). Drawn, not the U+2699 character, which
/// Windows shows as a grey colour emoji whatever the text colour: it had too little contrast on
/// the light theme (rc.4 on-screen follow-up).
pub const GEAR: &[Seg] = &[
    // ring
    ((12.2, 9.8), (9.8, 12.2)),
    ((9.8, 12.2), (6.2, 12.2)),
    ((6.2, 12.2), (3.8, 9.8)),
    ((3.8, 9.8), (3.8, 6.2)),
    ((3.8, 6.2), (6.2, 3.8)),
    ((6.2, 3.8), (9.8, 3.8)),
    ((9.8, 3.8), (12.2, 6.2)),
    ((12.2, 6.2), (12.2, 9.8)),
    // teeth
    ((12.2, 8.0), (15.0, 8.0)),
    ((11.0, 11.0), (12.9, 12.9)),
    ((8.0, 12.2), (8.0, 15.0)),
    ((5.0, 11.0), (3.1, 12.9)),
    ((3.8, 8.0), (1.0, 8.0)),
    ((5.0, 5.0), (3.1, 3.1)),
    ((8.0, 3.8), (8.0, 1.0)),
    ((11.0, 5.0), (12.9, 3.1)),
    // hub
    ((9.8, 8.0), (8.9, 9.6)),
    ((8.9, 9.6), (7.1, 9.6)),
    ((7.1, 9.6), (6.2, 8.0)),
    ((6.2, 8.0), (7.1, 6.4)),
    ((7.1, 6.4), (8.9, 6.4)),
    ((8.9, 6.4), (9.8, 8.0)),
];

/// Up one folder: an arrow pointing up.
pub const UP: &[Seg] = &[
    ((8.0, 13.0), (8.0, 3.0)),
    ((8.0, 3.0), (4.0, 7.0)),
    ((8.0, 3.0), (12.0, 7.0)),
];

/// Read again: an open circle (eight chords) with an arrow head at its open end.
pub const REFRESH: &[Seg] = &[
    ((12.6, 5.5), (13.0, 8.0)),
    ((13.0, 8.0), (11.5, 11.5)),
    ((11.5, 11.5), (8.0, 13.0)),
    ((8.0, 13.0), (4.5, 11.5)),
    ((4.5, 11.5), (3.0, 8.0)),
    ((3.0, 8.0), (4.5, 4.5)),
    ((4.5, 4.5), (8.0, 3.0)),
    ((8.0, 3.0), (10.5, 3.6)),
    // the head
    ((12.6, 5.5), (12.8, 2.2)),
    ((12.6, 5.5), (9.4, 5.2)),
];

/// The home folder: a house.
pub const HOME: &[Seg] = &[
    ((2.0, 8.0), (8.0, 2.5)),
    ((8.0, 2.5), (14.0, 8.0)),
    ((3.5, 7.0), (3.5, 13.5)),
    ((3.5, 13.5), (12.5, 13.5)),
    ((12.5, 13.5), (12.5, 7.0)),
    ((6.5, 13.5), (6.5, 9.5)),
    ((6.5, 9.5), (9.5, 9.5)),
    ((9.5, 9.5), (9.5, 13.5)),
];

/// Upload: an arrow up out of a tray.
pub const UPLOAD: &[Seg] = &[
    ((8.0, 10.5), (8.0, 2.0)),
    ((8.0, 2.0), (4.5, 5.5)),
    ((8.0, 2.0), (11.5, 5.5)),
    ((2.5, 10.0), (2.5, 14.0)),
    ((2.5, 14.0), (13.5, 14.0)),
    ((13.5, 14.0), (13.5, 10.0)),
];

/// Download: an arrow down into a tray.
pub const DOWNLOAD: &[Seg] = &[
    ((8.0, 2.0), (8.0, 10.5)),
    ((8.0, 10.5), (4.5, 7.0)),
    ((8.0, 10.5), (11.5, 7.0)),
    ((2.5, 10.0), (2.5, 14.0)),
    ((2.5, 14.0), (13.5, 14.0)),
    ((13.5, 14.0), (13.5, 10.0)),
];

/// New folder: a folder with a plus.
pub const NEW_FOLDER: &[Seg] = &[
    ((1.5, 3.5), (6.0, 3.5)),
    ((6.0, 3.5), (7.5, 5.0)),
    ((7.5, 5.0), (14.5, 5.0)),
    ((14.5, 5.0), (14.5, 13.5)),
    ((14.5, 13.5), (1.5, 13.5)),
    ((1.5, 13.5), (1.5, 3.5)),
    ((8.0, 7.0), (8.0, 11.5)),
    ((5.75, 9.25), (10.25, 9.25)),
];

/// Compare & sync: two opposing horizontal arrows.
pub const COMPARE_SYNC: &[Seg] = &[
    // top arrow pointing right
    ((2.5, 5.5), (13.5, 5.5)),
    ((13.5, 5.5), (10.5, 2.5)),
    ((13.5, 5.5), (10.5, 8.5)),
    // bottom arrow pointing left
    ((13.5, 10.5), (2.5, 10.5)),
    ((2.5, 10.5), (5.5, 7.5)),
    ((2.5, 10.5), (5.5, 13.5)),
];

/// The terminal bell (the activity mark of a tab whose program rang it): a dome, its rim, the
/// clapper under it and the loop on top.
pub const BELL: &[Seg] = &[
    ((4.0, 11.0), (4.0, 7.5)),
    ((4.0, 7.5), (5.2, 4.6)),
    ((5.2, 4.6), (8.0, 3.2)),
    ((8.0, 3.2), (10.8, 4.6)),
    ((10.8, 4.6), (12.0, 7.5)),
    ((12.0, 7.5), (12.0, 11.0)),
    ((2.5, 11.5), (13.5, 11.5)),
    ((6.8, 13.8), (9.2, 13.8)),
    ((8.0, 3.2), (8.0, 1.6)),
];

/// More commands: three dots.
pub const MORE: &[Seg] = &[
    ((3.0, 8.0), (4.4, 8.0)),
    ((7.3, 8.0), (8.7, 8.0)),
    ((11.6, 8.0), (13.0, 8.0)),
];

/// The app menu: three bars (the tab bar's menu button; "More" is the three dots).
pub const MENU: &[Seg] = &[
    ((3.0, 4.5), (13.0, 4.5)),
    ((3.0, 8.0), (13.0, 8.0)),
    ((3.0, 11.5), (13.0, 11.5)),
];

/// Window caption button: Minimize (horizontal bar).
pub const WIN_MINIMIZE: &[Seg] = &[((3.0, 8.0), (13.0, 8.0))];

/// Window caption button: Maximize (square outline).
pub const WIN_MAXIMIZE: &[Seg] = &[
    ((3.5, 3.5), (12.5, 3.5)),
    ((12.5, 3.5), (12.5, 12.5)),
    ((12.5, 12.5), (3.5, 12.5)),
    ((3.5, 12.5), (3.5, 3.5)),
];

/// Window caption button: Restore (two overlapping squares).
pub const WIN_RESTORE: &[Seg] = &[
    // Front square
    ((3.0, 5.5), (10.5, 5.5)),
    ((10.5, 5.5), (10.5, 13.0)),
    ((10.5, 13.0), (3.0, 13.0)),
    ((3.0, 13.0), (3.0, 5.5)),
    // Back square (top and right edges)
    ((5.5, 5.5), (5.5, 3.0)),
    ((5.5, 3.0), (13.0, 3.0)),
    ((13.0, 3.0), (13.0, 10.5)),
    ((13.0, 10.5), (10.5, 10.5)),
];

/// Window caption button: Close (X).
pub const WIN_CLOSE: &[Seg] = &[((3.5, 3.5), (12.5, 12.5)), ((12.5, 3.5), (3.5, 12.5))];

/// Plus: new tab / add.
pub const NEW_TAB: &[Seg] = &[((8.0, 3.0), (8.0, 13.0)), ((3.0, 8.0), (13.0, 8.0))];

/// Lightning bolt: quick connect.
pub const QUICK_CONNECT: &[Seg] = &[
    ((9.0, 1.5), (4.0, 8.5)),
    ((4.0, 8.5), (8.5, 8.5)),
    ((8.5, 8.5), (7.0, 14.5)),
    ((7.0, 14.5), (12.0, 7.5)),
    ((12.0, 7.5), (7.5, 7.5)),
    ((7.5, 7.5), (9.0, 1.5)),
];

/// Split pane right: rectangle with vertical divider.
pub const SPLIT_RIGHT: &[Seg] = &[
    ((2.0, 3.0), (14.0, 3.0)),
    ((14.0, 3.0), (14.0, 13.0)),
    ((14.0, 13.0), (2.0, 13.0)),
    ((2.0, 13.0), (2.0, 3.0)),
    ((8.0, 3.0), (8.0, 13.0)),
];

/// Split pane down: rectangle with horizontal divider.
pub const SPLIT_DOWN: &[Seg] = &[
    ((2.0, 3.0), (14.0, 3.0)),
    ((14.0, 3.0), (14.0, 13.0)),
    ((14.0, 13.0), (2.0, 13.0)),
    ((2.0, 13.0), (2.0, 3.0)),
    ((2.0, 8.0), (14.0, 8.0)),
];

/// Files: folder outline.
pub const FILES: &[Seg] = &[
    ((1.5, 3.5), (6.0, 3.5)),
    ((6.0, 3.5), (7.5, 5.0)),
    ((7.5, 5.0), (14.5, 5.0)),
    ((14.5, 5.0), (14.5, 13.5)),
    ((14.5, 13.5), (1.5, 13.5)),
    ((1.5, 13.5), (1.5, 3.5)),
];

/// Files as a pane: the folder with the pane divider through it.
pub const FILES_PANE: &[Seg] = &[
    ((1.5, 3.5), (6.0, 3.5)),
    ((6.0, 3.5), (7.5, 5.0)),
    ((7.5, 5.0), (14.5, 5.0)),
    ((14.5, 5.0), (14.5, 13.5)),
    ((14.5, 13.5), (1.5, 13.5)),
    ((1.5, 13.5), (1.5, 3.5)),
    ((8.0, 5.0), (8.0, 13.5)),
];

/// This computer (the left panel's local browser): a monitor on a stand.
pub const LOCAL_COMPUTER: &[Seg] = &[
    ((1.5, 2.5), (14.5, 2.5)),
    ((14.5, 2.5), (14.5, 10.5)),
    ((14.5, 10.5), (1.5, 10.5)),
    ((1.5, 10.5), (1.5, 2.5)),
    ((8.0, 10.5), (8.0, 13.0)),
    ((4.5, 13.5), (11.5, 13.5)),
];

/// Find: magnifier glass.
pub const FIND: &[Seg] = &[
    ((4.5, 6.5), (6.5, 4.5)),
    ((6.5, 4.5), (9.0, 4.5)),
    ((9.0, 4.5), (10.5, 6.5)),
    ((10.5, 6.5), (10.5, 9.0)),
    ((10.5, 9.0), (8.5, 10.5)),
    ((8.5, 10.5), (6.0, 10.5)),
    ((6.0, 10.5), (4.5, 8.5)),
    ((4.5, 8.5), (4.5, 6.5)),
    ((10.0, 10.0), (13.8, 13.8)),
];

/// Terminal prompt box.
pub const TERMINAL: &[Seg] = &[
    ((2.0, 3.0), (14.0, 3.0)),
    ((14.0, 3.0), (14.0, 13.0)),
    ((14.0, 13.0), (2.0, 13.0)),
    ((2.0, 13.0), (2.0, 3.0)),
    ((4.2, 6.0), (6.8, 8.0)),
    ((6.8, 8.0), (4.2, 10.0)),
    ((8.0, 10.0), (11.5, 10.0)),
];

/// Broadcast antenna and waves.
pub const BROADCAST: &[Seg] = &[
    ((8.0, 6.0), (8.0, 14.0)),
    ((6.0, 14.0), (10.0, 14.0)),
    ((5.0, 4.0), (3.5, 6.5)),
    ((3.5, 6.5), (5.0, 9.0)),
    ((11.0, 4.0), (12.5, 6.5)),
    ((12.5, 6.5), (11.0, 9.0)),
    ((7.2, 5.2), (8.8, 6.8)),
];

/// Record circle ring.
pub const RECORD: &[Seg] = &[
    ((8.0, 3.5), (11.2, 4.8)),
    ((11.2, 4.8), (12.5, 8.0)),
    ((12.5, 8.0), (11.2, 11.2)),
    ((11.2, 11.2), (8.0, 12.5)),
    ((8.0, 12.5), (4.8, 11.2)),
    ((4.8, 11.2), (3.5, 8.0)),
    ((3.5, 8.0), (4.8, 4.8)),
    ((4.8, 4.8), (8.0, 3.5)),
];

/// New window: a window outline with a title bar and a plus inside.
pub const NEW_WINDOW: &[Seg] = &[
    ((1.5, 2.5), (14.5, 2.5)),
    ((14.5, 2.5), (14.5, 13.5)),
    ((14.5, 13.5), (1.5, 13.5)),
    ((1.5, 13.5), (1.5, 2.5)),
    ((1.5, 5.5), (14.5, 5.5)),
    ((8.0, 7.2), (8.0, 11.8)),
    ((5.7, 9.5), (10.3, 9.5)),
];

/// Zoom / expand corners.
pub const ZOOM: &[Seg] = &[
    ((2.5, 6.0), (2.5, 2.5)),
    ((2.5, 2.5), (6.0, 2.5)),
    ((10.0, 2.5), (13.5, 2.5)),
    ((13.5, 2.5), (13.5, 6.0)),
    ((13.5, 10.0), (13.5, 13.5)),
    ((13.5, 13.5), (10.0, 13.5)),
    ((6.0, 13.5), (2.5, 13.5)),
    ((2.5, 13.5), (2.5, 10.0)),
];

/// Zoom / expand pane: outward corners.
pub const PANE_ZOOM: &[Seg] = ZOOM;

/// Close X.
pub const CLOSE: &[Seg] = &[((4.0, 4.0), (12.0, 12.0)), ((12.0, 4.0), (4.0, 12.0))];

/// Down chevron for dropdown menus.
pub const CHEVRON_DOWN: &[Seg] = &[((4.5, 6.5), (8.0, 10.0)), ((8.0, 10.0), (11.5, 6.5))];

/// Send paper plane.
pub const SEND_TEXT: &[Seg] = &[
    ((2.0, 8.0), (14.0, 3.0)),
    ((14.0, 3.0), (10.0, 13.0)),
    ((10.0, 13.0), (7.5, 9.2)),
    ((7.5, 9.2), (2.0, 8.0)),
    ((7.5, 9.2), (14.0, 3.0)),
];

/// Bookmark ribbon.
pub const BOOKMARK: &[Seg] = &[
    ((4.0, 2.5), (12.0, 2.5)),
    ((12.0, 2.5), (12.0, 13.5)),
    ((12.0, 13.5), (8.0, 10.2)),
    ((8.0, 10.2), (4.0, 13.5)),
    ((4.0, 13.5), (4.0, 2.5)),
];

/// Padlock.
pub const LOCK: &[Seg] = &[
    ((3.5, 7.5), (12.5, 7.5)),
    ((12.5, 7.5), (12.5, 13.5)),
    ((12.5, 13.5), (3.5, 13.5)),
    ((3.5, 13.5), (3.5, 7.5)),
    ((5.5, 7.5), (5.5, 5.0)),
    ((5.5, 5.0), (6.5, 3.2)),
    ((6.5, 3.2), (9.5, 3.2)),
    ((9.5, 3.2), (10.5, 5.0)),
    ((10.5, 5.0), (10.5, 7.5)),
];

/// Sidebar box.
pub const SIDEBAR: &[Seg] = &[
    ((2.0, 3.0), (14.0, 3.0)),
    ((14.0, 3.0), (14.0, 13.0)),
    ((14.0, 13.0), (2.0, 13.0)),
    ((2.0, 13.0), (2.0, 3.0)),
    ((6.0, 3.0), (6.0, 13.0)),
];

/// Drag handle grip ticks.
pub const GRIP: &[Seg] = &[
    ((6.0, 4.0), (6.0, 5.2)),
    ((6.0, 7.4), (6.0, 8.6)),
    ((6.0, 10.8), (6.0, 12.0)),
    ((10.0, 4.0), (10.0, 5.2)),
    ((10.0, 7.4), (10.0, 8.6)),
    ((10.0, 10.8), (10.0, 12.0)),
];

/// All toolbar-selectable icons: `(id, label, segments)`.
pub const ICON_CHOICES: &[(&str, &str, &[Seg])] = &[
    ("terminal", "Terminal", TERMINAL),
    ("new_tab", "New tab", NEW_TAB),
    ("quick_connect", "Quick connect", QUICK_CONNECT),
    ("split_right", "Split right", SPLIT_RIGHT),
    ("split_down", "Split down", SPLIT_DOWN),
    ("files", "Files", FILES),
    ("files_pane", "Files pane", FILES_PANE),
    ("find", "Find", FIND),
    ("send_text", "Send text", SEND_TEXT),
    ("bookmark", "Bookmark", BOOKMARK),
    ("broadcast", "Broadcast", BROADCAST),
    ("record", "Record", RECORD),
    ("zoom", "Zoom", ZOOM),
    ("sidebar", "Sidebar", SIDEBAR),
    ("lock", "Lock", LOCK),
    ("settings", "Settings", GEAR),
    ("palette", "Palette", PALETTE),
    ("keyboard", "Keyboard", KEYBOARD),
    ("refresh", "Reconnect", REFRESH),
    ("quick_cmd", "Quick commands", QUICK_CMD),
    ("close", "Close", CLOSE),
    ("more", "More", MORE),
];

/// Look up an icon's segments by its persisted identifier.
pub fn icon_by_id(id: &str) -> Option<&'static [Seg]> {
    ICON_CHOICES
        .iter()
        .find(|(k, _, _)| *k == id)
        .map(|(_, _, segs)| *segs)
}

/// Default icon id for an action when the toolbar item specifies `icon: None`.
pub fn default_icon_for_action(action: &crate::actions::Action) -> &'static str {
    use crate::actions::Action;
    use crate::ui::tiles::SplitDirection;
    match action {
        Action::NewTab | Action::ReopenClosedTab => "new_tab",
        Action::CloseTab | Action::ClosePane => "close",
        Action::QuickConnect => "quick_connect",
        Action::SplitPane { direction } | Action::SplitPaneLocal { direction } => match direction {
            SplitDirection::Down => "split_down",
            _ => "split_right",
        },
        Action::OpenFilesPane => "files_pane",
        Action::OpenFiles
        | Action::FilesArrangement
        | Action::FilesFollowTerminal
        | Action::FilesGoTerminalFolder
        | Action::ToggleTransfers => "files",
        Action::FindInTerminal | Action::FocusSearch | Action::QuickSelect => "find",
        Action::Settings | Action::OpenProfiles | Action::Themes => "settings",
        Action::CommandPalette => "palette",
        Action::ToggleSidebar
        | Action::FocusSidebar
        | Action::FocusPanel { .. }
        | Action::CyclePanelTab { .. } => "sidebar",
        Action::ToggleBroadcast { .. } | Action::StopBroadcast => "broadcast",
        Action::ToggleLogging | Action::ToggleAsciinemaRecord | Action::OpenCastReplay => "record",
        Action::ToggleZoom | Action::ToggleVisor => "zoom",
        Action::Reconnect | Action::ReconnectFresh => "refresh",
        Action::LockVault | Action::Secrets => "lock",
        Action::OpenBookmark { .. } => "bookmark",
        Action::SendText { .. } | Action::RunQuickCommand { .. } => "send_text",
        Action::ToggleQuickCommands => "quick_cmd",
        Action::ToggleFlightRecorder => "record",
        Action::ShowShortcuts | Action::CopyMode => "keyboard",
        _ => "terminal",
    }
}

/// Quick commands: a prompt chevron `>_` inside a rounded frame.
pub const QUICK_CMD: &[Seg] = &[
    // chevron `>`
    ((3.0, 4.5), (7.5, 8.0)),
    ((7.5, 8.0), (3.0, 11.5)),
    // underscore `_`
    ((8.5, 11.5), (13.5, 11.5)),
];

/// Recent: a clock face (an eight-sided ring with two hands).
pub const RECENT: &[Seg] = &[
    ((8.0, 2.0), (12.2, 3.8)),
    ((12.2, 3.8), (14.0, 8.0)),
    ((14.0, 8.0), (12.2, 12.2)),
    ((12.2, 12.2), (8.0, 14.0)),
    ((8.0, 14.0), (3.8, 12.2)),
    ((3.8, 12.2), (2.0, 8.0)),
    ((2.0, 8.0), (3.8, 3.8)),
    ((3.8, 3.8), (8.0, 2.0)),
    ((8.0, 8.0), (8.0, 5.0)),
    ((8.0, 8.0), (10.5, 9.5)),
];

/// Transfers: an arrow up beside an arrow down.
pub const TRANSFERS: &[Seg] = &[
    ((5.0, 13.0), (5.0, 3.0)),
    ((5.0, 3.0), (3.0, 5.5)),
    ((5.0, 3.0), (7.0, 5.5)),
    ((11.0, 3.0), (11.0, 13.0)),
    ((11.0, 13.0), (9.0, 10.5)),
    ((11.0, 13.0), (13.0, 10.5)),
];

/// Close pane: small X.
pub const PANE_CLOSE: &[Seg] = &[((3.5, 3.5), (12.5, 12.5)), ((12.5, 3.5), (3.5, 12.5))];

/// Pushpin: pin or unpin a remote folder.
pub const PIN: &[Seg] = &[
    ((5.5, 2.5), (10.5, 2.5)),
    ((6.5, 2.5), (6.0, 7.5)),
    ((9.5, 2.5), (10.0, 7.5)),
    ((3.5, 8.5), (12.5, 8.5)),
    ((6.0, 7.5), (3.5, 8.5)),
    ((10.0, 7.5), (12.5, 8.5)),
    ((8.0, 8.5), (8.0, 14.0)),
];

/// Quick preview: an eye outline with a pupil.
pub const PREVIEW: &[Seg] = &[
    // upper lid
    ((1.5, 8.0), (4.5, 4.5)),
    ((4.5, 4.5), (8.0, 3.5)),
    ((8.0, 3.5), (11.5, 4.5)),
    ((11.5, 4.5), (14.5, 8.0)),
    // lower lid
    ((14.5, 8.0), (11.5, 11.5)),
    ((11.5, 11.5), (8.0, 12.5)),
    ((8.0, 12.5), (4.5, 11.5)),
    ((4.5, 11.5), (1.5, 8.0)),
    // pupil diamond
    ((8.0, 6.2), (9.8, 8.0)),
    ((9.8, 8.0), (8.0, 9.8)),
    ((8.0, 9.8), (6.2, 8.0)),
    ((6.2, 8.0), (8.0, 6.2)),
];

/// An icon of `segs` in `color`, 16 x 16 pixels.
pub fn icon(segs: &'static [Seg], color: Hsla) -> Canvas<()> {
    icon_sized(segs, color, SIZE)
}

/// An icon of `segs` in `color`, scaled to `size` x `size` pixels.
pub fn icon_sized(segs: &'static [Seg], color: Hsla, size: f32) -> Canvas<()> {
    let scale = size / SIZE;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let o = bounds.origin;
            for ((x0, y0), (x1, y1)) in segs {
                let mut b = PathBuilder::stroke(px(1.3));
                b.move_to(point(o.x + px(*x0 * scale), o.y + px(*y0 * scale)));
                b.line_to(point(o.x + px(*x1 * scale), o.y + px(*y1 * scale)));
                if let Ok(path) = b.build() {
                    window.paint_path(path, color);
                }
            }
        },
    )
    .w(px(size))
    .h(px(size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_segment_is_inside_the_box_and_not_a_point() {
        for (name, segs) in [
            ("keyboard", KEYBOARD),
            ("palette", PALETTE),
            ("up", UP),
            ("refresh", REFRESH),
            ("home", HOME),
            ("upload", UPLOAD),
            ("download", DOWNLOAD),
            ("new folder", NEW_FOLDER),
            ("compare sync", COMPARE_SYNC),
            ("more", MORE),
            ("menu", MENU),
            ("quick_cmd", QUICK_CMD),
            ("recent", RECENT),
            ("transfers", TRANSFERS),
            ("new window", NEW_WINDOW),
            ("pane zoom", PANE_ZOOM),
            ("pane close", PANE_CLOSE),
            ("gear", GEAR),
            ("bell", BELL),
            ("win_minimize", WIN_MINIMIZE),
            ("win_maximize", WIN_MAXIMIZE),
            ("win_restore", WIN_RESTORE),
            ("win_close", WIN_CLOSE),
            ("new tab", NEW_TAB),
            ("quick connect", QUICK_CONNECT),
            ("split right", SPLIT_RIGHT),
            ("split down", SPLIT_DOWN),
            ("files", FILES),
            ("files pane", FILES_PANE),
            ("find", FIND),
            ("terminal", TERMINAL),
            ("broadcast", BROADCAST),
            ("record", RECORD),
            ("zoom", ZOOM),
            ("close", CLOSE),
            ("chevron down", CHEVRON_DOWN),
            ("send text", SEND_TEXT),
            ("bookmark", BOOKMARK),
            ("lock", LOCK),
            ("sidebar", SIDEBAR),
            ("grip", GRIP),
            ("pin", PIN),
            ("preview", PREVIEW),
        ] {
            assert!(!segs.is_empty());
            for ((x0, y0), (x1, y1)) in segs {
                for v in [x0, y0, x1, y1] {
                    assert!((0.0..=SIZE).contains(v), "{name}: {v}");
                }
                assert!(x0 != x1 || y0 != y1, "{name}: a point");
            }
        }
        for (id, label, _) in ICON_CHOICES {
            assert!(!label.is_empty(), "{id}");
            assert!(icon_by_id(id).is_some(), "{id}");
        }
    }

    #[test]
    fn default_toolbar_item_icons_are_all_recognized() {
        for item in nekoterm_store::toolbar::default_items() {
            match item.kind {
                nekoterm_store::toolbar::ToolbarItemKind::Button { icon: Some(ic), .. }
                | nekoterm_store::toolbar::ToolbarItemKind::Menu { icon: Some(ic), .. } => {
                    assert!(
                        icon_by_id(&ic).is_some(),
                        "default toolbar item {} references unknown icon {ic:?}",
                        item.id
                    );
                }
                _ => {}
            }
        }
    }
}
