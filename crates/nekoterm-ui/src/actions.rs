//! The app's actions and their keyboard shortcuts. Defaults live here; the user's overrides
//! come from the store setting `keybindings` (action text -> chord string, see below).
//! Chords look like `ctrl-shift-t`. Parsing, printing, resolution, conflict detection and
//! validation are pure functions so they are unit tested.
//!
//! # Actions with arguments
//!
//! An [`Action`] is a kind plus typed arguments (`SwitchToTab { index: 3 }`). [`KINDS`] is the
//! one table describing each kind: id, title template, argument schema ([`ArgSpec`]: name,
//! [`ArgType`], default) and, for kinds with a fixed set of useful instances, named
//! [`Preset`]s (id, title, fixed arguments, default chords).
//!
//! `Root::run_action` is the single place an action runs. The pane actions (`split_pane`,
//! `split_pane_local`, `close_pane`, `focus_pane`, `resize_pane`, `toggle_zoom`) act on the
//! active pane of the active tab; their direction arguments are `Choice` words.
//!
//! A retired id (an action that was dropped, see [`RETIRED`]) still parses, as the action that
//! replaced it, so a stored or imported binding for it keeps working.
//!
//! Adding a kind takes four things, and the compiler or a test refuses to build without each:
//! an [`Action`] variant, its row in [`KINDS`], its arm in `Action::parts` and its arm in
//! `build` (the compiler enforces the `parts` arm because the match is exhaustive; the test
//! `every_variant_has_a_kinds_row_a_parts_arm_and_a_build_arm` enforces the others). A `Choice`
//! argument keeps its words and values in one table (`DIRECTIONS`, `FONT_CHANGES`) that both
//! directions read; a test checks that the table and the schema list the same words.
//!
//! A kind with `external: true` does something beyond the window (opens a bookmark: a local
//! program or a remote host). A binding for it never runs from the keyboard before the user has
//! confirmed that binding once; see `binding_trust`.
//!
//! **Any future action that sends text to a session, runs a snippet, opens a URL or starts
//! anything must be marked `external`.** Every [`Action`] variant is classified in the exhaustive
//! match of the test `every_action_kind_has_an_explicit_external_decision`: a new variant does not
//! compile there until someone decides, and the test checks the decision against the
//! [`KINDS`] flag.
//!
//! # Text form (stored keybindings, later the toolbar)
//!
//! * `id` for an action without arguments: `new_tab`, `quit`. These are exactly the ids stored
//!   before arguments existed, so old settings load unchanged.
//! * `kind:name=value,name=value` for arguments: `switch_to_tab:index=3`,
//!   `open_bookmark:id=0b7f%2C1`. Names come from the kind's schema, in any order when
//!   parsing, in schema order when printing; an argument with a default may be left out when
//!   parsing and is always printed. Values are percent-encoded: every byte outside
//!   `A-Z a-z 0-9 . _ ~ -` is written `%XX`, so `, = : %` never occur raw inside a value.
//!   The parser is strict: a raw byte outside that set is an error (not "tolerated"), `%` needs
//!   exactly two hex digits (`%+1` is refused), whitespace around the text is an error, and an
//!   integer must be written canonically (`3`, not `03` or `+3`). Hex digits may be either case
//!   and an unnecessary escape (`%61` for `a`) is accepted and read as the same value.
//! * A preset prints as its own id (`next_tab`), so `cycle_tab:direction=next` parses to the
//!   same action and prints back as `next_tab`. Print then parse always gives the same action.
//!
//! Arguments are untrusted (an imported settings file): they are validated against the schema
//! when parsed ([`parse`]) and again when run ([`Action::validate`]). A stored key that does not
//! parse is kept verbatim and listed in [`Keymap::problems`]; it is never dropped or fatal.
//!
//! # Stored keybindings are untrusted
//!
//! [`Keymap::from_overrides`] applies the rules the recorder applies ([`chord_rules`]: a
//! modifier is needed, Ctrl+letter belongs to the shell). An entry that breaks them is not
//! applied, is kept verbatim and is reported. Keys are canonicalised before duplicates are
//! looked for (`open_bookmark:id=%61` and `open_bookmark:id=a` are one action): the canonical
//! spelling wins, any other entry for the same action is reported by name, and every reported
//! entry is written back unchanged. A chord that two stored bindings share runs neither. At most
//! [`MAX_BINDINGS`] entries are read; keys longer than [`MAX_KEY_LEN`] and values longer than
//! [`MAX_VALUE_LEN`] are refused; the rest is kept verbatim and reported once (one summary entry
//! with its own identity, [`KeyProblem::over_limit`], which [`Keymap::remove_over_limit`] deletes
//! from storage).
//!
//! A stored chord that terminal programs use ([`terminal_use`]) is not refused (the recorder only
//! asks); it is flagged ([`Keymap::terminal_flag`]) in Settings and in the import preview. An
//! `external` action may not take over copy and paste ([`shadows_clipboard`]): such an entry is
//! refused and reported. The settings, the palette, quit and the vault lock ([`PROTECTED`]) keep
//! their default chord when a stored binding would leave them without a working one; the other
//! binding is the one reported.

use crate::ui::arrange::ArrangeMode;
use crate::ui::broadcast::Scope as BroadcastScope;
use crate::ui::floating::SnapZone;
use crate::ui::tiles::{Dir, FocusTarget, SplitDirection};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

/// Most stored bindings that are read (listed actions do not count against it).
pub const MAX_BINDINGS: usize = 512;
/// Longest stored key that is parsed (a bookmark id of 128 characters percent-encoded fits).
pub const MAX_KEY_LEN: usize = 2048;
/// Longest serialized action text accepted by [`parse`] (e.g. a 4 KB `send_text` toolbar button).
pub const MAX_ACTION_LEN: usize = 16 * 1024;
/// Longest text in `Action::SendText`, in bytes.
pub const MAX_SEND_TEXT_BYTES: usize = 4096;
/// Most lines in `Action::SendText`.
pub const MAX_SEND_TEXT_LINES: usize = 200;
/// Longest stored chord that is parsed.
pub const MAX_VALUE_LEN: usize = 64;
/// Problems listed one by one; further ones are only counted.
const MAX_PROBLEMS: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TabDirection {
    Next,
    Prev,
}

/// Which way `move_tab` moves the active tab in the strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TabMove {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FontChange {
    Increase,
    Decrease,
    Reset,
}

/// Which panel `focus_panel` moves the keyboard to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PanelTarget {
    Next,
    Prev,
    Left,
    Right,
    Bottom,
    Terminal,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Action {
    NewTab,
    /// Open a new OS window.
    NewWindow,
    /// Toggle the top-anchored drop-down visor terminal window.
    ToggleVisor,
    /// Move the active tab into a new OS window.
    MoveTabToNewWindow,
    /// Put the shown tab beside another tab, as a split on its right (asks which tab when there
    /// are several).
    SplitWithTab,
    NewTabWithShell,
    CloseTab,
    /// Reopen the most recently closed tab in this window.
    ReopenClosedTab,
    CycleTab {
        direction: TabDirection,
    },
    /// Move the active tab one place along the strip (it stays the active tab; the first and
    /// last place stop, nothing wraps).
    MoveTab {
        direction: TabMove,
    },
    QuickConnect,
    ToggleSidebar,
    ToggleQuickCommands,
    FocusSidebar,
    FocusSearch,
    NewBookmark,
    NewGroup,
    Settings,
    CommandPalette,
    ChangeFontSize {
        change: FontChange,
    },
    ImportExport,
    /// The same dialog on its Import tab.
    ImportBookmarks,
    SyncNow,
    ImportSshConfig,
    Secrets,
    ManageKnownHosts,
    LockVault,
    /// Stop waiting for the system keychain's unlock dialog (what the waiting bar's Cancel does).
    CancelKeychainWait,
    Themes,
    Reconnect,
    /// Disconnect/detach this SSH pane's pooled entry and reconnect on a fresh SSH transport.
    ReconnectFresh,
    ToggleLogging,
    OpenLogFolder,
    /// Serial and telnet tabs: what the status bar offers with the mouse, for the keyboard.
    SerialToggleDtr,
    SerialToggleRts,
    SerialSendBreak,
    SerialBaudUp,
    SerialBaudDown,
    SerialToggleHexView,
    SerialToggleTimestamps,
    SerialResetCounters,
    SerialSendHex,
    SerialSendFile,
    TelnetDetails,
    DismissNotices,
    NoticeHistory,
    /// Leave the application (asks first while sessions are running, like closing a tab does).
    Quit,
    /// Show the tab at this position (1 based, 1..=9). A position with no tab does nothing.
    SwitchToTab {
        index: u8,
    },
    /// Connect to a bookmark in a new tab (a dead connection to it in the active tab is reused).
    OpenBookmark {
        id: String,
    },
    /// Split the active pane. On an SSH, telnet or serial pane the new pane is another session to
    /// the same host (its bookmark, or its quick-connect address); a Private pane, a local pane
    /// and a Files pane get a local shell with the default profile (`tab_label::split_target`).
    SplitPane {
        direction: SplitDirection,
    },
    /// Split the active pane and open a local shell with the default profile in the new pane,
    /// whatever kind the active pane is.
    SplitPaneLocal {
        direction: SplitDirection,
    },
    /// Name the shown tab (an empty name gives it back its automatic label).
    RenameTab,
    /// Save the active tab's split layout and panes as a reusable named layout.
    SaveLayout,
    /// Open a saved workspace layout in a new tab.
    OpenLayout {
        id: String,
    },
    /// Open the Server view of the side panel (the file browser) for the active SSH tab's host
    /// and put the keyboard in it; again from the view it gives the keyboard back. Where the
    /// active tab is not SSH, it says to pick a bookmark ("Open files" in a bookmark's menu).
    OpenFiles,
    /// Open the file browser (SFTP) as a pane of the tab, next to the active SSH pane: the other
    /// way to see a host's files ("Open files as a pane").
    OpenFilesPane,
    /// Manage live SSH port forwards (-L/-R/-D) on the active SSH session.
    PortForwards,
    /// The This computer and Server views together: side by side, or stacked (shows both when
    /// they are not both shown).
    FilesArrangement,
    /// Docked remote browser: follow the active SSH terminal's current folder (switch).
    FilesFollowTerminal,
    /// Docked remote browser: go to the active SSH terminal's current folder once.
    FilesGoTerminalFolder,
    /// Close the active pane (the last pane of a tab closes the tab).
    ClosePane,
    /// Detach the active pane from a multi-pane tab into a brand-new tab.
    DetachPane,
    /// Move the keyboard to another pane of the tab.
    FocusPane {
        target: FocusTarget,
    },
    /// Move the active pane's edge on that side by `step` percent of its split.
    ResizePane {
        direction: Dir,
        step: u8,
    },
    /// Show the active pane alone at the tab's full size, or bring the others back.
    ToggleZoom,
    /// Detach the active pane into the floating layer, or dock it back into the tiled tree.
    ToggleFloatPane,
    /// Arrange all panes in the active tab with a one-shot layout command.
    Arrange {
        mode: ArrangeMode,
    },
    /// Snap the active pane to an in-window region (floating it first if tiled).
    SnapPane {
        zone: SnapZone,
    },
    /// Start or stop broadcast typing to the panes of the shown tab or of every tab (the same
    /// scope while on stops it; the other scope switches).
    ToggleBroadcast {
        scope: BroadcastScope,
    },
    /// Stop broadcast typing.
    StopBroadcast,
    /// Show or hide the bottom broadcast Fleet Diff drawer.
    ToggleFleetDiff,
    /// Show or hide the bottom drawer with the active pane's flight recorder.
    ToggleFlightRecorder,
    /// Show the next window of the active tmux session (its second row, Overview included). Does
    /// nothing outside a session.
    NextTmuxWindow,
    /// Show the previous window of the active tmux session.
    PreviousTmuxWindow,
    /// Start `tmux -CC` in the active local or SSH terminal so its windows open as native tabs.
    OpenTmuxSession,
    /// Scroll the active pane to the previous prompt (shell integration: needs a shell that sends
    /// OSC 133 marks).
    PreviousPrompt,
    /// Scroll the active pane to the next prompt, or to the bottom after the last one.
    NextPrompt,
    /// Copy the output of the last command that ended in the active pane (between its C and D
    /// marks).
    CopyLastOutput,
    /// Open the find bar in the active pane: search its text, scrollback included.
    FindInTerminal,
    /// Search across all open terminal tabs in the current window.
    SearchAllTabs,
    /// Enter keyboard Vi / Copy Mode in the active terminal pane.
    CopyMode,
    /// Open Quick-Select hints overlay on the active terminal viewport.
    QuickSelect,
    /// Swap the active pane with the next pane in layout order.
    SwapPaneNext,
    /// Swap the active pane with the previous pane in layout order.
    SwapPanePrev,
    /// Flip the active pane's immediate parent split between horizontal and vertical.
    RotateSplit,
    /// Reset every split ratio in the active tab to equal shares.
    EqualizeSplits,
    /// Pin or unpin the active tab.
    TogglePinTab,
    /// Manage the active tab's group (create, assign, rename, recolor, collapse).
    AssignTabGroup,
    /// Switch the tab bar between top (horizontal) and left (vertical).
    ToggleVerticalTabs,
    /// Show the lines to add to a shell's start-up file for shell integration, with a Copy button.
    ShowShellIntegration,
    /// Send a saved quick command to the active pane (through the paste path; see `quick_run`).
    RunQuickCommand {
        id: String,
    },
    /// Send literal text to the active pane (through the paste path; marked `external`).
    SendText {
        text: String,
        enter: bool,
    },
    /// Enter toolbar customize mode.
    CustomizeToolbar,
    /// Show or hide the global toolbar.
    ToggleToolbar,
    /// Look for a newer release now and say what was found (the automatic check stays quiet).
    CheckForUpdates,
    /// Open Settings on the Profiles page.
    OpenProfiles,
    /// Show the problem report (redacted, with a Copy button; nothing is sent).
    ReportProblem,
    /// Show the keyboard shortcuts sheet (read-only, searchable, from the live keymap).
    ShowShortcuts,
    /// Show the About dialog: version, build, update channel and the last check.
    ShowAbout,
    /// Start or stop asciinema `.cast` recording for the active pane.
    ToggleAsciinemaRecord,
    /// Export the active terminal buffer snapshot as an asciinema `.cast` v2 file.
    ExportAsciinema,
    /// Open an asciinema `.cast` recording in a read-only replay tab.
    OpenCastReplay,
    /// Manage keyword highlight & trigger rules.
    ManageTriggers,
    /// Generate an SSH keypair and optionally install it on the active SSH host.
    GenerateSshKey,
    /// Discover and attach to local Docker containers and Kubernetes pods.
    Containers,
    /// Discover hosts across Tailscale, opt-in AWS EC2/SSM, and local VMs.
    DiscoverHosts,
    /// Run one command on many SSH bookmarks and compare the results.
    MultiHostRunner,
    /// Show or hide the right-side AI assistant drawer.
    ToggleAiAssistant,
    /// Show or hide the right-side widgets drawer.
    ToggleWidgets,
    /// Open the MCP server manager dialog.
    ManageMcpServers,
    /// Open the MCP live bridge activity, session grants, and Kill Switch dialog.
    McpBridgeActivity,
    /// Open the in-pane file sender for XMODEM / YMODEM / ZMODEM (manual start).
    InbandSendFile,
    /// Open the in-pane file receiver for XMODEM / YMODEM (manual start).
    InbandReceiveFile,
    /// Show the file views with History (the old Transfers view: SFTP + in-band transfers and the
    /// ledger) drawn, or hide the file views of its place (`left_panel::history_toggle`).
    ToggleTransfers,
    /// Move the keyboard across docked panels (left, bottom, right, right drawers) and the terminal.
    FocusPanel {
        target: PanelTarget,
    },
    /// Switch to the next or previous tab within the focused docked panel place.
    CyclePanelTab {
        direction: TabDirection,
    },
    /// Toggle Observe mode (read-only pane lock) on the active pane.
    ToggleObserveMode,
    /// Drop the scrollback history of the active terminal pane; the screen stays.
    ClearScrollback,
    /// Save the scrollback and screen of the active terminal pane as plain text to a file.
    SaveOutputText,
}

/// What an argument may hold.
#[derive(Clone, Copy, Debug)]
pub enum ArgType {
    /// One of these words.
    Choice(&'static [&'static str]),
    /// A whole number in `min..=max`.
    Int { min: i64, max: i64 },
    /// An id of a saved item (a bookmark or a quick command): 1..=128 characters, no control, format or bidi characters. Whether the
    /// bookmark exists is checked when the action runs.
    BookmarkId,
    /// Bounded literal text payload (non-empty after trim, no control characters except `\n` and `\t`).
    Text { max_bytes: usize, max_lines: usize },
}

#[derive(Clone, Copy, Debug)]
pub struct ArgSpec {
    pub name: &'static str,
    pub ty: ArgType,
    /// `None`: required.
    pub default: Option<&'static str>,
}

/// A named instance of a kind: its own id (stable, used in settings files), title, fixed
/// arguments and default chords.
pub struct Preset {
    pub id: &'static str,
    pub title: &'static str,
    pub args: &'static [(&'static str, &'static str)],
    pub defaults: &'static [&'static str],
}

pub struct KindInfo {
    pub id: &'static str,
    /// Title; `{name}` is replaced by that argument's value.
    pub title: &'static str,
    pub args: &'static [ArgSpec],
    /// Default chords of the argument-free kind (presets carry their own).
    pub defaults: &'static [&'static str],
    pub presets: &'static [Preset],
    /// Does something beyond the window (a program, a connection). A binding for it that was not
    /// made by the user asks before its first run.
    pub external: bool,
}

#[cfg(not(target_os = "macos"))]
mod os_defaults {
    pub const NEW_TAB: &[&str] = &["ctrl-shift-t"];
    /// No default: Ctrl+Shift+W closes the focused pane (and the tab with it when it is the tab's
    /// only pane), the common terminal convention. The tab's close button, its menu and the
    /// palette still close a whole tab.
    pub const CLOSE_TAB: &[&str] = &[];
    /// Ctrl+Shift+A: Ctrl+Shift+T is New local tab, Ctrl+Shift+R is Reconnect, Ctrl+Shift+U
    /// collides with Linux IBus/GTK Unicode hex input, and Ctrl+Alt+Shift+letter would collide
    /// with Windows AltGr+Shift+letter on European layouts.
    pub const REOPEN_CLOSED_TAB: &[&str] = &["ctrl-shift-a"];
    pub const SETTINGS: &[&str] = &["ctrl-,"];
    pub const COMMAND_PALETTE: &[&str] = &["ctrl-shift-p"];
    pub const FONT_INCREASE: &[&str] = &["ctrl-=", "ctrl-shift-=", "ctrl-+"];
    pub const FONT_DECREASE: &[&str] = &["ctrl--"];
    pub const FONT_RESET: &[&str] = &["ctrl-0"];
    /// Ctrl+Shift+Q on Linux and Windows (plain Ctrl+Q is the terminal's XON / quoted-insert key,
    /// which the shell and its programs need).
    pub const QUIT: &[&str] = &["ctrl-shift-q"];
    /// Ctrl+Shift+F, the common terminal convention (the bookmark search moved to Ctrl+Shift+L).
    pub const FIND_IN_TERMINAL: &[&str] = &["ctrl-shift-f"];
    /// Unbound by default on Linux/Windows (`ctrl-shift-f` is Find in terminal); users may bind it.
    pub const SEARCH_ALL_TABS: &[&str] = &[];
    /// Ctrl+Shift+M: keyboard Vi / Copy Mode (free, non-AltGr, non-IBus, non-terminal_use).
    pub const COPY_MODE: &[&str] = &["ctrl-shift-m"];
    /// Ctrl+Shift+I: Quick-Select hints overlay (free, non-AltGr, non-IBus, non-terminal_use).
    pub const QUICK_SELECT: &[&str] = &["ctrl-shift-i"];
    /// Ctrl+Alt+1 to 9 for `switch_to_tab` (index 9 goes to the last tab, see `ui/tab_number.rs`).
    /// Not Alt+digit: readline and terminal programs use it. Ctrl+Alt is not flagged by `terminal_use`.
    pub const SWITCH_TAB: [&[&str]; 9] = [
        &["ctrl-alt-1"],
        &["ctrl-alt-2"],
        &["ctrl-alt-3"],
        &["ctrl-alt-4"],
        &["ctrl-alt-5"],
        &["ctrl-alt-6"],
        &["ctrl-alt-7"],
        &["ctrl-alt-8"],
        &["ctrl-alt-9"],
    ];
}

#[cfg(target_os = "macos")]
mod os_defaults {
    pub const NEW_TAB: &[&str] = &["cmd-t", "ctrl-shift-t"];
    pub const CLOSE_TAB: &[&str] = &["cmd-w"];
    pub const REOPEN_CLOSED_TAB: &[&str] = &["cmd-shift-t", "ctrl-shift-a"];
    pub const SETTINGS: &[&str] = &["cmd-,", "ctrl-,"];
    pub const COMMAND_PALETTE: &[&str] = &["cmd-shift-p", "ctrl-shift-p"];
    pub const FONT_INCREASE: &[&str] = &[
        "cmd-=",
        "cmd-shift-=",
        "cmd-+",
        "ctrl-=",
        "ctrl-shift-=",
        "ctrl-+",
    ];
    pub const FONT_DECREASE: &[&str] = &["cmd--", "ctrl--"];
    pub const FONT_RESET: &[&str] = &["cmd-0", "ctrl-0"];
    pub const QUIT: &[&str] = &["cmd-q"];
    pub const FIND_IN_TERMINAL: &[&str] = &["cmd-f", "ctrl-shift-f"];
    pub const SEARCH_ALL_TABS: &[&str] = &["cmd-shift-f"];
    pub const COPY_MODE: &[&str] = &["cmd-shift-m", "ctrl-shift-m"];
    pub const QUICK_SELECT: &[&str] = &["cmd-shift-i", "ctrl-shift-i"];
    pub const SWITCH_TAB: [&[&str]; 9] = [
        &["cmd-1", "ctrl-alt-1"],
        &["cmd-2", "ctrl-alt-2"],
        &["cmd-3", "ctrl-alt-3"],
        &["cmd-4", "ctrl-alt-4"],
        &["cmd-5", "ctrl-alt-5"],
        &["cmd-6", "ctrl-alt-6"],
        &["cmd-7", "ctrl-alt-7"],
        &["cmd-8", "ctrl-alt-8"],
        &["cmd-9", "ctrl-alt-9"],
    ];
}

const fn plain(
    id: &'static str,
    title: &'static str,
    defaults: &'static [&'static str],
) -> KindInfo {
    KindInfo {
        id,
        title,
        args: &[],
        defaults,
        presets: &[],
        external: false,
    }
}

/// Registry order is the order of the palette and the keybindings list.
pub const KINDS: &[KindInfo] = &[
    plain("new_tab", "New local tab", os_defaults::NEW_TAB),
    plain("new_tab_with_shell", "New tab with shell...", &[]),
    plain("close_tab", "Close tab", os_defaults::CLOSE_TAB),
    plain(
        "reopen_closed_tab",
        "Reopen closed tab",
        os_defaults::REOPEN_CLOSED_TAB,
    ),
    KindInfo {
        id: "cycle_tab",
        title: "Cycle tabs {direction}",
        args: &[ArgSpec {
            name: "direction",
            ty: ArgType::Choice(&["next", "prev"]),
            default: None,
        }],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "next_tab",
                title: "Next tab",
                args: &[("direction", "next")],
                defaults: &["ctrl-tab"],
            },
            Preset {
                id: "prev_tab",
                title: "Previous tab",
                args: &[("direction", "prev")],
                defaults: &["ctrl-shift-tab"],
            },
        ],
    },
    // Ctrl+Alt+Page Up / Down: Ctrl+Shift+Page Up / Down (the usual choice in other terminals)
    // would be flagged by `terminal_use` (Ctrl with Page keys), and Alt+Shift+Page Up / Down are the
    // prompt jumps below. Ctrl+Alt is not flagged and no other default uses these.
    KindInfo {
        id: "move_tab",
        title: "Move tab {direction}",
        args: &[ArgSpec {
            name: "direction",
            ty: ArgType::Choice(&["left", "right"]),
            default: None,
        }],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "move_tab_left",
                title: "Move tab left",
                args: &[("direction", "left")],
                defaults: &["ctrl-alt-pageup"],
            },
            Preset {
                id: "move_tab_right",
                title: "Move tab right",
                args: &[("direction", "right")],
                defaults: &["ctrl-alt-pagedown"],
            },
        ],
    },
    plain(
        "quick_connect",
        "Quick connect...",
        // Ctrl+Shift+G ("go"): Ctrl+Shift+N is New window, the common convention.
        &["ctrl-shift-g"],
    ),
    plain("toggle_sidebar", "Show or hide sidebar", &["ctrl-shift-b"]),
    plain(
        "toggle_quick_commands",
        "Toggle quick commands",
        &["ctrl-shift-f8"],
    ),
    plain(
        "focus_sidebar",
        "Focus the bookmark list",
        &["ctrl-shift-e"],
    ),
    // Ctrl+Shift+L ("look up"): Ctrl+Shift+F is Find in terminal, the common convention.
    plain("focus_search", "Search bookmarks", &["ctrl-shift-l"]),
    plain("new_bookmark", "New bookmark...", &["ctrl-shift-o"]),
    plain("new_group", "New group...", &["ctrl-shift-f6"]),
    plain("settings", "Settings...", os_defaults::SETTINGS),
    plain(
        "command_palette",
        "Command palette",
        os_defaults::COMMAND_PALETTE,
    ),
    KindInfo {
        id: "change_font_size",
        title: "Change font size ({change})",
        args: &[ArgSpec {
            name: "change",
            ty: ArgType::Choice(&["increase", "decrease", "reset"]),
            default: None,
        }],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "font_increase",
                title: "Increase font size",
                args: &[("change", "increase")],
                defaults: os_defaults::FONT_INCREASE,
            },
            Preset {
                id: "font_decrease",
                title: "Decrease font size",
                args: &[("change", "decrease")],
                defaults: os_defaults::FONT_DECREASE,
            },
            Preset {
                id: "font_reset",
                title: "Reset font size",
                args: &[("change", "reset")],
                defaults: os_defaults::FONT_RESET,
            },
        ],
    },
    plain("import_export", "Import / export...", &[]),
    plain("import_bookmarks", "Import bookmarks...", &[]),
    plain("sync_now", "Sync now...", &[]),
    plain("import_ssh_config", "Import from ~/.ssh/config...", &[]),
    plain("secrets", "Saved passwords...", &[]),
    plain("manage_known_hosts", "Manage known hosts...", &[]),
    plain("lock_vault", "Lock the password vault", &[]),
    plain(
        "cancel_keychain_wait",
        "Cancel waiting for the system keychain",
        &[],
    ),
    plain("themes", "Themes...", &[]),
    plain("reconnect", "Reconnect this tab", &["ctrl-shift-r"]),
    plain(
        "reconnect_fresh",
        "Reconnect with a new separate connection",
        &[],
    ),
    plain("rename_tab", "Rename tab...", &[]),
    plain("save_layout", "Save tab as layout...", &[]),
    KindInfo {
        id: "open_layout",
        title: "Open layout {id}",
        args: &[ArgSpec {
            name: "id",
            ty: ArgType::BookmarkId,
            default: None,
        }],
        defaults: &[],
        presets: &[],
        external: true,
    },
    plain(
        "files_arrangement",
        "Files: This computer and Server side by side or stacked",
        &[],
    ),
    plain(
        "files_follow_terminal",
        "Files: follow the terminal's folder (on / off)",
        &[],
    ),
    plain(
        "files_go_terminal_folder",
        "Files: go to the terminal's folder",
        &[],
    ),
    plain("toggle_logging", "Start / stop logging this tab", &[]),
    plain("open_log_folder", "Open the log folder", &[]),
    plain("serial_toggle_dtr", "Serial: DTR on / off", &[]),
    plain("serial_toggle_rts", "Serial: RTS on / off", &[]),
    plain("serial_send_break", "Serial: send BREAK", &[]),
    plain("serial_baud_up", "Serial: next faster baud rate", &[]),
    plain("serial_baud_down", "Serial: next slower baud rate", &[]),
    plain("serial_toggle_hex_view", "Serial: toggle hex view", &[]),
    plain("serial_toggle_timestamps", "Serial: toggle timestamps", &[]),
    plain(
        "serial_reset_counters",
        "Serial: reset TX / RX counters",
        &[],
    ),
    plain("serial_send_hex", "Serial: send hex", &[]),
    plain("serial_send_file", "Serial: send raw file...", &[]),
    plain("telnet_details", "Telnet: show details", &[]),
    plain("dismiss_notices", "Dismiss this tab's notices", &[]),
    plain("notice_history", "Show this tab's notices", &[]),
    plain("quit", "Quit NekoTerm", os_defaults::QUIT),
    KindInfo {
        id: "switch_to_tab",
        title: "Switch to tab {index}",
        args: &[ArgSpec {
            name: "index",
            ty: ArgType::Int { min: 1, max: 9 },
            default: None,
        }],
        defaults: &[],
        presets: &[],
        external: false,
    },
    KindInfo {
        id: "open_bookmark",
        title: "Open bookmark {id}",
        args: &[ArgSpec {
            name: "id",
            ty: ArgType::BookmarkId,
            default: None,
        }],
        defaults: &[],
        presets: &[],
        external: true,
    },
    KindInfo {
        id: "split_pane",
        title: "Split pane {direction}",
        args: &[ArgSpec {
            name: "direction",
            ty: ArgType::Choice(&["right", "down", "auto"]),
            default: None,
        }],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "split_right",
                title: "Split pane right",
                args: &[("direction", "right")],
                defaults: &["ctrl-shift-d"],
            },
            Preset {
                id: "split_down",
                title: "Split pane down",
                args: &[("direction", "down")],
                defaults: &["ctrl-shift-s"],
            },
            Preset {
                id: "split_auto",
                title: "Split pane along its longer edge",
                args: &[("direction", "auto")],
                defaults: &[],
            },
        ],
    },
    // The explicit local-shell split: a plain split of an SSH or telnet pane opens another session
    // to the same host, so this is the way to get a local shell next to it.
    KindInfo {
        id: "split_pane_local",
        title: "Split pane {direction} with a local shell",
        args: &[ArgSpec {
            name: "direction",
            ty: ArgType::Choice(&["right", "down", "auto"]),
            default: None,
        }],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "split_right_local",
                title: "Split pane right with a local shell",
                args: &[("direction", "right")],
                defaults: &[],
            },
            Preset {
                id: "split_down_local",
                title: "Split pane down with a local shell",
                args: &[("direction", "down")],
                defaults: &[],
            },
            Preset {
                id: "split_auto_local",
                title: "Split pane along its longer edge with a local shell",
                args: &[("direction", "auto")],
                defaults: &[],
            },
        ],
    },
    // Ctrl+Shift+Y: Ctrl+Shift+F is Find in terminal, and the other free Ctrl+Shift letters
    // are kept for tests, the shell or the platform; no terminal program uses this one.
    plain("open_files", "Open files for this host", &["ctrl-shift-y"]),
    plain("open_files_pane", "Open files as a pane", &[]),
    plain("port_forwards", "Port forwards...", &[]),
    // Ctrl+Shift+W, the common terminal convention: the focused pane, and the tab with it when
    // it is the tab's only pane.
    plain("close_pane", "Close pane", &["ctrl-shift-w"]),
    plain("detach_pane", "Detach pane to new tab", &[]),
    KindInfo {
        id: "focus_pane",
        title: "Focus pane {target}",
        args: &[ArgSpec {
            name: "target",
            ty: ArgType::Choice(&["left", "right", "up", "down", "next", "previous"]),
            default: None,
        }],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "focus_pane_left",
                title: "Focus pane to the left",
                args: &[("target", "left")],
                defaults: &["alt-shift-left"],
            },
            Preset {
                id: "focus_pane_right",
                title: "Focus pane to the right",
                args: &[("target", "right")],
                defaults: &["alt-shift-right"],
            },
            Preset {
                id: "focus_pane_up",
                title: "Focus pane above",
                args: &[("target", "up")],
                defaults: &["alt-shift-up"],
            },
            Preset {
                id: "focus_pane_down",
                title: "Focus pane below",
                args: &[("target", "down")],
                defaults: &["alt-shift-down"],
            },
            Preset {
                id: "focus_pane_next",
                title: "Focus next pane",
                args: &[("target", "next")],
                defaults: &[],
            },
            Preset {
                id: "focus_pane_previous",
                title: "Focus previous pane",
                args: &[("target", "previous")],
                defaults: &[],
            },
        ],
    },
    KindInfo {
        id: "resize_pane",
        title: "Resize pane {direction} by {step}%",
        args: &[
            ArgSpec {
                name: "direction",
                ty: ArgType::Choice(&["left", "right", "up", "down"]),
                default: None,
            },
            ArgSpec {
                name: "step",
                ty: ArgType::Int { min: 1, max: 25 },
                default: Some("5"),
            },
        ],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "resize_pane_left",
                title: "Resize pane to the left",
                args: &[("direction", "left"), ("step", "5")],
                defaults: &["ctrl-alt-shift-left"],
            },
            Preset {
                id: "resize_pane_right",
                title: "Resize pane to the right",
                args: &[("direction", "right"), ("step", "5")],
                defaults: &["ctrl-alt-shift-right"],
            },
            Preset {
                id: "resize_pane_up",
                title: "Resize pane upward",
                args: &[("direction", "up"), ("step", "5")],
                defaults: &["ctrl-alt-shift-up"],
            },
            Preset {
                id: "resize_pane_down",
                title: "Resize pane downward",
                args: &[("direction", "down"), ("step", "5")],
                defaults: &["ctrl-alt-shift-down"],
            },
        ],
    },
    plain(
        "toggle_zoom",
        "Zoom pane / show all panes",
        &["ctrl-shift-z"],
    ),
    // Ctrl+Shift+F7: non-AltGr function key (avoids AltGr+F on European Windows layouts; F3-F6
    // are used by broadcast and new_group).
    plain(
        "toggle_float_pane",
        "Float pane / dock pane",
        &["ctrl-shift-f7"],
    ),
    KindInfo {
        id: "arrange",
        title: "Arrange panes: {mode}",
        args: &[ArgSpec {
            name: "mode",
            ty: ArgType::Choice(&[
                "even_columns",
                "even_rows",
                "grid",
                "main_stack",
                "cascade",
                "tile",
            ]),
            default: None,
        }],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "arrange_columns",
                title: "Arrange panes in even columns",
                args: &[("mode", "even_columns")],
                defaults: &[],
            },
            Preset {
                id: "arrange_rows",
                title: "Arrange panes in even rows",
                args: &[("mode", "even_rows")],
                defaults: &[],
            },
            Preset {
                id: "arrange_grid",
                title: "Arrange panes in a grid",
                args: &[("mode", "grid")],
                defaults: &[],
            },
            Preset {
                id: "arrange_main_stack",
                title: "Arrange panes as main + stack",
                args: &[("mode", "main_stack")],
                defaults: &[],
            },
            Preset {
                id: "arrange_cascade",
                title: "Cascade panes",
                args: &[("mode", "cascade")],
                defaults: &[],
            },
            Preset {
                id: "arrange_tile",
                title: "Tile all panes",
                args: &[("mode", "tile")],
                defaults: &[],
            },
        ],
    },
    KindInfo {
        id: "snap_pane",
        title: "Snap pane to {zone}",
        args: &[ArgSpec {
            name: "zone",
            ty: ArgType::Choice(&[
                "left_half",
                "right_half",
                "top_half",
                "bottom_half",
                "top_left",
                "top_right",
                "bottom_left",
                "bottom_right",
                "left_third",
                "center_third",
                "right_third",
                "full",
            ]),
            default: None,
        }],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "snap_left_half",
                title: "Snap pane to left half",
                args: &[("zone", "left_half")],
                defaults: &[],
            },
            Preset {
                id: "snap_right_half",
                title: "Snap pane to right half",
                args: &[("zone", "right_half")],
                defaults: &[],
            },
            Preset {
                id: "snap_top_half",
                title: "Snap pane to top half",
                args: &[("zone", "top_half")],
                defaults: &[],
            },
            Preset {
                id: "snap_bottom_half",
                title: "Snap pane to bottom half",
                args: &[("zone", "bottom_half")],
                defaults: &[],
            },
            Preset {
                id: "snap_top_left",
                title: "Snap pane to top-left quarter",
                args: &[("zone", "top_left")],
                defaults: &[],
            },
            Preset {
                id: "snap_top_right",
                title: "Snap pane to top-right quarter",
                args: &[("zone", "top_right")],
                defaults: &[],
            },
            Preset {
                id: "snap_bottom_left",
                title: "Snap pane to bottom-left quarter",
                args: &[("zone", "bottom_left")],
                defaults: &[],
            },
            Preset {
                id: "snap_bottom_right",
                title: "Snap pane to bottom-right quarter",
                args: &[("zone", "bottom_right")],
                defaults: &[],
            },
            Preset {
                id: "snap_left_third",
                title: "Snap pane to left third",
                args: &[("zone", "left_third")],
                defaults: &[],
            },
            Preset {
                id: "snap_center_third",
                title: "Snap pane to center third",
                args: &[("zone", "center_third")],
                defaults: &[],
            },
            Preset {
                id: "snap_right_third",
                title: "Snap pane to right third",
                args: &[("zone", "right_third")],
                defaults: &[],
            },
            Preset {
                id: "snap_full",
                title: "Snap pane to full tab",
                args: &[("zone", "full")],
                defaults: &[],
            },
        ],
    },
    // Default chords (rc.4): Ctrl+Shift+F3 (this tab) and F4 (all tabs). Function keys with Ctrl+Shift:
    // no AltGr layout types a character with them (Ctrl+Alt+Shift+letter can be AltGr+Shift+letter), and
    // they are not pressed by a slip. The first run of such a chord asks (see `external` below:
    // a chord that was not confirmed in the Settings dialog asks before its first run, showing what
    // it does), and it cannot take a clipboard chord. Stopping is free (Ctrl+Shift+F5).
    KindInfo {
        id: "toggle_broadcast",
        title: "Broadcast typing to {scope}",
        args: &[ArgSpec {
            name: "scope",
            ty: ArgType::Choice(&["tab", "all"]),
            default: None,
        }],
        defaults: &[],
        external: true,
        presets: &[
            Preset {
                id: "toggle_broadcast_tab",
                title: "Broadcast typing to this tab's panes (on / off)",
                args: &[("scope", "tab")],
                defaults: &["ctrl-shift-f3"],
            },
            Preset {
                id: "toggle_broadcast_all",
                title: "Broadcast typing to all tabs (on / off)",
                args: &[("scope", "all")],
                defaults: &["ctrl-shift-f4"],
            },
        ],
    },
    plain(
        "stop_broadcast",
        "Stop broadcast typing",
        &["ctrl-shift-f5"],
    ),
    plain(
        "toggle_fleet_diff",
        "Show or hide broadcast Fleet Diff",
        &[],
    ),
    plain("toggle_flight_recorder", "Toggle flight recorder", &[]),
    // No default keys: Ctrl+Alt+Page Up / Down are Move tab, Alt+Shift+Page Up / Down the prompt
    // jumps and Ctrl+Alt+Shift+Page Up / Down the panel tabs; the Ctrl+arrow and Alt+arrow
    // families belong to the shell. Run them from the command palette or bind keys in Settings.
    plain("next_tmux_window", "Next tmux window", &[]),
    plain("previous_tmux_window", "Previous tmux window", &[]),
    plain("open_tmux_session", "Open tmux session as tabs", &[]),
    // Alt+Shift+Page Up / Down: the page keys say "back / forward", and Alt+Shift is the family
    // the pane commands use. Checked free: no other default uses them, `terminal_use` does not
    // flag them (only Alt+letter and Ctrl+navigation are), desktop environments do not take them,
    // and a shell receives them as an unbound CSI sequence. Ctrl+Shift+Up / Down, the usual
    // choice elsewhere, would be flagged (Ctrl with arrows moves by words in shells).
    plain(
        "previous_prompt",
        "Scroll to the previous prompt",
        &["alt-shift-pageup"],
    ),
    plain(
        "next_prompt",
        "Scroll to the next prompt",
        &["alt-shift-pagedown"],
    ),
    plain(
        "copy_last_output",
        "Copy the output of the last command",
        &[],
    ),
    // Ctrl+Shift+F, the common terminal convention. Plain Ctrl+F belongs to the shell and
    // its programs (readline, editors), so the terminal never takes it.
    // On macOS Cmd+F is free and standard.
    plain(
        "find_in_terminal",
        "Find in terminal",
        os_defaults::FIND_IN_TERMINAL,
    ),
    plain(
        "search_all_tabs",
        "Search all tabs...",
        os_defaults::SEARCH_ALL_TABS,
    ),
    plain("copy_mode", "Copy mode", os_defaults::COPY_MODE),
    plain("quick_select", "Quick select", os_defaults::QUICK_SELECT),
    plain("swap_pane_next", "Swap pane with next", &[]),
    plain("swap_pane_prev", "Swap pane with previous", &[]),
    plain("rotate_split", "Rotate split", &[]),
    plain("equalize_splits", "Equalize splits", &[]),
    plain("toggle_pin_tab", "Pin / unpin tab", &[]),
    plain("assign_tab_group", "Tab group...", &[]),
    plain("toggle_vertical_tabs", "Toggle vertical tabs", &[]),
    plain("show_shell_integration", "Set up shell integration...", &[]),
    // Sends text to a session, so it is `external`: a binding for it that did not come from the
    // Settings dialog asks before its first run, showing the whole text (`run_bound_external`).
    // The palette lists one entry per saved quick command (`palette_view`), not this kind.
    KindInfo {
        id: "run_quick_command",
        title: "Run quick command {id}",
        args: &[ArgSpec {
            name: "id",
            ty: ArgType::BookmarkId,
            default: None,
        }],
        defaults: &[],
        presets: &[],
        external: true,
    },
    // Sends literal text to a session, so it is `external`: a button or binding for it that did
    // not come from this machine's local editor asks before its first run, showing the whole text.
    // Not listed in the palette (open text + enter args).
    KindInfo {
        id: "send_text",
        title: "Send text: {text}",
        args: &[
            ArgSpec {
                name: "text",
                ty: ArgType::Text {
                    max_bytes: MAX_SEND_TEXT_BYTES,
                    max_lines: MAX_SEND_TEXT_LINES,
                },
                default: None,
            },
            ArgSpec {
                name: "enter",
                ty: ArgType::Choice(&["false", "true"]),
                default: Some("false"),
            },
        ],
        defaults: &[],
        presets: &[],
        external: true,
    },
    plain("customize_toolbar", "Customize top toolbar...", &[]),
    plain("toggle_toolbar", "Show or hide top toolbar", &[]),
    plain("check_for_updates", "Check for updates", &[]),
    plain("open_profiles", "Open profiles...", &[]),
    plain("report_problem", "Report a problem...", &[]),
    // Ctrl+Shift+/ (the shifted key reads as Ctrl+?). Not F1: full-screen programs use it for help.
    plain(
        "show_shortcuts",
        "Keyboard shortcuts...",
        &["ctrl-shift-/", "ctrl-?"],
    ),
    plain("show_about", "About NekoTerm...", &[]),
    plain("toggle_asciinema_record", "Record terminal (.cast)", &[]),
    plain("export_asciinema", "Export recording (.cast)...", &[]),
    plain("open_cast_replay", "Open recording...", &[]),
    plain("toggle_visor", "Toggle drop-down visor", &[]),
    plain("manage_triggers", "Highlights & triggers...", &[]),
    plain("generate_ssh_key", "Generate SSH key...", &[]),
    plain("containers", "Containers (Docker / Kubernetes)...", &[]),
    plain(
        "discover_hosts",
        "Discover hosts (Tailscale / Cloud / VMs)...",
        &[],
    ),
    plain("multi_host_runner", "Multi-host runner...", &[]),
    plain("toggle_ai_assistant", "Show or hide AI assistant", &[]),
    plain("toggle_widgets", "Show or hide widgets drawer", &[]),
    plain("manage_mcp_servers", "Manage MCP servers...", &[]),
    plain("mcp_bridge_activity", "MCP live bridge activity...", &[]),
    // Ctrl+Shift+N, the common convention (Ctrl+Alt+N is AltGr+N on many keyboard layouts).
    plain("new_window", "New window", &["ctrl-shift-n"]),
    plain("move_tab_to_new_window", "Move tab to new window", &[]),
    plain("split_with_tab", "Split right with tab...", &[]),
    plain(
        "inband_send_file",
        "Send file (XMODEM / YMODEM / ZMODEM)...",
        &[],
    ),
    plain(
        "inband_receive_file",
        "Receive file (XMODEM / YMODEM)...",
        &[],
    ),
    plain("toggle_transfers", "Transfer history", &[]),
    KindInfo {
        id: "focus_panel",
        title: "Focus panel ({target})",
        args: &[ArgSpec {
            name: "target",
            ty: ArgType::Choice(&["next", "prev", "left", "right", "bottom", "terminal"]),
            default: None,
        }],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "focus_next_panel",
                title: "Focus next panel",
                args: &[("target", "next")],
                defaults: &["ctrl-shift-f11"],
            },
            Preset {
                id: "focus_prev_panel",
                title: "Focus previous panel",
                args: &[("target", "prev")],
                defaults: &["ctrl-shift-f12"],
            },
            Preset {
                id: "focus_left_panel",
                title: "Focus left panel",
                args: &[("target", "left")],
                defaults: &[],
            },
            Preset {
                id: "focus_right_panel",
                title: "Focus right panel",
                args: &[("target", "right")],
                defaults: &[],
            },
            Preset {
                id: "focus_bottom_panel",
                title: "Focus bottom panel",
                args: &[("target", "bottom")],
                defaults: &[],
            },
            Preset {
                id: "focus_terminal",
                title: "Focus active terminal",
                args: &[("target", "terminal")],
                defaults: &["ctrl-shift-f10"],
            },
        ],
    },
    KindInfo {
        id: "cycle_panel_tab",
        title: "Switch panel tab ({direction})",
        args: &[ArgSpec {
            name: "direction",
            ty: ArgType::Choice(&["next", "prev"]),
            default: None,
        }],
        defaults: &[],
        external: false,
        presets: &[
            Preset {
                id: "next_panel_tab",
                title: "Next panel tab",
                args: &[("direction", "next")],
                defaults: &["ctrl-alt-shift-pagedown"],
            },
            Preset {
                id: "prev_panel_tab",
                title: "Previous panel tab",
                args: &[("direction", "prev")],
                defaults: &["ctrl-alt-shift-pageup"],
            },
        ],
    },
    plain(
        "toggle_observe_mode",
        "Watch only (typing is not sent) / allow typing",
        &["ctrl-shift-f9"],
    ),
    plain("clear_scrollback", "Clear scrollback", &[]),
    plain("save_output_text", "Save output as text...", &[]),
];

/// Why a stored or typed action text was not accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    UnknownAction(String),
    /// The action takes no arguments (or not these).
    UnknownArg {
        action: String,
        arg: String,
    },
    DuplicateArg(String),
    MissingArg(String),
    BadValue {
        arg: String,
        why: String,
    },
    Syntax(&'static str),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Empty => write!(f, "empty action"),
            ParseError::UnknownAction(a) => write!(f, "unknown action \"{a}\""),
            ParseError::UnknownArg { action, arg } => {
                write!(f, "\"{action}\" has no argument \"{arg}\"")
            }
            ParseError::DuplicateArg(a) => write!(f, "argument \"{a}\" given twice"),
            ParseError::MissingArg(a) => write!(f, "missing argument \"{a}\""),
            ParseError::BadValue { arg, why } => write!(f, "argument \"{arg}\": {why}"),
            ParseError::Syntax(s) => write!(f, "{s}"),
        }
    }
}

/// What a matched shortcut does with this press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyPress {
    Run,
    /// A repeat of a held key for an action that does something beyond the window: swallowed.
    IgnoreRepeat,
}

/// The modifiers of a press, as (control, alt, shift, platform).
pub type ModKeys = (bool, bool, bool, bool);

/// Finds the repeats of a held key. gpui reports `KeyDownEvent::is_held` only on Wayland: on X11 a
/// held key arrives as a stream of ordinary presses (the releases the server generates between
/// them are dropped), so the app tracks it itself. A press of the key that is already down
/// (no release seen since, same modifiers) is a repeat.
///
/// Two things in gpui's X11 backend make this harder than it sounds. A repeat is a release and a
/// press together, and the release is dropped only when both arrive in one batch of events, so
/// some releases of a held key do get through ([`KeyRepeat::BOUNCE`] deals with those). And a real
/// release can be lost when the release of a modifier follows it in the same batch (a chord let
/// go all at once); the modifier-change event did not reach a listener here (under Xvfb none
/// arrived). A lost release must not lock the key out, so two more things end a hold: the press
/// of any other key ([`KeyRepeat::other_key`]; the system stops repeating a key when another goes
/// down), and a gap of more than [`KeyRepeat::WINDOW`] since the previous press. What is left:
/// after a lost release, the same shortcut pressed again within the window with no other key in
/// between is taken for a repeat (the action does not run; press it again).
#[derive(Debug, Default)]
pub struct KeyRepeat {
    down: Option<(String, ModKeys, std::time::Instant)>,
    /// When the held key was last reported released. A release is only believed once no press
    /// of the same key follows it at once: see [`KeyRepeat::BOUNCE`].
    released: Option<std::time::Instant>,
}

impl KeyRepeat {
    pub const WINDOW: std::time::Duration = std::time::Duration::from_secs(2);
    /// X11 key repeat is a release and a press with the same time stamp. gpui drops that release
    /// only when both arrive in one batch of events; split across two batches (seen under load:
    /// a 2 s hold ran a command twice) the release is delivered. So a press that follows the
    /// release of the same key by less than this is a repeat, not a new press. Nobody lets go of
    /// a key and presses it again this fast; the two events of a repeat are handled one after the
    /// other, with at most a frame drawn between them.
    pub const BOUNCE: std::time::Duration = std::time::Duration::from_millis(100);

    /// A press of `key` with `mods` at `now`: is it a repeat of a press that is still held?
    pub fn press(&mut self, key: &str, mods: ModKeys, now: std::time::Instant) -> bool {
        let released = self.released.take();
        let repeat = self.down.as_ref().is_some_and(|(k, m, at)| {
            k == key
                && *m == mods
                && now.saturating_duration_since(*at) < Self::WINDOW
                && released.is_none_or(|r| now.saturating_duration_since(r) < Self::BOUNCE)
        });
        self.down = Some((key.to_string(), mods, now));
        repeat
    }

    /// `key` was reported released at `now`.
    pub fn release(&mut self, key: &str, now: std::time::Instant) {
        if self.down.as_ref().is_some_and(|(k, _, _)| k == key) {
            self.released = Some(now);
        }
    }

    /// Some key went down. If it is not the held one, the hold is over.
    pub fn other_key(&mut self, key: &str) {
        if self.down.as_ref().is_some_and(|(k, _, _)| k != key) {
            self.clear();
        }
    }

    /// Clear any held-key state (e.g. when the window loses focus and the release goes elsewhere).
    pub fn clear(&mut self) {
        self.down = None;
        self.released = None;
    }

    /// Decide whether a press is a key repeat.
    ///
    /// On macOS, gpui sets `ev_is_held` accurately from `NSEvent::isARepeat`, and AppKit drops
    /// `keyUp` while `Cmd` (`mods.3`) is held; using the X11 fallback timer there would swallow a
    /// deliberate second `Cmd` press within [`Self::WINDOW`].
    pub fn check_held(
        &mut self,
        key: &str,
        mods: ModKeys,
        now: std::time::Instant,
        ev_is_held: bool,
        use_os_flag_only: bool,
    ) -> bool {
        if use_os_flag_only || mods.3 {
            self.clear();
            return ev_is_held;
        }
        self.press(key, mods, now) || ev_is_held
    }
}

/// The one decision about key repeat: pure so a test can prove it for every action.
pub fn key_press(held: bool, external: bool) -> KeyPress {
    if held && external {
        KeyPress::IgnoreRepeat
    } else {
        KeyPress::Run
    }
}

fn kind_by_id(id: &str) -> Option<&'static KindInfo> {
    KINDS.iter().find(|k| k.id == id)
}

use nekoterm_store::util::is_unsafe_id_char;

/// Normalise line breaks in free text sent to a terminal (`\r\n` and `\r` -> `\n`).
pub fn normalize_send_text(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Check free text against size, line-count and control-character bounds.
pub fn check_send_text(v: &str, max_bytes: usize, max_lines: usize) -> Result<(), String> {
    if v.trim().is_empty() {
        return Err("must not be empty".into());
    }
    if v.len() > max_bytes {
        return Err(format!("must be at most {max_bytes} bytes"));
    }
    if v.split('\n').count() > max_lines {
        return Err(format!("must be at most {max_lines} lines"));
    }
    if v.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return Err("cannot contain control characters except tabs and line breaks".into());
    }
    Ok(())
}

fn check_value(spec: &ArgSpec, v: &str) -> Result<(), String> {
    match spec.ty {
        ArgType::Choice(words) if words.contains(&v) => Ok(()),
        ArgType::Choice(words) => Err(format!("must be one of {}", words.join(", "))),
        // Only the canonical spelling: no sign, no leading zeros, no spaces.
        ArgType::Int { min, max } => match v.parse::<i64>() {
            Ok(n) if (min..=max).contains(&n) && n.to_string() == v => Ok(()),
            _ => Err(format!("must be a whole number from {min} to {max}")),
        },
        ArgType::BookmarkId
            if (1..=128).contains(&v.chars().count()) && !v.chars().any(is_unsafe_id_char) =>
        {
            Ok(())
        }
        ArgType::BookmarkId => {
            Err("must be 1 to 128 characters without control or hidden characters".into())
        }
        ArgType::Text {
            max_bytes,
            max_lines,
        } => check_send_text(v, max_bytes, max_lines),
    }
}

/// The words of each `Choice` argument and what they mean: the one place both directions
/// (`Action::parts` and `build`) read. The schema in [`KINDS`] lists the same words (tested).
const DIRECTIONS: &[(&str, TabDirection)] =
    &[("next", TabDirection::Next), ("prev", TabDirection::Prev)];
const PANEL_TARGETS: &[(&str, PanelTarget)] = &[
    ("next", PanelTarget::Next),
    ("prev", PanelTarget::Prev),
    ("left", PanelTarget::Left),
    ("right", PanelTarget::Right),
    ("bottom", PanelTarget::Bottom),
    ("terminal", PanelTarget::Terminal),
];
const TAB_MOVES: &[(&str, TabMove)] = &[("left", TabMove::Left), ("right", TabMove::Right)];
const SPLIT_DIRECTIONS: &[(&str, SplitDirection)] = &[
    ("right", SplitDirection::Right),
    ("down", SplitDirection::Down),
    ("auto", SplitDirection::Auto),
];
const FOCUS_TARGETS: &[(&str, FocusTarget)] = &[
    ("left", FocusTarget::Toward(Dir::Left)),
    ("right", FocusTarget::Toward(Dir::Right)),
    ("up", FocusTarget::Toward(Dir::Up)),
    ("down", FocusTarget::Toward(Dir::Down)),
    ("next", FocusTarget::Next),
    ("previous", FocusTarget::Previous),
];
const BROADCAST_SCOPES: &[(&str, BroadcastScope)] =
    &[("tab", BroadcastScope::Tab), ("all", BroadcastScope::All)];
const RESIZE_DIRECTIONS: &[(&str, Dir)] = &[
    ("left", Dir::Left),
    ("right", Dir::Right),
    ("up", Dir::Up),
    ("down", Dir::Down),
];
const FONT_CHANGES: &[(&str, FontChange)] = &[
    ("increase", FontChange::Increase),
    ("decrease", FontChange::Decrease),
    ("reset", FontChange::Reset),
];
const BOOLEANS: &[(&str, bool)] = &[("false", false), ("true", true)];
const ARRANGE_MODES: &[(&str, ArrangeMode)] = &[
    ("even_columns", ArrangeMode::EvenColumns),
    ("even_rows", ArrangeMode::EvenRows),
    ("grid", ArrangeMode::Grid),
    ("main_stack", ArrangeMode::MainStack),
    ("cascade", ArrangeMode::Cascade),
    ("tile", ArrangeMode::Tile),
];
const SNAP_ZONES: &[(&str, SnapZone)] = &[
    ("left_half", SnapZone::LeftHalf),
    ("right_half", SnapZone::RightHalf),
    ("top_half", SnapZone::TopHalf),
    ("bottom_half", SnapZone::BottomHalf),
    ("top_left", SnapZone::TopLeft),
    ("top_right", SnapZone::TopRight),
    ("bottom_left", SnapZone::BottomLeft),
    ("bottom_right", SnapZone::BottomRight),
    ("left_third", SnapZone::LeftThird),
    ("center_third", SnapZone::CenterThird),
    ("right_third", SnapZone::RightThird),
    ("full", SnapZone::Full),
];

/// The word for a value. A value missing from its table gives a word no schema accepts, so the
/// action fails `validate` instead of turning into another one.
fn word_of<T: Copy + PartialEq>(table: &[(&'static str, T)], v: T) -> String {
    table
        .iter()
        .find(|(_, t)| *t == v)
        .map_or("?", |(w, _)| *w)
        .to_string()
}

/// The value for a word; an unknown word is an error, never a default.
fn value_of<T: Copy>(table: &[(&str, T)], arg: &str, v: &str) -> Result<T, ParseError> {
    table
        .iter()
        .find(|(w, _)| *w == v)
        .map(|(_, t)| *t)
        .ok_or_else(|| ParseError::BadValue {
            arg: arg.into(),
            why: "not a known word".into(),
        })
}

/// Fill `{name}` placeholders in one pass over the template: a value that itself looks like a
/// placeholder is not expanded again, and an unknown `{...}` stays as written.
fn fill_template(template: &str, args: &[(&'static str, String)]) -> String {
    let mut rest = template;
    let mut out = String::new();
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let hit = after.find('}').and_then(|j| {
            args.iter()
                .find(|(n, _)| *n == &after[..j])
                .map(|(_, v)| (j, v))
        });
        match hit {
            Some((j, v)) => {
                out.push_str(v);
                rest = &after[j + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

impl Action {
    /// Kind id and the arguments as text, in schema order.
    fn parts(&self) -> (&'static str, Vec<(&'static str, String)>) {
        match self {
            Action::NewTab => ("new_tab", vec![]),
            Action::NewWindow => ("new_window", vec![]),
            Action::MoveTabToNewWindow => ("move_tab_to_new_window", vec![]),
            Action::SplitWithTab => ("split_with_tab", vec![]),
            Action::NewTabWithShell => ("new_tab_with_shell", vec![]),
            Action::CloseTab => ("close_tab", vec![]),
            Action::ReopenClosedTab => ("reopen_closed_tab", vec![]),
            Action::CycleTab { direction } => (
                "cycle_tab",
                vec![("direction", word_of(DIRECTIONS, *direction))],
            ),
            Action::MoveTab { direction } => (
                "move_tab",
                vec![("direction", word_of(TAB_MOVES, *direction))],
            ),
            Action::QuickConnect => ("quick_connect", vec![]),
            Action::ToggleSidebar => ("toggle_sidebar", vec![]),
            Action::ToggleQuickCommands => ("toggle_quick_commands", vec![]),
            Action::FocusSidebar => ("focus_sidebar", vec![]),
            Action::FocusSearch => ("focus_search", vec![]),
            Action::NewBookmark => ("new_bookmark", vec![]),
            Action::NewGroup => ("new_group", vec![]),
            Action::Settings => ("settings", vec![]),
            Action::CommandPalette => ("command_palette", vec![]),
            Action::ChangeFontSize { change } => (
                "change_font_size",
                vec![("change", word_of(FONT_CHANGES, *change))],
            ),
            Action::ImportExport => ("import_export", vec![]),
            Action::ImportBookmarks => ("import_bookmarks", vec![]),
            Action::SyncNow => ("sync_now", vec![]),
            Action::ImportSshConfig => ("import_ssh_config", vec![]),
            Action::Secrets => ("secrets", vec![]),
            Action::ManageKnownHosts => ("manage_known_hosts", vec![]),
            Action::LockVault => ("lock_vault", vec![]),
            Action::CancelKeychainWait => ("cancel_keychain_wait", vec![]),
            Action::Themes => ("themes", vec![]),
            Action::Reconnect => ("reconnect", vec![]),
            Action::ReconnectFresh => ("reconnect_fresh", vec![]),
            Action::ToggleLogging => ("toggle_logging", vec![]),
            Action::OpenLogFolder => ("open_log_folder", vec![]),
            Action::SerialToggleDtr => ("serial_toggle_dtr", vec![]),
            Action::SerialToggleRts => ("serial_toggle_rts", vec![]),
            Action::SerialSendBreak => ("serial_send_break", vec![]),
            Action::SerialBaudUp => ("serial_baud_up", vec![]),
            Action::SerialBaudDown => ("serial_baud_down", vec![]),
            Action::SerialToggleHexView => ("serial_toggle_hex_view", vec![]),
            Action::SerialToggleTimestamps => ("serial_toggle_timestamps", vec![]),
            Action::SerialResetCounters => ("serial_reset_counters", vec![]),
            Action::SerialSendHex => ("serial_send_hex", vec![]),
            Action::SerialSendFile => ("serial_send_file", vec![]),
            Action::TelnetDetails => ("telnet_details", vec![]),
            Action::DismissNotices => ("dismiss_notices", vec![]),
            Action::NoticeHistory => ("notice_history", vec![]),
            Action::Quit => ("quit", vec![]),
            Action::SwitchToTab { index } => ("switch_to_tab", vec![("index", index.to_string())]),
            Action::OpenBookmark { id } => ("open_bookmark", vec![("id", id.clone())]),
            Action::SplitPane { direction } => (
                "split_pane",
                vec![("direction", word_of(SPLIT_DIRECTIONS, *direction))],
            ),
            Action::SplitPaneLocal { direction } => (
                "split_pane_local",
                vec![("direction", word_of(SPLIT_DIRECTIONS, *direction))],
            ),
            Action::RenameTab => ("rename_tab", vec![]),
            Action::SaveLayout => ("save_layout", vec![]),
            Action::OpenLayout { id } => ("open_layout", vec![("id", id.clone())]),
            Action::OpenFiles => ("open_files", vec![]),
            Action::OpenFilesPane => ("open_files_pane", vec![]),
            Action::PortForwards => ("port_forwards", vec![]),
            Action::FilesArrangement => ("files_arrangement", vec![]),
            Action::FilesFollowTerminal => ("files_follow_terminal", vec![]),
            Action::FilesGoTerminalFolder => ("files_go_terminal_folder", vec![]),
            Action::ClosePane => ("close_pane", vec![]),
            Action::DetachPane => ("detach_pane", vec![]),
            Action::FocusPane { target } => (
                "focus_pane",
                vec![("target", word_of(FOCUS_TARGETS, *target))],
            ),
            Action::ResizePane { direction, step } => (
                "resize_pane",
                vec![
                    ("direction", word_of(RESIZE_DIRECTIONS, *direction)),
                    ("step", step.to_string()),
                ],
            ),
            Action::ToggleZoom => ("toggle_zoom", vec![]),
            Action::ToggleFloatPane => ("toggle_float_pane", vec![]),
            Action::Arrange { mode } => ("arrange", vec![("mode", word_of(ARRANGE_MODES, *mode))]),
            Action::SnapPane { zone } => ("snap_pane", vec![("zone", word_of(SNAP_ZONES, *zone))]),
            Action::ToggleBroadcast { scope } => (
                "toggle_broadcast",
                vec![("scope", word_of(BROADCAST_SCOPES, *scope))],
            ),
            Action::StopBroadcast => ("stop_broadcast", vec![]),
            Action::ToggleFleetDiff => ("toggle_fleet_diff", vec![]),
            Action::ToggleFlightRecorder => ("toggle_flight_recorder", vec![]),
            Action::NextTmuxWindow => ("next_tmux_window", vec![]),
            Action::PreviousTmuxWindow => ("previous_tmux_window", vec![]),
            Action::OpenTmuxSession => ("open_tmux_session", vec![]),
            Action::PreviousPrompt => ("previous_prompt", vec![]),
            Action::NextPrompt => ("next_prompt", vec![]),
            Action::CopyLastOutput => ("copy_last_output", vec![]),
            Action::FindInTerminal => ("find_in_terminal", vec![]),
            Action::SearchAllTabs => ("search_all_tabs", vec![]),
            Action::CopyMode => ("copy_mode", vec![]),
            Action::QuickSelect => ("quick_select", vec![]),
            Action::SwapPaneNext => ("swap_pane_next", vec![]),
            Action::SwapPanePrev => ("swap_pane_prev", vec![]),
            Action::RotateSplit => ("rotate_split", vec![]),
            Action::EqualizeSplits => ("equalize_splits", vec![]),
            Action::TogglePinTab => ("toggle_pin_tab", vec![]),
            Action::AssignTabGroup => ("assign_tab_group", vec![]),
            Action::ToggleVerticalTabs => ("toggle_vertical_tabs", vec![]),
            Action::ShowShellIntegration => ("show_shell_integration", vec![]),
            Action::RunQuickCommand { id } => ("run_quick_command", vec![("id", id.clone())]),
            Action::SendText { text, enter } => (
                "send_text",
                vec![("text", text.clone()), ("enter", word_of(BOOLEANS, *enter))],
            ),
            Action::CustomizeToolbar => ("customize_toolbar", vec![]),
            Action::ToggleToolbar => ("toggle_toolbar", vec![]),
            Action::CheckForUpdates => ("check_for_updates", vec![]),
            Action::OpenProfiles => ("open_profiles", vec![]),
            Action::ReportProblem => ("report_problem", vec![]),
            Action::ShowShortcuts => ("show_shortcuts", vec![]),
            Action::ShowAbout => ("show_about", vec![]),
            Action::ToggleAsciinemaRecord => ("toggle_asciinema_record", vec![]),
            Action::ExportAsciinema => ("export_asciinema", vec![]),
            Action::OpenCastReplay => ("open_cast_replay", vec![]),
            Action::ToggleVisor => ("toggle_visor", vec![]),
            Action::ManageTriggers => ("manage_triggers", vec![]),
            Action::GenerateSshKey => ("generate_ssh_key", vec![]),
            Action::Containers => ("containers", vec![]),
            Action::DiscoverHosts => ("discover_hosts", vec![]),
            Action::MultiHostRunner => ("multi_host_runner", vec![]),
            Action::ToggleAiAssistant => ("toggle_ai_assistant", vec![]),
            Action::ToggleWidgets => ("toggle_widgets", vec![]),
            Action::ManageMcpServers => ("manage_mcp_servers", vec![]),
            Action::McpBridgeActivity => ("mcp_bridge_activity", vec![]),
            Action::InbandSendFile => ("inband_send_file", vec![]),
            Action::InbandReceiveFile => ("inband_receive_file", vec![]),
            Action::ToggleTransfers => ("toggle_transfers", vec![]),
            Action::FocusPanel { target } => (
                "focus_panel",
                vec![("target", word_of(PANEL_TARGETS, *target))],
            ),
            Action::CyclePanelTab { direction } => (
                "cycle_panel_tab",
                vec![("direction", word_of(DIRECTIONS, *direction))],
            ),
            Action::ToggleObserveMode => ("toggle_observe_mode", vec![]),
            Action::ClearScrollback => ("clear_scrollback", vec![]),
            Action::SaveOutputText => ("save_output_text", vec![]),
        }
    }

    fn kind(&self) -> Option<&'static KindInfo> {
        kind_by_id(self.parts().0)
    }

    /// Does this action do something beyond the window (see [`KindInfo::external`])?
    pub fn is_external(&self) -> bool {
        self.kind().is_some_and(|k| k.external)
    }
    /// Actions that open a session or a dialog: a held key must not open dozens (a split, a
    /// reconnect, a rename dialog). They are not `external` (nothing outside the window is named).
    fn once_per_press(&self) -> bool {
        matches!(
            self,
            Action::NewWindow
                | Action::MoveTabToNewWindow
                | Action::SplitWithTab
                | Action::SplitPane { .. }
                | Action::SplitPaneLocal { .. }
                | Action::Reconnect
                | Action::ReconnectFresh
                | Action::RenameTab
                | Action::CustomizeToolbar
                | Action::ToggleToolbar
                | Action::ToggleAsciinemaRecord
                | Action::ExportAsciinema
                | Action::OpenCastReplay
                | Action::ToggleVisor
                | Action::SaveOutputText
                | Action::SaveLayout
                | Action::PortForwards
                | Action::ReopenClosedTab
                | Action::SearchAllTabs
                | Action::CopyMode
                | Action::QuickSelect
                | Action::TogglePinTab
                | Action::AssignTabGroup
                | Action::ToggleVerticalTabs
        )
    }

    /// What a key press that matched this action leads to. Key repeat (`held`: the key is being
    /// held down and the system repeats it) never runs an `external` action: one press is one
    /// run, whatever the repeat rate. The repeat is still taken (it does not reach the terminal as
    /// a typed character).
    pub fn on_key_press(&self, held: bool) -> KeyPress {
        key_press(held, self.is_external() || self.once_per_press())
    }

    /// For an `external` action that does not open a bookmark: the fixed word that stands for what
    /// it does in the confirmation record of a binding (`binding_trust::record`), in the place of a
    /// bookmark's fingerprint. A binding for it that the user made in Settings is recorded with it;
    /// one that came from a file asks first.
    pub fn fixed_fingerprint(&self) -> Option<&'static str> {
        match self {
            Action::ToggleBroadcast { .. } => Some("broadcast-typing"),
            _ => None,
        }
    }

    /// The bookmark this action opens, for the kinds that open one.
    pub fn bookmark_id(&self) -> Option<&str> {
        match self {
            Action::OpenBookmark { id } => Some(id),
            _ => None,
        }
    }

    /// The quick command this action runs, for the kind that runs one.
    pub fn quick_command_id(&self) -> Option<&str> {
        match self {
            Action::RunQuickCommand { id } => Some(id),
            _ => None,
        }
    }

    /// The saved layout this action opens, for the kind that opens one.
    pub fn layout_id(&self) -> Option<&str> {
        match self {
            Action::OpenLayout { id } => Some(id),
            _ => None,
        }
    }

    fn preset(&self) -> Option<&'static Preset> {
        let (k, args) = self.parts();
        kind_by_id(k)?.presets.iter().find(|p| {
            p.args.len() == args.len()
                && p.args
                    .iter()
                    .zip(&args)
                    .all(|((n, v), (an, av))| n == an && v == av)
        })
    }

    /// Check the arguments against the schema. Run before every execution: an action can come
    /// from an imported settings file and a value must not be trusted because it once parsed.
    pub fn validate(&self) -> Result<(), ParseError> {
        let (id, args) = self.parts();
        let kind = kind_by_id(id).ok_or_else(|| ParseError::UnknownAction(id.into()))?;
        for (name, v) in &args {
            let spec = kind.args.iter().find(|s| s.name == *name).ok_or_else(|| {
                ParseError::UnknownArg {
                    action: id.into(),
                    arg: (*name).into(),
                }
            })?;
            check_value(spec, v).map_err(|why| ParseError::BadValue {
                arg: (*name).into(),
                why,
            })?;
        }
        Ok(())
    }

    /// Human title: the preset's, or the kind's template with the arguments filled in.
    pub fn title(&self) -> String {
        if let Action::SendText { text, .. } = self {
            return format!("Send text: {}", crate::ui::display::display_text(text, 40));
        }
        if let Some(p) = self.preset() {
            return p.title.to_string();
        }
        let (id, args) = self.parts();
        fill_template(kind_by_id(id).map_or(id, |k| k.title), &args)
    }

    /// Words the palette and the Keybindings search also match, for names that changed or that
    /// stand for several things: "observe" finds Watch only; "telnet", "serial", "rdp" and "vnc"
    /// find Quick connect.
    pub fn search_aliases(&self) -> &'static str {
        match self.parts().0 {
            "toggle_observe_mode" => "observe observe mode read-only readonly lock",
            "quick_connect" => "ssh telnet serial rdp vnc connect",
            "telnet_details" => "negotiated options",
            // Names the palette used before (and the words other tools use) still find the entry.
            "secrets" => "vault password manager",
            "toggle_sidebar" => "toggle sidebar panel",
            "toggle_toolbar" => "toggle toolbar",
            "toggle_fleet_diff" => "toggle fleet diff",
            "toggle_flight_recorder" => "flight recorder timeline postmortem",
            "toggle_ai_assistant" => "toggle ai assistant",
            "toggle_widgets" => "toggle widgets drawer",
            "reconnect_fresh" => "independent new ssh connection",
            "notice_history" => "notice history",
            "reopen_closed_tab" => "undo close tab restore closed tab",
            "copy_mode" => "vi mode keyboard selection scrollback copy",
            "quick_select" => "hints overlay url hash path copy paste",
            _ => "",
        }
    }

    /// Default chords (only argument-free kinds and presets have any).
    pub fn defaults(&self) -> &'static [&'static str] {
        if let Action::SwitchToTab { index } = self {
            return os_defaults::SWITCH_TAB
                .get(usize::from(*index).wrapping_sub(1))
                .copied()
                .unwrap_or(&[]);
        }
        if let Some(p) = self.preset() {
            return p.defaults;
        }
        match self.kind() {
            Some(k) if k.args.is_empty() => k.defaults,
            _ => &[],
        }
    }

    /// The stable text form (see the module docs).
    pub fn text(&self) -> String {
        if let Some(p) = self.preset() {
            return p.id.to_string();
        }
        let (id, args) = self.parts();
        if args.is_empty() {
            return id.to_string();
        }
        let list: Vec<String> = args
            .iter()
            .map(|(n, v)| format!("{n}={}", pct_encode(v)))
            .collect();
        format!("{id}:{}", list.join(","))
    }
}

fn pct_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn pct_decode(s: &str) -> Result<String, ParseError> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                // Exactly two hex digits (`u8::from_str_radix` would also take `+1`).
                let hex = match (b.get(i + 1), b.get(i + 2)) {
                    (Some(h), Some(l)) if h.is_ascii_hexdigit() && l.is_ascii_hexdigit() => {
                        (hex_val(*h) << 4) | hex_val(*l)
                    }
                    _ => return Err(ParseError::Syntax("bad %XX escape in a value")),
                };
                out.push(hex);
                i += 3;
            }
            c if c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'~' | b'-') => {
                out.push(c);
                i += 1;
            }
            _ => {
                return Err(ParseError::Syntax(
                    "a value may hold only letters, digits and . _ ~ - (anything else as %XX)",
                ));
            }
        }
    }
    String::from_utf8(out).map_err(|_| ParseError::Syntax("a value is not valid UTF-8"))
}

fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        _ => b - b'A' + 10,
    }
}

/// Ids of dropped actions (kinds and presets) and the id that now stands for each, with the same
/// arguments. "Split pane ... with the same bookmark" went after rc.4: a plain split of an SSH,
/// telnet or serial pane opens the same host.
const RETIRED: &[(&str, &str)] = &[
    ("split_pane_same_bookmark", "split_pane"),
    ("split_right_same_bookmark", "split_right"),
    ("split_down_same_bookmark", "split_down"),
    ("split_auto_same_bookmark", "split_auto"),
];

/// The id that stands for `id` now: itself, or its replacement when it is [`RETIRED`].
fn current_id(id: &str) -> &str {
    RETIRED
        .iter()
        .find(|(old, _)| *old == id)
        .map_or(id, |(_, new)| new)
}

/// Does the stored text name a [`RETIRED`] action (whatever its arguments)?
fn is_retired(text: &str) -> bool {
    let id = text.split_once(':').map_or(text, |(id, _)| id);
    RETIRED.iter().any(|(old, _)| *old == id)
}

/// Parse the text form. Accepts every id stored before arguments existed, and every
/// [`RETIRED`] id (as the action that replaced it). Strict: no surrounding whitespace, no raw
/// separators in values (see the module docs).
pub fn parse(text: &str) -> Result<Action, ParseError> {
    if text.is_empty() {
        return Err(ParseError::Empty);
    }
    if text.len() > MAX_ACTION_LEN {
        return Err(ParseError::Syntax("the text is too long"));
    }
    let (id, rest) = match text.split_once(':') {
        Some((id, rest)) => (current_id(id), Some(rest)),
        None => (current_id(text), None),
    };
    let mut given: Vec<(String, String)> = Vec::new();
    if let Some(rest) = rest {
        if rest.is_empty() {
            return Err(ParseError::Syntax("arguments expected after \":\""));
        }
        for item in rest.split(',') {
            let (n, v) = item
                .split_once('=')
                .ok_or(ParseError::Syntax("an argument must look like name=value"))?;
            if given.iter().any(|(g, _)| g == n) {
                return Err(ParseError::DuplicateArg(n.into()));
            }
            given.push((n.to_string(), pct_decode(v)?));
        }
    }
    // A preset id stands for its fixed arguments and takes none of its own.
    for k in KINDS {
        if let Some(p) = k.presets.iter().find(|p| p.id == id) {
            if let Some((n, _)) = given.first() {
                return Err(ParseError::UnknownArg {
                    action: id.into(),
                    arg: n.clone(),
                });
            }
            return build(
                k,
                p.args
                    .iter()
                    .map(|(n, v)| (n.to_string(), v.to_string()))
                    .collect(),
            );
        }
    }
    let kind = kind_by_id(id).ok_or_else(|| ParseError::UnknownAction(id.into()))?;
    build(kind, given)
}

fn build(kind: &'static KindInfo, given: Vec<(String, String)>) -> Result<Action, ParseError> {
    for (n, _) in &given {
        if !kind.args.iter().any(|s| s.name == n) {
            return Err(ParseError::UnknownArg {
                action: kind.id.into(),
                arg: n.clone(),
            });
        }
    }
    let mut vals: BTreeMap<&str, String> = BTreeMap::new();
    for spec in kind.args {
        let v = match given.iter().find(|(n, _)| n == spec.name) {
            Some((_, v)) => v.clone(),
            None => spec
                .default
                .map(str::to_string)
                .ok_or_else(|| ParseError::MissingArg(spec.name.into()))?,
        };
        check_value(spec, &v).map_err(|why| ParseError::BadValue {
            arg: spec.name.into(),
            why,
        })?;
        vals.insert(spec.name, v);
    }
    // Every schema argument is in `vals` (checked above); a name that is not is an error here,
    // so an arm of this match can never run on a made-up default.
    let get = |n: &str| {
        vals.get(n)
            .map(String::as_str)
            .ok_or_else(|| ParseError::MissingArg(n.into()))
    };
    let action = match kind.id {
        "new_tab" => Action::NewTab,
        "new_window" => Action::NewWindow,
        "move_tab_to_new_window" => Action::MoveTabToNewWindow,
        "split_with_tab" => Action::SplitWithTab,
        "new_tab_with_shell" => Action::NewTabWithShell,
        "close_tab" => Action::CloseTab,
        "reopen_closed_tab" => Action::ReopenClosedTab,
        "cycle_tab" => Action::CycleTab {
            direction: value_of(DIRECTIONS, "direction", get("direction")?)?,
        },
        "move_tab" => Action::MoveTab {
            direction: value_of(TAB_MOVES, "direction", get("direction")?)?,
        },
        "quick_connect" => Action::QuickConnect,
        "toggle_sidebar" => Action::ToggleSidebar,
        "toggle_quick_commands" => Action::ToggleQuickCommands,
        "focus_sidebar" => Action::FocusSidebar,
        "focus_search" => Action::FocusSearch,
        "new_bookmark" => Action::NewBookmark,
        "new_group" => Action::NewGroup,
        "settings" => Action::Settings,
        "command_palette" => Action::CommandPalette,
        "change_font_size" => Action::ChangeFontSize {
            change: value_of(FONT_CHANGES, "change", get("change")?)?,
        },
        "import_export" => Action::ImportExport,
        "import_bookmarks" => Action::ImportBookmarks,
        "sync_now" => Action::SyncNow,
        "import_ssh_config" => Action::ImportSshConfig,
        "secrets" => Action::Secrets,
        "manage_known_hosts" => Action::ManageKnownHosts,
        "lock_vault" => Action::LockVault,
        "cancel_keychain_wait" => Action::CancelKeychainWait,
        "themes" => Action::Themes,
        "reconnect" => Action::Reconnect,
        "reconnect_fresh" => Action::ReconnectFresh,
        "toggle_logging" => Action::ToggleLogging,
        "open_log_folder" => Action::OpenLogFolder,
        "serial_toggle_dtr" => Action::SerialToggleDtr,
        "serial_toggle_rts" => Action::SerialToggleRts,
        "serial_send_break" => Action::SerialSendBreak,
        "serial_baud_up" => Action::SerialBaudUp,
        "serial_baud_down" => Action::SerialBaudDown,
        "serial_toggle_hex_view" => Action::SerialToggleHexView,
        "serial_toggle_timestamps" => Action::SerialToggleTimestamps,
        "serial_reset_counters" => Action::SerialResetCounters,
        "serial_send_hex" => Action::SerialSendHex,
        "serial_send_file" => Action::SerialSendFile,
        "telnet_details" => Action::TelnetDetails,
        "dismiss_notices" => Action::DismissNotices,
        "notice_history" => Action::NoticeHistory,
        "quit" => Action::Quit,
        "switch_to_tab" => Action::SwitchToTab {
            index: get("index")?.parse().map_err(|_| ParseError::BadValue {
                arg: "index".into(),
                why: "not a whole number".into(),
            })?,
        },
        "open_bookmark" => Action::OpenBookmark {
            id: get("id")?.to_string(),
        },
        "split_pane" => Action::SplitPane {
            direction: value_of(SPLIT_DIRECTIONS, "direction", get("direction")?)?,
        },
        "split_pane_local" => Action::SplitPaneLocal {
            direction: value_of(SPLIT_DIRECTIONS, "direction", get("direction")?)?,
        },
        "rename_tab" => Action::RenameTab,
        "save_layout" => Action::SaveLayout,
        "open_layout" => Action::OpenLayout {
            id: get("id")?.to_string(),
        },
        "open_files" => Action::OpenFiles,
        "open_files_pane" => Action::OpenFilesPane,
        "port_forwards" => Action::PortForwards,
        "files_arrangement" => Action::FilesArrangement,
        "files_follow_terminal" => Action::FilesFollowTerminal,
        "files_go_terminal_folder" => Action::FilesGoTerminalFolder,
        "close_pane" => Action::ClosePane,
        "detach_pane" => Action::DetachPane,
        "focus_pane" => Action::FocusPane {
            target: value_of(FOCUS_TARGETS, "target", get("target")?)?,
        },
        "resize_pane" => Action::ResizePane {
            direction: value_of(RESIZE_DIRECTIONS, "direction", get("direction")?)?,
            step: get("step")?.parse().map_err(|_| ParseError::BadValue {
                arg: "step".into(),
                why: "not a whole number".into(),
            })?,
        },
        "toggle_zoom" => Action::ToggleZoom,
        "toggle_float_pane" => Action::ToggleFloatPane,
        "arrange" => Action::Arrange {
            mode: value_of(ARRANGE_MODES, "mode", get("mode")?)?,
        },
        "snap_pane" => Action::SnapPane {
            zone: value_of(SNAP_ZONES, "zone", get("zone")?)?,
        },
        "toggle_broadcast" => Action::ToggleBroadcast {
            scope: value_of(BROADCAST_SCOPES, "scope", get("scope")?)?,
        },
        "stop_broadcast" => Action::StopBroadcast,
        "toggle_fleet_diff" => Action::ToggleFleetDiff,
        "toggle_flight_recorder" => Action::ToggleFlightRecorder,
        "next_tmux_window" => Action::NextTmuxWindow,
        "previous_tmux_window" => Action::PreviousTmuxWindow,
        "open_tmux_session" => Action::OpenTmuxSession,
        "previous_prompt" => Action::PreviousPrompt,
        "next_prompt" => Action::NextPrompt,
        "copy_last_output" => Action::CopyLastOutput,
        "find_in_terminal" => Action::FindInTerminal,
        "search_all_tabs" => Action::SearchAllTabs,
        "copy_mode" => Action::CopyMode,
        "quick_select" => Action::QuickSelect,
        "swap_pane_next" => Action::SwapPaneNext,
        "swap_pane_prev" => Action::SwapPanePrev,
        "rotate_split" => Action::RotateSplit,
        "equalize_splits" => Action::EqualizeSplits,
        "toggle_pin_tab" => Action::TogglePinTab,
        "assign_tab_group" => Action::AssignTabGroup,
        "toggle_vertical_tabs" => Action::ToggleVerticalTabs,
        "show_shell_integration" => Action::ShowShellIntegration,
        "run_quick_command" => Action::RunQuickCommand {
            id: get("id")?.to_string(),
        },
        "send_text" => Action::SendText {
            text: get("text")?.to_string(),
            enter: value_of(BOOLEANS, "enter", get("enter")?)?,
        },
        "customize_toolbar" => Action::CustomizeToolbar,
        "toggle_toolbar" => Action::ToggleToolbar,
        "check_for_updates" => Action::CheckForUpdates,
        "open_profiles" => Action::OpenProfiles,
        "report_problem" => Action::ReportProblem,
        "show_shortcuts" => Action::ShowShortcuts,
        "show_about" => Action::ShowAbout,
        "toggle_asciinema_record" => Action::ToggleAsciinemaRecord,
        "export_asciinema" => Action::ExportAsciinema,
        "open_cast_replay" => Action::OpenCastReplay,
        "toggle_visor" => Action::ToggleVisor,
        "manage_triggers" => Action::ManageTriggers,
        "generate_ssh_key" => Action::GenerateSshKey,
        "containers" => Action::Containers,
        "discover_hosts" => Action::DiscoverHosts,
        "multi_host_runner" => Action::MultiHostRunner,
        "toggle_ai_assistant" => Action::ToggleAiAssistant,
        "toggle_widgets" => Action::ToggleWidgets,
        "manage_mcp_servers" => Action::ManageMcpServers,
        "mcp_bridge_activity" => Action::McpBridgeActivity,
        "inband_send_file" => Action::InbandSendFile,
        "inband_receive_file" => Action::InbandReceiveFile,
        "toggle_transfers" => Action::ToggleTransfers,
        "focus_panel" => Action::FocusPanel {
            target: value_of(PANEL_TARGETS, "target", get("target")?)?,
        },
        "cycle_panel_tab" => Action::CyclePanelTab {
            direction: value_of(DIRECTIONS, "direction", get("direction")?)?,
        },
        "toggle_observe_mode" => Action::ToggleObserveMode,
        "clear_scrollback" => Action::ClearScrollback,
        "save_output_text" => Action::SaveOutputText,
        other => return Err(ParseError::UnknownAction(other.into())),
    };
    Ok(action)
}

/// Every instance that is listed without asking for an argument, in registry order: the
/// palette entries and the keybinding rows. Argument-free kinds, presets, and kinds whose
/// arguments all have a small fixed set of values (one entry per value). Kinds with open
/// arguments (a bookmark id) are not listed; they exist as stored bindings and, later, toolbar
/// buttons.
pub fn listed() -> Vec<Action> {
    listed_ref().to_vec()
}

fn listed_ref() -> &'static [Action] {
    static LISTED: OnceLock<Vec<Action>> = OnceLock::new();
    LISTED.get_or_init(compute_listed)
}

fn compute_listed() -> Vec<Action> {
    let mut out = Vec::new();
    for k in KINDS {
        if k.args.is_empty() {
            out.extend(parse(k.id).ok());
        } else if !k.presets.is_empty() {
            out.extend(k.presets.iter().filter_map(|p| parse(p.id).ok()));
        } else if let [spec] = k.args {
            let values: Vec<String> = match spec.ty {
                ArgType::Choice(w) => w.iter().map(|s| s.to_string()).collect(),
                ArgType::Int { min, max } if max - min < 16 => {
                    (min..=max).map(|n| n.to_string()).collect()
                }
                _ => Vec::new(),
            };
            out.extend(
                values
                    .into_iter()
                    .filter_map(|v| build(k, vec![(spec.name.to_string(), v)]).ok()),
            );
        }
    }
    out
}

/// A parsed key chord.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Chord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub platform: bool,
    pub key: String,
}

/// Display name for the platform modifier (`Cmd` on macOS, `Super` elsewhere).
pub fn platform_modifier_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd"
    } else {
        "Super"
    }
}

impl Chord {
    pub fn parse(s: &str) -> Option<Chord> {
        let s = s.trim().to_lowercase();
        if s.is_empty() {
            return None;
        }
        let mut c = Chord {
            ctrl: false,
            alt: false,
            shift: false,
            platform: false,
            key: String::new(),
        };
        // The key may itself be "-" ("ctrl--"), so split from the left on known modifiers only.
        let mut rest = s.as_str();
        loop {
            if let Some(r) = rest.strip_prefix("ctrl-") {
                c.ctrl = true;
                rest = r;
            } else if let Some(r) = rest.strip_prefix("alt-") {
                c.alt = true;
                rest = r;
            } else if let Some(r) = rest.strip_prefix("shift-") {
                c.shift = true;
                rest = r;
            } else if let Some(r) = rest
                .strip_prefix("cmd-")
                .or_else(|| rest.strip_prefix("super-"))
            {
                c.platform = true;
                rest = r;
            } else {
                break;
            }
        }
        if rest.is_empty() || rest.contains(char::is_whitespace) {
            return None;
        }
        c.key = rest.to_string();
        Some(c)
    }

    /// From a key press without the platform modifier. `key` is gpui's key name.
    #[cfg(test)]
    pub fn from_key(key: &str, ctrl: bool, alt: bool, shift: bool) -> Chord {
        Self::from_modifiers(key, ctrl, alt, shift, false)
    }

    /// From a key press with all modifiers (`platform` is Cmd on macOS, Super/Win elsewhere).
    pub fn from_modifiers(key: &str, ctrl: bool, alt: bool, shift: bool, platform: bool) -> Chord {
        Chord {
            ctrl,
            alt,
            shift,
            platform,
            key: key.to_lowercase(),
        }
    }

    pub fn to_string_canonical(&self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s += "ctrl-";
        }
        if self.alt {
            s += "alt-";
        }
        if self.platform {
            s += "cmd-";
        }
        if self.shift {
            s += "shift-";
        }
        s + &self.key
    }

    /// Display form, `Ctrl+Shift+T` (or `Cmd+Q` on macOS).
    pub fn pretty(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".into());
        }
        if self.alt {
            parts.push("Alt".into());
        }
        if self.platform {
            parts.push(platform_modifier_label().into());
        }
        if self.shift {
            parts.push("Shift".into());
        }
        let mut k = self.key.clone();
        if let Some(named) = two_word_key(&k) {
            k = named.to_string();
        } else if k.chars().count() == 1 {
            k = k.to_uppercase();
        } else if let Some(f) = k.get(..1) {
            k = f.to_uppercase() + &k[1..];
        }
        parts.push(k);
        parts.join("+")
    }
}

/// Key names of two words, written the way keyboards label them.
fn two_word_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        _ => return None,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindError {
    Unparsable,
    /// The key name is not one a key press produces.
    UnknownKey,
    /// Needs Ctrl or Alt (a bare key would be typed into the terminal).
    NeedsModifier,
    /// Ctrl+letter without Shift/Alt belongs to the shell (Ctrl+C, Ctrl+D, ...).
    ReservedByTerminal,
    Conflict(Action),
    /// Valid, but terminal programs use this key (the text says which): binding it needs an
    /// explicit confirmation.
    TerminalNeeds(&'static str),
    /// This action must keep a shortcut: without it the settings or the command palette
    /// would be unreachable from the keyboard.
    Essential(Action),
    /// No action may take over copy and paste.
    ShadowsClipboard(&'static str),
}

/// Actions that must always have a shortcut (the way back into every other setting).
pub const ESSENTIAL: &[Action] = &[Action::Settings, Action::CommandPalette];

/// Actions that keep their default chord when a stored binding would leave them without a
/// working one (a conflict disables both bindings). Those without a default chord (the vault lock)
/// have nothing to keep.
pub const PROTECTED: &[Action] = &[
    Action::Settings,
    Action::CommandPalette,
    Action::Quit,
    Action::LockVault,
];

/// Chords that copy, paste, or select all in the terminal.
pub fn shadows_clipboard(c: &Chord) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    if !c.ctrl && !c.alt && !c.shift && c.platform && matches!(c.key.as_str(), "c" | "v" | "a") {
        return Some(
            "it would take over Cmd+C / Cmd+V / Cmd+A, which copy, paste and select all in the terminal",
        );
    }
    match (c.ctrl, c.alt, c.shift, c.platform, c.key.as_str()) {
        (true, false, true, false, "c" | "v") => Some(
            "it would take over Ctrl+Shift+C / Ctrl+Shift+V, which copy and paste in the terminal",
        ),
        (true, false, false, false, "insert") | (false, false, true, false, "insert") => Some(
            "it would take over Ctrl+Insert / Shift+Insert, which copy and paste in the terminal",
        ),
        _ => None,
    }
}

/// Why a chord that is allowed to be bound still collides with what terminal programs expect.
pub fn terminal_use(c: &Chord) -> Option<&'static str> {
    if c.platform {
        return None;
    }
    let single = c.key.chars().count() == 1;
    let letter_or_digit = single && c.key.chars().all(|ch| ch.is_ascii_alphanumeric());
    if is_function_key(&c.key) && !c.ctrl && !c.alt && !c.shift {
        return Some(
            "plain function keys are used by full-screen programs (F1 help, F10 menus in htop, mc, vim)",
        );
    }
    if matches!(
        c.key.as_str(),
        "enter" | "tab" | "escape" | "backspace" | "space"
    ) && (c.ctrl || c.alt)
    {
        return Some(
            "Enter, Tab, Escape, Backspace and Space with Ctrl or Alt are sent to the program in the terminal",
        );
    }
    if c.alt && !c.ctrl && letter_or_digit {
        return Some(
            "Alt+letter is how shells and editors (readline, Emacs) receive their meta keys, for example word movement",
        );
    }
    if c.ctrl && !c.alt && matches!(c.key.as_str(), "\\" | "]" | "[" | "^" | "_" | "@") {
        return Some(
            "this is a control character (Ctrl+\\ quits a program, Ctrl+] is telnet's escape)",
        );
    }
    if c.ctrl
        && !c.alt
        && matches!(
            c.key.as_str(),
            "left" | "right" | "up" | "down" | "home" | "end" | "delete" | "pageup" | "pagedown"
        )
    {
        return Some(
            "Ctrl with arrows, Home, End, Delete or Page keys moves by words or lines in shells and editors",
        );
    }
    None
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BindError::Unparsable => write!(f, "that is not a key combination"),
            BindError::UnknownKey => write!(f, "that is not a key this keyboard can produce"),
            BindError::NeedsModifier => {
                #[cfg(target_os = "macos")]
                {
                    write!(
                        f,
                        "use Cmd, Ctrl or Alt with the key; a bare key would be typed into the terminal"
                    )
                }
                #[cfg(not(target_os = "macos"))]
                {
                    write!(
                        f,
                        "use Ctrl or Alt with the key; a bare key would be typed into the terminal"
                    )
                }
            }
            BindError::ReservedByTerminal => write!(
                f,
                "Ctrl+letter is used by the shell (Ctrl+C, Ctrl+D, ...); add Shift or Alt"
            ),
            BindError::Conflict(a) => write!(f, "already used by \"{}\"", a.title()),
            BindError::TerminalNeeds(why) => write!(f, "{why}"),
            BindError::ShadowsClipboard(why) => write!(f, "{why}"),
            BindError::Essential(a) => write!(
                f,
                "\"{}\" must keep a shortcut: otherwise the settings, the command palette, quit or the vault lock could not be reached from the keyboard",
                a.title()
            ),
        }
    }
}

/// A stored binding that was not accepted. Kept verbatim (see [`Keymap::overrides`]) and shown;
/// the text is untrusted, so show it through the display sanitiser with a length cap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyProblem {
    pub key: String,
    pub value: String,
    pub reason: String,
    /// Not an entry but the summary of this many stored entries beyond [`MAX_BINDINGS`] (then
    /// `key` and `value` are empty and mean nothing: a stored key may legitimately be empty).
    pub over_limit: usize,
}

/// The rules every chord must pass, whether the recorder captured it or a settings file
/// stores it: a modifier (or a function key), and Ctrl+letter is the shell's.
pub fn chord_rules(c: &Chord) -> Result<(), BindError> {
    if !is_known_key(&c.key) {
        return Err(BindError::UnknownKey);
    }
    if !c.ctrl && !c.alt && !c.platform && !is_function_key(&c.key) {
        return Err(BindError::NeedsModifier);
    }
    if c.ctrl
        && !c.alt
        && !c.shift
        && !c.platform
        && c.key.chars().count() == 1
        && c.key.chars().all(|ch| ch.is_ascii_alphabetic())
    {
        return Err(BindError::ReservedByTerminal);
    }
    Ok(())
}

/// The key names a key press can produce (what gpui reports): letters, digits, the punctuation
/// keys, the named keys and F1 to F24. The recorder and the stored chords both go through
/// [`chord_rules`], so a stored chord nobody could press is refused the way the recorder refuses it.
pub fn is_known_key(k: &str) -> bool {
    const NAMED: &[&str] = &[
        "enter",
        "tab",
        "escape",
        "backspace",
        "delete",
        "space",
        "up",
        "down",
        "left",
        "right",
        "home",
        "end",
        "pageup",
        "pagedown",
        "insert",
    ];
    let mut chars = k.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return c.is_ascii_lowercase() || c.is_ascii_digit() || c.is_ascii_punctuation();
    }
    if NAMED.contains(&k) {
        return true;
    }
    is_function_key(k) && k[1..].parse::<u32>().is_ok_and(|n| (1..=24).contains(&n))
}

/// A stored chord text: `""` is "unbound"; anything else must parse and obey [`chord_rules`]
/// and may not take over copy and paste (whatever the action does).
fn stored_chord(v: &str) -> Result<Vec<Chord>, String> {
    if v.is_empty() {
        return Ok(Vec::new());
    }
    let c = Chord::parse(v).ok_or("not a key combination")?;
    chord_rules(&c).map_err(|e| e.to_string())?;
    if let Some(why) = shadows_clipboard(&c) {
        return Err(why.to_string());
    }
    Ok(vec![c])
}

/// Chords that moved from one action to another in the new-user pass: the new owner does not take
/// the chord when the user had unbound the old owner (stored `""`), which frees the chord for the
/// program in the terminal. `(new owner, chord, old owner)`.
const MOVED_CHORDS: &[(Action, &str, Action)] = &[
    (Action::FindInTerminal, "ctrl-shift-f", Action::FocusSearch),
    (Action::ClosePane, "ctrl-shift-w", Action::CloseTab),
    (Action::NewWindow, "ctrl-shift-n", Action::QuickConnect),
];

/// Default chords that a later version added to an action that existed without one. A stored
/// binding of the user's on the same chord keeps it (see
/// `Keymap::drop_new_defaults_taken_by_user_bindings`).
const NEW_DEFAULTS: &[(Action, &str)] = &[
    (Action::OpenFiles, "ctrl-shift-y"),
    (
        Action::MoveTab {
            direction: TabMove::Left,
        },
        "ctrl-alt-pageup",
    ),
    (
        Action::MoveTab {
            direction: TabMove::Right,
        },
        "ctrl-alt-pagedown",
    ),
    (Action::SwitchToTab { index: 1 }, "ctrl-alt-1"),
    (Action::SwitchToTab { index: 2 }, "ctrl-alt-2"),
    (Action::SwitchToTab { index: 3 }, "ctrl-alt-3"),
    (Action::SwitchToTab { index: 4 }, "ctrl-alt-4"),
    (Action::SwitchToTab { index: 5 }, "ctrl-alt-5"),
    (Action::SwitchToTab { index: 6 }, "ctrl-alt-6"),
    (Action::SwitchToTab { index: 7 }, "ctrl-alt-7"),
    (Action::SwitchToTab { index: 8 }, "ctrl-alt-8"),
    (Action::SwitchToTab { index: 9 }, "ctrl-alt-9"),
    // rc.4: keys for actions that had none.
    (Action::Reconnect, "ctrl-shift-r"),
    (Action::NewGroup, "ctrl-shift-f6"),
    (
        Action::ToggleBroadcast {
            scope: BroadcastScope::Tab,
        },
        "ctrl-shift-f3",
    ),
    (
        Action::ToggleBroadcast {
            scope: BroadcastScope::All,
        },
        "ctrl-shift-f4",
    ),
    (Action::StopBroadcast, "ctrl-shift-f5"),
    // Floating panes & edge snapping: added with Wave 4 so user bindings on these chords win.
    (Action::ToggleFloatPane, "ctrl-shift-f7"),
    (Action::ToggleQuickCommands, "ctrl-shift-f8"),
    // The new-user pass (the owner, 2026-12-02): keys moved to the common terminal conventions.
    // A user's own binding on one of these chords keeps it.
    (Action::FindInTerminal, "ctrl-shift-f"),
    (Action::ClosePane, "ctrl-shift-w"),
    (Action::NewWindow, "ctrl-shift-n"),
    (Action::QuickConnect, "ctrl-shift-g"),
    (Action::FocusSearch, "ctrl-shift-l"),
    // Panel keyboard navigation (v0.1.1): added later so user bindings win.
    (
        Action::FocusPanel {
            target: PanelTarget::Next,
        },
        "ctrl-shift-f11",
    ),
    (
        Action::FocusPanel {
            target: PanelTarget::Prev,
        },
        "ctrl-shift-f12",
    ),
    (
        Action::FocusPanel {
            target: PanelTarget::Terminal,
        },
        "ctrl-shift-f10",
    ),
    (
        Action::CyclePanelTab {
            direction: TabDirection::Next,
        },
        "ctrl-alt-shift-pagedown",
    ),
    (
        Action::CyclePanelTab {
            direction: TabDirection::Prev,
        },
        "ctrl-alt-shift-pageup",
    ),
    #[cfg(target_os = "macos")]
    (Action::SwitchToTab { index: 1 }, "cmd-1"),
    #[cfg(target_os = "macos")]
    (Action::SwitchToTab { index: 2 }, "cmd-2"),
    #[cfg(target_os = "macos")]
    (Action::SwitchToTab { index: 3 }, "cmd-3"),
    #[cfg(target_os = "macos")]
    (Action::SwitchToTab { index: 4 }, "cmd-4"),
    #[cfg(target_os = "macos")]
    (Action::SwitchToTab { index: 5 }, "cmd-5"),
    #[cfg(target_os = "macos")]
    (Action::SwitchToTab { index: 6 }, "cmd-6"),
    #[cfg(target_os = "macos")]
    (Action::SwitchToTab { index: 7 }, "cmd-7"),
    #[cfg(target_os = "macos")]
    (Action::SwitchToTab { index: 8 }, "cmd-8"),
    #[cfg(target_os = "macos")]
    (Action::SwitchToTab { index: 9 }, "cmd-9"),
    (Action::ReopenClosedTab, "ctrl-shift-a"),
    #[cfg(target_os = "macos")]
    (Action::ReopenClosedTab, "cmd-shift-t"),
    (Action::CopyMode, "ctrl-shift-m"),
    #[cfg(target_os = "macos")]
    (Action::CopyMode, "cmd-shift-m"),
    (Action::QuickSelect, "ctrl-shift-i"),
    #[cfg(target_os = "macos")]
    (Action::QuickSelect, "cmd-shift-i"),
];

fn default_chords(a: &Action) -> Vec<Chord> {
    a.defaults()
        .iter()
        .filter_map(|d| Chord::parse(d))
        .collect()
}

/// A stored binding as an import preview shows it (all text is untrusted: sanitise it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredLine {
    /// The action's title, or the stored key when it is not understood.
    pub title: String,
    /// The chord as the user would read it (`Alt+1`), `unbound`, or the stored text.
    pub chord: String,
    /// The action does something beyond the window and will ask before its first run.
    pub external: bool,
    /// Why it would not be applied, if it would not.
    pub refused: Option<String>,
    /// The chord is one terminal programs use (applied all the same; the user is told).
    pub terminal_use: Option<&'static str>,
}

/// Describe the stored binding `key` = `chord` the way [`Keymap::from_overrides`] will read it
/// (shared with it, so the preview and the result cannot disagree about what is refused).
pub fn describe_stored(key: &str, chord: &str) -> StoredLine {
    let (title, external, mut refused) = match parse(key) {
        Ok(a) => (a.title(), a.is_external(), None),
        Err(e) => (key.to_string(), false, Some(e.to_string())),
    };
    let mut terminal = None;
    let shown = match stored_chord(chord) {
        Ok(v) => {
            terminal = v.first().and_then(terminal_use);
            v.first().map_or("unbound".to_string(), Chord::pretty)
        }
        Err(why) => {
            refused.get_or_insert(why);
            chord.to_string()
        }
    };
    if refused.is_none()
        && chord.is_empty()
        && let Ok(a) = parse(key)
        && PROTECTED.contains(&a)
        && !default_chords(&a).is_empty()
    {
        refused = Some(format!(
            "\"{}\" must keep a working shortcut and cannot be unbound",
            a.title()
        ));
    }
    StoredLine {
        title,
        chord: shown,
        external,
        refused,
        terminal_use: terminal,
    }
}

/// Defaults plus the user's overrides.
#[derive(Clone, Debug, Default)]
pub struct Keymap {
    /// action -> chords (an override replaces the defaults with exactly one chord;
    /// an empty override string unbinds the action). Holds every [`listed`] action and any
    /// further action (with arguments) the user bound.
    bound: BTreeMap<Action, Vec<Chord>>,
    /// chord -> every action bound to it (more than one: a conflict that runs neither).
    index: HashMap<Chord, Vec<Action>>,
    /// Stored entries that were not applied, written back unchanged.
    unparsed: BTreeMap<String, String>,
    problems: Vec<KeyProblem>,
    /// Problems beyond [`MAX_PROBLEMS`]: counted, not listed.
    unlisted_problems: usize,
    /// Stored keys beyond [`MAX_BINDINGS`]: kept as stored, deleted by [`Keymap::remove_over_limit`].
    over_limit_keys: Vec<String>,
    /// Stored entries for a [`RETIRED`] action that were applied to the action replacing it,
    /// written back unchanged until that action's key is changed.
    retired: BTreeMap<String, String>,
    /// The chords those entries added to an action, after its own (not part of what it stores).
    retired_chords: BTreeMap<Action, Vec<Chord>>,
}

impl Keymap {
    /// Keys are action texts (see the module docs); `id` keys are the ones stored before
    /// actions had arguments. Everything in `overrides` is untrusted.
    pub fn from_overrides(overrides: &BTreeMap<String, String>) -> Keymap {
        let mut km = Keymap::default();
        for a in listed_ref() {
            km.bound.insert(a.clone(), default_chords(a));
        }
        let listed_texts: HashSet<String> = listed_ref().iter().map(Action::text).collect();

        // Read the entries: group them by the action they name.
        let mut groups: BTreeMap<Action, Vec<(&String, &String)>> = BTreeMap::new();
        // Entries that name a RETIRED action: applied on top, after the rest (`apply_retired`).
        let mut retired: Vec<(Action, &String, &String)> = Vec::new();
        let (mut extra_seen, mut over_limit) = (0usize, 0usize);
        for (k, v) in overrides {
            if !listed_texts.contains(k) {
                if extra_seen >= MAX_BINDINGS {
                    over_limit += 1;
                    km.unparsed.insert(k.clone(), v.clone());
                    km.over_limit_keys.push(k.clone());
                    continue;
                }
                extra_seen += 1;
            }
            if k.len() > MAX_KEY_LEN || v.len() > MAX_VALUE_LEN {
                km.reject(k, v, "too long to be a keybinding".into());
                continue;
            }
            match parse(k) {
                Ok(a) if is_retired(k) => retired.push((a, k, v)),
                Ok(a) => groups.entry(a).or_default().push((k, v)),
                Err(e) => km.reject(k, v, e.to_string()),
            }
        }
        if over_limit > 0 {
            km.problems.push(KeyProblem {
                key: String::new(),
                value: String::new(),
                reason: format!(
                    "{over_limit} more stored keybindings were not read (at most {MAX_BINDINGS} are); they are kept as stored"
                ),
                over_limit,
            });
        }

        // One entry per action: the canonical spelling wins, the others are reported by name.
        // Keep the winning raw `(key, value)` per action so later passes (`PROTECTED`, new
        // defaults) see overrides written under non-canonical spellings as well.
        let mut applied: HashMap<Action, (&str, &str)> = HashMap::new();
        for (a, entries) in groups {
            let canon = a.text();
            let win = entries.iter().position(|(k, _)| **k == canon).unwrap_or(0);
            for (i, (k, v)) in entries.iter().enumerate() {
                if i != win {
                    km.reject(
                        k,
                        v,
                        format!(
                            "the same action as \"{}\", which is the one used",
                            entries[win].0
                        ),
                    );
                }
            }
            let (k, v) = entries[win];
            match stored_chord(v) {
                Ok(chords) => {
                    applied.insert(a.clone(), (k.as_str(), v.as_str()));
                    km.bound.insert(a, chords);
                }
                Err(why) => km.reject(k, v, format!("not applied: {why}")),
            }
        }
        // A hand-edited or damaged override must not leave the settings or the palette without a key.
        for a in PROTECTED {
            let def = default_chords(a);
            if def.is_empty() || !km.chords(a).is_empty() {
                continue;
            }
            // Stored as "unbound": a protected action cannot be unbound by a file.
            if let Some((k, v)) = applied.remove(a) {
                km.reject(
                    k,
                    v,
                    format!(
                        "not applied: \"{}\" must keep a working shortcut and cannot be unbound",
                        a.title()
                    ),
                );
            }
            km.bound.insert(a.clone(), def);
        }
        km.protect(&mut applied);
        km.apply_retired(retired);
        km.drop_new_defaults_taken_by_user_bindings(&applied);
        km.reindex();
        km
    }

    /// Entries for a [`RETIRED`] action bind the action that replaced it, next to that action's
    /// own chords (a default or the user's), and are written back as stored. Runs after
    /// [`Keymap::protect`]: a chord a protected action holds is not taken (that entry is reported
    /// and kept as stored, as any other refused entry).
    fn apply_retired(&mut self, entries: Vec<(Action, &String, &String)>) {
        for (a, k, v) in entries {
            let chords = match stored_chord(v) {
                Ok(c) => c,
                Err(why) => {
                    self.reject(k, v, format!("not applied: {why}"));
                    continue;
                }
            };
            let held = chords.iter().find_map(|c| {
                PROTECTED
                    .iter()
                    .find(|p| **p != a && self.chords(p).contains(c))
                    .map(|p| (c, p))
            });
            if let Some((c, p)) = held {
                let why = format!(
                    "not applied: {} stays with \"{}\", which must keep it",
                    c.pretty(),
                    p.title()
                );
                self.reject(k, v, why);
                continue;
            }
            self.retired.insert(k.clone(), v.clone());
            let cur = self.bound.entry(a.clone()).or_default();
            for c in chords {
                if !cur.contains(&c) {
                    cur.push(c.clone());
                    self.retired_chords.entry(a.clone()).or_default().push(c);
                }
            }
        }
    }

    /// A user binding always wins over a default added by a later version. For each chord in
    /// [`NEW_DEFAULTS`]: when the user has not bound that action themselves and another action's
    /// stored binding uses the chord, the action goes without its new default (it is still in the
    /// palette and Settings, and can be bound there). Without this the update would make the
    /// user's own shortcut a conflict, which runs neither action.
    fn drop_new_defaults_taken_by_user_bindings(
        &mut self,
        applied: &HashMap<Action, (&str, &str)>,
    ) {
        for (a, chord) in NEW_DEFAULTS {
            if applied.contains_key(a) {
                continue;
            }
            let Some(c) = Chord::parse(chord) else {
                continue;
            };
            let user_chord = |o: &Action, cs: &Vec<Chord>| {
                applied.contains_key(o) && cs.contains(&c)
                    || self.retired_chords.get(o).is_some_and(|r| r.contains(&c))
            };
            let taken = self.bound.iter().any(|(o, cs)| o != a && user_chord(o, cs));
            let freed = MOVED_CHORDS.iter().any(|(n, ch, old)| {
                n == a && ch == chord && applied.get(old).is_some_and(|(_, v)| v.is_empty())
            });
            if (taken || freed)
                && let Some(cs) = self.bound.get_mut(a)
            {
                cs.retain(|x| *x != c);
            }
        }
    }

    /// Keep the [`PROTECTED`] actions reachable. A protected action whose stored chord is shared
    /// with another action goes back to its default (its stored entry is reported); any other
    /// action that shares a protected action's chord loses it (that entry is reported, kept as
    /// stored, and the action falls back to its own default).
    fn protect(&mut self, applied: &mut HashMap<Action, (&str, &str)>) {
        let shared = |km: &Keymap, c: &Chord, a: &Action| {
            km.bound.iter().any(|(o, cs)| o != a && cs.contains(c))
        };
        for a in PROTECTED {
            let def = default_chords(a);
            if def.is_empty() {
                continue;
            }
            let cur = self.chords(a).to_vec();
            if cur != def && cur.iter().any(|c| shared(self, c, a)) {
                if let Some((k, v)) = applied.remove(a) {
                    self.reject(
                        k,
                        v,
                        format!(
                            "not applied: that key is also used by another action, and \"{}\" must keep a working shortcut",
                            a.title()
                        ),
                    );
                }
                self.bound.insert(a.clone(), def);
            }
        }
        for a in PROTECTED {
            for c in self.chords(a).to_vec() {
                let others: Vec<Action> = self
                    .bound
                    .iter()
                    .filter(|(o, cs)| *o != a && cs.contains(&c) && !PROTECTED.contains(o))
                    .map(|(o, _)| o.clone())
                    .collect();
                for b in others {
                    let Some((k, v)) = applied.remove(&b) else {
                        continue;
                    };
                    self.reject(
                        k,
                        v,
                        format!(
                            "not applied: {} stays with \"{}\", which must keep it",
                            c.pretty(),
                            a.title()
                        ),
                    );
                    if listed_ref().contains(&b) {
                        self.bound.insert(b.clone(), default_chords(&b));
                    } else {
                        self.bound.remove(&b);
                    }
                }
            }
        }
    }

    /// The reason the chord of `a` collides with what terminal programs expect, if it does
    /// (the binding is applied; the user is told).
    pub fn terminal_flag(&self, a: &Action) -> Option<&'static str> {
        let c = self.chords(a).first()?;
        if default_chords(a).contains(c) {
            return None;
        }
        terminal_use(c)
    }

    fn reject(&mut self, key: &str, value: &str, reason: String) {
        self.unparsed.insert(key.to_string(), value.to_string());
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(KeyProblem {
                key: key.to_string(),
                value: value.to_string(),
                reason,
                over_limit: 0,
            });
        } else {
            self.unlisted_problems += 1;
        }
    }

    fn reindex(&mut self) {
        let mut index: HashMap<Chord, Vec<Action>> = HashMap::new();
        for (a, chords) in &self.bound {
            for c in chords {
                let v = index.entry(c.clone()).or_default();
                if !v.contains(a) {
                    v.push(a.clone());
                }
            }
        }
        self.index = index;
    }

    /// The user changed `a`: stored entries that named it (under any spelling) are replaced by
    /// the new binding and are no longer reported.
    fn changed(&mut self, a: &Action) {
        let stale: Vec<String> = self
            .unparsed
            .keys()
            .filter(|k| !self.over_limit_keys.contains(k) && parse(k).as_ref() == Ok(a))
            .cloned()
            .collect();
        for k in stale {
            let had = self.unparsed.remove(&k).is_some();
            let before = self.problems.len();
            self.problems.retain(|p| p.over_limit > 0 || p.key != k);
            if had && self.problems.len() == before {
                self.unlisted_problems = self.unlisted_problems.saturating_sub(1);
            }
        }
        // The action's key was set here: a retired entry for it goes (its chords already went
        // with the action's old chords).
        self.retired.retain(|k, _| parse(k).as_ref() != Ok(a));
        self.retired_chords.remove(a);
        self.reindex();
    }

    /// Stored bindings that were not accepted (unknown id, bad argument, bad chord, a second
    /// entry for one action). At most the first [`MAX_PROBLEMS`]; see [`Keymap::problem_count`].
    pub fn problems(&self) -> &[KeyProblem] {
        &self.problems
    }

    /// All problems, listed or not.
    pub fn problem_count(&self) -> usize {
        self.problems.len() + self.unlisted_problems
    }

    /// Drop a stored entry that was not accepted, for good (the user asked). Returns whether
    /// there was one.
    pub fn remove_problem(&mut self, key: &str) -> bool {
        // Never an over-limit key (the summary row has its own action) and never the summary row.
        if self.over_limit_keys.iter().any(|k| k == key) {
            return false;
        }
        let had = self.unparsed.remove(key).is_some();
        let before = self.problems.len();
        self.problems.retain(|p| p.over_limit > 0 || p.key != key);
        if had && self.problems.len() == before {
            self.unlisted_problems = self.unlisted_problems.saturating_sub(1);
        }
        had
    }

    /// Delete the stored entries beyond [`MAX_BINDINGS`] (the user asked). Returns how many.
    pub fn remove_over_limit(&mut self) -> usize {
        let keys = std::mem::take(&mut self.over_limit_keys);
        for k in &keys {
            self.unparsed.remove(k);
        }
        self.problems.retain(|p| p.over_limit == 0);
        keys.len()
    }

    /// Everything that needs the user's attention: problems and shared chords. A banner shows
    /// when it is not empty and differs from what it was.
    pub fn issue_signature(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .problems
            .iter()
            .map(|p| {
                if p.over_limit > 0 {
                    format!("+over-limit {}", p.over_limit)
                } else {
                    format!("{}={}", p.key, p.value)
                }
            })
            .collect();
        if self.unlisted_problems > 0 {
            v.push(format!("+{}", self.unlisted_problems));
        }
        for (a, b, c) in self.conflicts() {
            v.push(format!(
                "{} {} {}",
                c.to_string_canonical(),
                a.text(),
                b.text()
            ));
        }
        v
    }

    /// How many things need attention (see [`Keymap::issue_signature`]).
    pub fn issue_count(&self) -> usize {
        self.problem_count() + self.conflicts().len()
    }

    /// The rows of the keybindings list: every listed action in registry order, then the
    /// others the user bound.
    pub fn rows(&self) -> Vec<Action> {
        let mut rows = listed();
        let listed_set: HashSet<&Action> = listed_ref().iter().collect();
        rows.extend(
            self.bound
                .keys()
                .filter(|a| !listed_set.contains(a))
                .cloned(),
        );
        rows
    }

    pub fn chords(&self, a: &Action) -> &[Chord] {
        self.bound.get(a).map_or(&[], Vec::as_slice)
    }

    /// The chord shown next to the action (first binding).
    pub fn label(&self, a: &Action) -> Option<String> {
        self.chords(a).first().map(Chord::pretty)
    }

    /// The action a key press runs. A chord that two bindings share runs neither: the conflict
    /// is reported ([`Keymap::conflicts`]) and the user decides.
    pub fn lookup(&self, c: &Chord) -> Option<Action> {
        match self.index.get(c)?.as_slice() {
            [a] => Some(a.clone()),
            _ => None,
        }
    }

    /// Pairs of actions (kind and arguments both compared) sharing a chord. Empty for a
    /// healthy keymap; loaded overrides are not trusted to be conflict free.
    pub fn conflicts(&self) -> Vec<(Action, Action, Chord)> {
        let mut out = Vec::new();
        for (c, actions) in &self.index {
            if let Some((first, rest)) = actions.split_first() {
                for other in rest {
                    out.push((first.clone(), other.clone(), c.clone()));
                }
            }
        }
        out.sort_by(|x, y| (&x.2, &x.0, &x.1).cmp(&(&y.2, &y.0, &y.1)));
        out
    }

    /// Check a chord for `action` without changing anything. Chords that terminal programs
    /// rely on come back as [`BindError::TerminalNeeds`] until confirmed (see `validate_confirmed`).
    pub fn validate(&self, action: &Action, chord: &str) -> Result<Chord, BindError> {
        let c = self.validate_confirmed(action, chord)?;
        match terminal_use(&c) {
            Some(why) => Err(BindError::TerminalNeeds(why)),
            None => Ok(c),
        }
    }

    /// Like `validate`, for a chord whose terminal-use warning the user has accepted.
    pub fn validate_confirmed(&self, action: &Action, chord: &str) -> Result<Chord, BindError> {
        let c = Chord::parse(chord).ok_or(BindError::Unparsable)?;
        chord_rules(&c)?;
        if let Some(why) = shadows_clipboard(&c) {
            return Err(BindError::ShadowsClipboard(why));
        }
        if let Some(other) = self
            .index
            .get(&c)
            .and_then(|v| v.iter().find(|o| *o != action))
        {
            return Err(BindError::Conflict(other.clone()));
        }
        Ok(c)
    }

    /// Bind `action` to `chord` (replacing its chords). The override to store is returned.
    pub fn rebind(&mut self, action: &Action, chord: &str) -> Result<String, BindError> {
        let c = self.validate(action, chord)?;
        Ok(self.set(action, c))
    }

    /// `rebind` after the user accepted the terminal-use warning.
    pub fn rebind_confirmed(&mut self, action: &Action, chord: &str) -> Result<String, BindError> {
        let c = self.validate_confirmed(action, chord)?;
        Ok(self.set(action, c))
    }

    fn set(&mut self, action: &Action, c: Chord) -> String {
        let s = c.to_string_canonical();
        self.bound.insert(action.clone(), vec![c]);
        self.changed(action);
        s
    }

    /// Remove an action's shortcut. Refused for the settings and the command palette. A binding
    /// the user added (not a listed action) is removed altogether.
    pub fn unbind(&mut self, action: &Action) -> Result<(), BindError> {
        if ESSENTIAL.contains(action)
            || (PROTECTED.contains(action) && !default_chords(action).is_empty())
        {
            return Err(BindError::Essential(action.clone()));
        }
        if listed_ref().contains(action) {
            self.bound.insert(action.clone(), Vec::new());
        } else {
            self.bound.remove(action);
        }
        self.changed(action);
        Ok(())
    }

    pub fn reset(&mut self, action: &Action) {
        let d = default_chords(action);
        if d.is_empty() && !listed_ref().contains(action) {
            // A binding the user added: resetting removes it.
            self.bound.remove(action);
        } else {
            self.bound.insert(action.clone(), d);
        }
        self.changed(action);
    }

    /// Reset all keybindings (and clear custom, retired and unparsed overrides) to defaults.
    pub fn reset_all(&mut self) {
        *self = Self::from_overrides(&BTreeMap::new());
    }

    /// The overrides map to store: only what differs from the defaults, plus every stored
    /// entry that was not applied, unchanged.
    pub fn overrides(&self) -> BTreeMap<String, String> {
        let mut out = self.unparsed.clone();
        out.extend(self.retired.iter().map(|(k, v)| (k.clone(), v.clone())));
        for (a, cur) in &self.bound {
            // The chords a retired entry added are stored by that entry, not by the action.
            let own: Vec<Chord> = match self.retired_chords.get(a) {
                Some(r) => cur.iter().filter(|c| !r.contains(c)).cloned().collect(),
                None => cur.clone(),
            };
            if own != default_chords(a) {
                out.insert(
                    a.text(),
                    own.first()
                        .map(Chord::to_string_canonical)
                        .unwrap_or_default(),
                );
            }
        }
        out
    }
}

/// A tooltip: the label, with the shortcut after it when the action has one.
pub fn tip(label: &str, keys: Option<&str>) -> String {
    match keys {
        Some(k) if !k.is_empty() => format!("{label} ({k})"),
        _ => label.to_string(),
    }
}

/// The tooltip of an action: its label and the first key bound to it in this keymap.
pub fn action_tip(km: &Keymap, label: &str, a: &Action) -> String {
    tip(label, km.label(a).as_deref())
}

fn is_function_key(k: &str) -> bool {
    k.len() >= 2 && k.starts_with('f') && k[1..].chars().all(|c| c.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(i: u8) -> Action {
        Action::SwitchToTab { index: i }
    }

    fn bookmark(id: &str) -> Action {
        Action::OpenBookmark { id: id.into() }
    }

    #[test]
    fn ids_are_unique_and_every_listed_action_round_trips() {
        let mut ids: Vec<&str> = KINDS
            .iter()
            .map(|k| k.id)
            .chain(KINDS.iter().flat_map(|k| k.presets.iter().map(|p| p.id)))
            .collect();
        ids.sort_unstable();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n, "kind and preset ids share one namespace");
        for a in listed() {
            assert!(a.validate().is_ok(), "{a:?}");
            assert_eq!(parse(&a.text()), Ok(a.clone()), "{a:?}");
            assert!(!a.title().contains('{'), "{a:?} title template left open");
        }
        // Every kind builds from its schema (the match in `build` covers the whole table).
        for k in KINDS {
            if k.args.is_empty() {
                assert!(parse(k.id).is_ok(), "{}", k.id);
            }
        }
    }

    #[test]
    fn text_form_examples_and_round_trip() {
        assert_eq!(tab(3).text(), "switch_to_tab:index=3");
        assert_eq!(parse("switch_to_tab:index=3"), Ok(tab(3)));
        assert_eq!(Action::NewTab.text(), "new_tab");
        // A preset prints as its id; the long spelling parses to the same action.
        let next = Action::CycleTab {
            direction: TabDirection::Next,
        };
        assert_eq!(next.text(), "next_tab");
        assert_eq!(parse("cycle_tab:direction=next"), Ok(next.clone()));
        assert_eq!(parse("next_tab"), Ok(next));
        assert_eq!(
            parse("font_reset"),
            Ok(Action::ChangeFontSize {
                change: FontChange::Reset
            })
        );
        // Values with separators survive.
        for id in ["abc-123", "a,b=c:d%e f", "ünï", "x"] {
            let a = bookmark(id);
            let t = a.text();
            assert!(
                !t[t.find(':').unwrap_or(0) + 1..].contains([' ', ':']),
                "{t}"
            );
            assert_eq!(parse(&t), Ok(a), "{t}");
        }
        assert_eq!(bookmark("a,b").text(), "open_bookmark:id=a%2Cb");
        // Strict: padding around the text is an error, not ignored.
        assert!(parse("  switch_to_tab:index=9 ").is_err());
        assert_eq!(parse("switch_to_tab:index=9"), Ok(tab(9)));
    }

    #[test]
    fn invalid_text_is_an_error_never_a_panic() {
        assert_eq!(parse(""), Err(ParseError::Empty));
        assert_eq!(parse("nope"), Err(ParseError::UnknownAction("nope".into())));
        assert!(matches!(
            parse("new_tab:index=1"),
            Err(ParseError::UnknownArg { .. })
        ));
        assert!(matches!(
            parse("next_tab:direction=next"),
            Err(ParseError::UnknownArg { .. })
        ));
        assert!(matches!(
            parse("switch_to_tab"),
            Err(ParseError::MissingArg(_))
        ));
        assert!(matches!(
            parse("switch_to_tab:"),
            Err(ParseError::Syntax(_))
        ));
        assert!(matches!(
            parse("switch_to_tab:index"),
            Err(ParseError::Syntax(_))
        ));
        assert!(matches!(
            parse("switch_to_tab:index=1,index=2"),
            Err(ParseError::DuplicateArg(_))
        ));
        assert!(matches!(
            parse("switch_to_tab:index=0"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("switch_to_tab:index=10"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("switch_to_tab:index=-1"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("switch_to_tab:index=999999999999999999999999"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("switch_to_tab:index=x"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("cycle_tab:direction=sideways"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("open_bookmark:id="),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("open_bookmark:id=%00"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("open_bookmark:id=%0A"),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse(&format!("open_bookmark:id={}", "a".repeat(129))),
            Err(ParseError::BadValue { .. })
        ));
        assert!(matches!(
            parse("open_bookmark:id=%ZZ"),
            Err(ParseError::Syntax(_))
        ));
        assert!(
            matches!(parse("open_bookmark:id=%C3"), Err(ParseError::Syntax(_))),
            "a lone UTF-8 lead byte"
        );
        assert!(matches!(
            parse("open_bookmark:id=%4"),
            Err(ParseError::Syntax(_))
        ));
        // A value built in code is checked again at run time.
        assert!(tab(0).validate().is_err());
        assert!(tab(10).validate().is_err());
        assert!(bookmark("").validate().is_err());
        assert!(bookmark("bad\nid").validate().is_err());
        assert!(tab(5).validate().is_ok());
    }

    #[test]
    fn legacy_stored_overrides_load_and_save_unchanged() {
        // Exactly what older versions wrote: plain ids, "" for unbound.
        let mut o = BTreeMap::new();
        for (k, v) in [
            ("new_tab", "ctrl-shift-j"),
            ("next_tab", "alt-n"),
            ("font_increase", "alt-i"),
            ("close_pane", ""),
            ("quit", "ctrl-alt-q"),
        ] {
            o.insert(k.to_string(), v.to_string());
        }
        let k = Keymap::from_overrides(&o);
        assert!(k.problems().is_empty());
        assert_eq!(
            k.lookup(&Chord::parse("ctrl-shift-j").expect("c")),
            Some(Action::NewTab)
        );
        assert_eq!(
            k.lookup(&Chord::parse("alt-n").expect("c")),
            Some(Action::CycleTab {
                direction: TabDirection::Next
            })
        );
        assert_eq!(
            k.lookup(&Chord::parse("alt-i").expect("c")),
            Some(Action::ChangeFontSize {
                change: FontChange::Increase
            })
        );
        assert!(k.chords(&Action::ClosePane).is_empty());
        assert_eq!(k.overrides(), o, "written back exactly as stored");
    }

    #[test]
    fn retired_same_bookmark_split_bindings_bind_the_plain_split() {
        // "Split ... with the same bookmark" was dropped: a plain split of a remote pane opens the
        // same host. A stored or imported binding for it binds the plain split instead, with no
        // problem reported and nothing lost (it is written back as stored).
        let ch = |s: &str| Chord::parse(s).expect("chord");
        let right = Action::SplitPane {
            direction: SplitDirection::Right,
        };
        let down = Action::SplitPane {
            direction: SplitDirection::Down,
        };
        let auto = Action::SplitPane {
            direction: SplitDirection::Auto,
        };
        let mut o = BTreeMap::new();
        for (k, v) in [
            ("split_right_same_bookmark", "alt-f1"),
            ("split_pane_same_bookmark:direction=down", "alt-f2"),
            ("split_auto_same_bookmark", ""),
        ] {
            o.insert(k.to_string(), v.to_string());
        }
        let k = Keymap::from_overrides(&o);
        assert!(k.problems().is_empty(), "{:?}", k.problems());
        assert_eq!(k.lookup(&ch("alt-f1")), Some(right.clone()));
        assert_eq!(k.lookup(&ch("alt-f2")), Some(down.clone()));
        // The plain splits keep their own keys too.
        assert_eq!(k.lookup(&ch("ctrl-shift-d")), Some(right.clone()));
        assert_eq!(k.lookup(&ch("ctrl-shift-s")), Some(down.clone()));
        assert!(k.chords(&auto).is_empty());
        assert_eq!(k.overrides(), o, "written back exactly as stored");

        // Next to a stored binding of the plain split itself: both keys work, no problem.
        o.insert("split_right".to_string(), "alt-f3".to_string());
        let k = Keymap::from_overrides(&o);
        assert!(k.problems().is_empty(), "{:?}", k.problems());
        assert_eq!(k.lookup(&ch("alt-f1")), Some(right.clone()));
        assert_eq!(k.lookup(&ch("alt-f3")), Some(right.clone()));
        assert_eq!(k.lookup(&ch("ctrl-shift-d")), None);
        assert_eq!(k.overrides(), o, "written back exactly as stored");

        // Setting the plain split's key in Settings replaces the old entry with the new one.
        let mut k = k;
        k.rebind(&right, "alt-f4").expect("rebind");
        assert_eq!(k.lookup(&ch("alt-f1")), None);
        let saved = k.overrides();
        assert!(
            !saved.contains_key("split_right_same_bookmark"),
            "{saved:?}"
        );
        assert_eq!(saved.get("split_right").map(String::as_str), Some("alt-f4"));

        // The import preview reads it the same way.
        let line = describe_stored("split_down_same_bookmark", "alt-f2");
        assert_eq!(line.refused, None);
        assert_eq!(line.title, down.title());

        // Ctrl+Shift+F1 / F2 are free by default.
        let d = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(d.lookup(&ch("ctrl-shift-f1")), None);
        assert_eq!(d.lookup(&ch("ctrl-shift-f2")), None);
    }

    #[test]
    fn unknown_and_bad_entries_are_kept_verbatim_and_reported() {
        let mut o = BTreeMap::new();
        o.insert("future_action".to_string(), "ctrl-alt-9".to_string());
        o.insert("switch_to_tab:index=42".to_string(), "alt-4".to_string());
        o.insert(
            "open_bookmark:id=srv".to_string(),
            "not a chord".to_string(),
        );
        o.insert("cycle_tab:direction=next".to_string(), "alt-m".to_string());
        o.insert("next_tab".to_string(), "alt-n".to_string());
        o.insert("switch_to_tab:index=1".to_string(), "alt-1".to_string());
        let k = Keymap::from_overrides(&o);
        let bad: Vec<&str> = k.problems().iter().map(|p| p.key.as_str()).collect();
        assert_eq!(bad.len(), 4, "{bad:?}");
        assert!(k.problems().iter().all(|p| !p.reason.is_empty()));
        // None of them bound anything, except the good one.
        assert_eq!(k.lookup(&Chord::parse("alt-1").expect("c")), Some(tab(1)));
        assert_eq!(k.lookup(&Chord::parse("alt-4").expect("c")), None);
        assert_eq!(k.lookup(&Chord::parse("alt-m").expect("c")), None);
        // Saving the keymap keeps all of them as they were.
        let out = k.overrides();
        assert_eq!(out, o);
    }

    #[test]
    fn parameterised_bindings_conflict_on_the_full_action() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(k.rebind_confirmed(&tab(1), "alt-1"), Ok("alt-1".into()));
        assert_eq!(
            k.rebind_confirmed(&bookmark("srv"), "alt-b"),
            Ok("alt-b".into())
        );
        // Same kind, other arguments: a different action, so a conflict.
        assert_eq!(
            k.validate_confirmed(&tab(2), "alt-1"),
            Err(BindError::Conflict(tab(1)))
        );
        assert_eq!(
            k.validate_confirmed(&bookmark("other"), "alt-b"),
            Err(BindError::Conflict(bookmark("srv")))
        );
        // The same action again is not.
        assert!(k.validate_confirmed(&tab(1), "alt-1").is_ok());
        assert!(k.validate_confirmed(&bookmark("srv"), "alt-b").is_ok());
        // Against a plain action too.
        assert_eq!(
            k.validate(&tab(2), "ctrl-shift-t"),
            Err(BindError::Conflict(Action::NewTab))
        );
        assert_eq!(k.conflicts(), vec![]);
        assert_eq!(
            BindError::Conflict(tab(1)).to_string(),
            "already used by \"Switch to tab 1\""
        );
        // Hand-edited duplicates are reported, with both full actions.
        let mut o = BTreeMap::new();
        o.insert("switch_to_tab:index=1".to_string(), "alt-x".to_string());
        o.insert("switch_to_tab:index=2".to_string(), "alt-x".to_string());
        let c = Keymap::from_overrides(&o).conflicts();
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].0.clone(), c[0].1.clone()), (tab(1), tab(2)));
    }

    #[test]
    fn extra_bindings_round_trip_show_as_rows_and_reset_removes_them() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert!(k.rows().contains(&tab(3)), "listed instances have rows");
        assert!(!k.rows().contains(&bookmark("srv")));
        k.rebind_confirmed(&bookmark("srv"), "alt-b").expect("bind");
        assert_eq!(
            k.rows().last(),
            Some(&bookmark("srv")),
            "added bindings follow the registry rows"
        );
        assert_eq!(k.label(&bookmark("srv")).as_deref(), Some("Alt+B"));
        let o = k.overrides();
        assert_eq!(
            o.get("open_bookmark:id=srv").map(String::as_str),
            Some("alt-b")
        );
        assert_eq!(
            Keymap::from_overrides(&o).lookup(&Chord::parse("alt-b").expect("c")),
            Some(bookmark("srv"))
        );
        k.reset(&bookmark("srv"));
        assert!(k.overrides().is_empty());
        assert!(!k.rows().contains(&bookmark("srv")));
        // A listed parameterised action resets to unbound but keeps its row.
        k.rebind(&tab(4), "ctrl-4").expect("bind");
        k.reset(&tab(4));
        assert!(k.rows().contains(&tab(4)) && k.overrides().is_empty());
        assert_eq!(bookmark("srv").title(), "Open bookmark srv");
    }

    #[test]
    fn chords_parse_and_print() {
        let c = Chord::parse("Ctrl-Shift-T").expect("parse");
        assert_eq!(
            (c.ctrl, c.shift, c.alt, c.key.as_str()),
            (true, true, false, "t")
        );
        assert_eq!(c.to_string_canonical(), "ctrl-shift-t");
        assert_eq!(c.pretty(), "Ctrl+Shift+T");
        let minus = Chord::parse("ctrl--").expect("minus");
        assert_eq!(minus.key, "-");
        assert_eq!(Chord::parse("ctrl-,").expect("comma").key, ",");
        assert_eq!(Chord::parse("ctrl-tab").expect("tab").pretty(), "Ctrl+Tab");
        // rc.4 on-screen follow-up: the sheet said "Pageup" and "Pagedown".
        assert_eq!(
            Chord::parse("ctrl-alt-pageup").expect("pgup").pretty(),
            "Ctrl+Alt+PageUp"
        );
        assert_eq!(
            Chord::parse("ctrl-alt-pagedown").expect("pgdn").pretty(),
            "Ctrl+Alt+PageDown"
        );
        assert!(Chord::parse("").is_none());
        assert!(Chord::parse("ctrl-").is_none());
        assert!(Chord::parse("ctrl a").is_none());
    }

    #[test]
    fn quick_connect_and_the_toolbars_have_one_name_in_the_palette() {
        let title = |id: &str| kind_by_id(id).map(|k| k.title);
        assert_eq!(title("quick_connect"), Some("Quick connect..."));
        assert!(Action::QuickConnect.search_aliases().contains("telnet"));
        assert!(Action::QuickConnect.search_aliases().contains("rdp"));
        assert!(
            Action::ToggleObserveMode
                .search_aliases()
                .contains("observe")
        );
        assert_eq!(Action::NewTab.search_aliases(), "");
        assert_eq!(title("toggle_toolbar"), Some("Show or hide top toolbar"));
        assert_eq!(title("customize_toolbar"), Some("Customize top toolbar..."));
        // The side panel is still shown and hidden by name, key and the rail without the tab
        // bar button: the key and the palette entry stay.
        assert_eq!(title("toggle_sidebar"), Some("Show or hide sidebar"));
        let k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(
            k.label(&Action::ToggleSidebar).as_deref(),
            Some("Ctrl+Shift+B")
        );
        assert_eq!(
            k.label(&Action::ToggleQuickCommands).as_deref(),
            Some("Ctrl+Shift+F8")
        );
    }

    #[test]
    fn files_has_one_meaning_and_the_pane_is_named_as_the_other_thing() {
        // "Open files for this host" (and its key, the toolbar's Files button and the bookmark's
        // "Open files") is the side panel; the browser in a pane of the tab is its own action.
        let title = |id: &str| kind_by_id(id).map(|k| k.title);
        assert_eq!(title("open_files"), Some("Open files for this host"));
        assert_eq!(title("open_files_pane"), Some("Open files as a pane"));
        assert_ne!(title("open_files"), title("open_files_pane"));
        let k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(k.label(&Action::OpenFiles).as_deref(), Some("Ctrl+Shift+Y"));
        assert!(
            k.chords(&Action::OpenFilesPane).is_empty(),
            "the pane has no key of its own"
        );
        // Transfers are called what they are, not the bare word that reads like Recent.
        assert_eq!(title("toggle_transfers"), Some("Transfer history"));
    }

    #[test]
    fn a_user_binding_wins_over_a_default_added_later() {
        let y = || Chord::parse("ctrl-shift-y").expect("chord");
        // Nothing stored: the new default is there.
        let k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(k.lookup(&y()), Some(Action::OpenFiles));
        assert_eq!(k.label(&Action::OpenFiles).as_deref(), Some("Ctrl+Shift+Y"));
        // The user bound Ctrl+Shift+Y to another action before the default existed: theirs stays,
        // the new default is dropped, and there is no conflict that would run neither.
        let k = Keymap::from_overrides(&map(&[("new_tab", "ctrl-shift-y")]));
        assert_eq!(k.lookup(&y()), Some(Action::NewTab));
        assert!(k.chords(&Action::OpenFiles).is_empty());
        assert!(k.conflicts().is_empty());
        assert!(k.problems().is_empty());
        // The user's own binding of the new action is untouched, and so is another chord.
        let k = Keymap::from_overrides(&map(&[("open_files", "ctrl-alt-y")]));
        assert_eq!(
            k.lookup(&Chord::parse("ctrl-alt-y").expect("chord")),
            Some(Action::OpenFiles)
        );
        assert_eq!(k.lookup(&y()), None);
        let k = Keymap::from_overrides(&map(&[("open_files", "ctrl-shift-y")]));
        assert_eq!(k.lookup(&y()), Some(Action::OpenFiles));
        let k = Keymap::from_overrides(&map(&[("new_tab", "ctrl-alt-y")]));
        assert_eq!(k.lookup(&y()), Some(Action::OpenFiles));
    }

    #[test]
    fn a_user_binding_wins_over_the_new_tab_chord_defaults() {
        let chord = |s: &str| Chord::parse(s).expect("chord");
        let left = Action::MoveTab {
            direction: TabMove::Left,
        };
        let right = Action::MoveTab {
            direction: TabMove::Right,
        };
        // Nothing stored: both defaults are there.
        let k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(k.lookup(&chord("ctrl-alt-pageup")), Some(left.clone()));
        assert_eq!(k.lookup(&chord("ctrl-alt-pagedown")), Some(right.clone()));
        // The user bound those chords to other actions: theirs stay, the new defaults are
        // dropped, and there is no conflict that would run neither action.
        let k = Keymap::from_overrides(&map(&[
            ("new_tab", "ctrl-alt-pageup"),
            ("close_tab", "ctrl-alt-pagedown"),
        ]));
        assert_eq!(k.lookup(&chord("ctrl-alt-pageup")), Some(Action::NewTab));
        assert_eq!(
            k.lookup(&chord("ctrl-alt-pagedown")),
            Some(Action::CloseTab)
        );
        assert!(k.chords(&left).is_empty());
        assert!(k.chords(&right).is_empty());
        assert!(k.conflicts().is_empty());
        // The switch_to_tab defaults are handled the same way.
        let k = Keymap::from_overrides(&map(&[("new_tab", "ctrl-alt-3")]));
        assert_eq!(k.lookup(&chord("ctrl-alt-3")), Some(Action::NewTab));
        assert!(
            !k.chords(&Action::SwitchToTab { index: 3 })
                .contains(&chord("ctrl-alt-3"))
        );
        assert!(k.conflicts().is_empty());
        #[cfg(target_os = "macos")]
        {
            let k = Keymap::from_overrides(&map(&[("new_tab", "cmd-3")]));
            assert_eq!(k.lookup(&chord("cmd-3")), Some(Action::NewTab));
            assert!(
                !k.chords(&Action::SwitchToTab { index: 3 })
                    .contains(&chord("cmd-3"))
            );
            assert!(k.conflicts().is_empty());
        }
    }

    #[test]
    fn ctrl_alt_digits_switch_tabs_and_stay_rebindable() {
        let k = Keymap::from_overrides(&BTreeMap::new());
        for n in 1..=9u8 {
            let c = Chord::parse(&format!("ctrl-alt-{n}")).expect("chord");
            assert_eq!(k.lookup(&c), Some(Action::SwitchToTab { index: n }), "{n}");
            // Not a chord the terminal needs (and not Alt+digit, which readline uses).
            assert_eq!(terminal_use(&c), None, "{n}");
            assert!(chord_rules(&c).is_ok());
        }
        #[cfg(not(target_os = "macos"))]
        assert_eq!(
            k.label(&Action::SwitchToTab { index: 3 }).as_deref(),
            Some("Ctrl+Alt+3")
        );
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                k.label(&Action::SwitchToTab { index: 3 }).as_deref(),
                Some("Cmd+3")
            );
            assert_eq!(
                k.lookup(&Chord::parse("cmd-3").expect("chord")),
                Some(Action::SwitchToTab { index: 3 })
            );
        }
        assert!(k.conflicts().is_empty());
        assert!(k.problems().is_empty());
        // A user's own binding of the chord wins over the new default, with no conflict.
        let c = || Chord::parse("ctrl-alt-2").expect("chord");
        let k = Keymap::from_overrides(&map(&[("new_tab", "ctrl-alt-2")]));
        assert_eq!(k.lookup(&c()), Some(Action::NewTab));
        assert!(!k.chords(&Action::SwitchToTab { index: 2 }).contains(&c()));
        assert!(k.conflicts().is_empty());
        // Moving one to another chord frees the default.
        let k = Keymap::from_overrides(&map(&[("switch_to_tab:index=2", "alt-shift-2")]));
        assert_eq!(k.lookup(&c()), None);
        assert_eq!(
            k.lookup(&Chord::parse("alt-shift-2").expect("chord")),
            Some(Action::SwitchToTab { index: 2 })
        );
        // Its text form did not change (a stored binding keeps its key).
        assert_eq!(
            Action::SwitchToTab { index: 4 }.text(),
            "switch_to_tab:index=4"
        );
    }
    #[test]
    fn default_keymap_has_no_conflicts_and_resolves_keys() {
        let k = Keymap::from_overrides(&BTreeMap::new());
        assert!(k.conflicts().is_empty());
        assert!(k.problems().is_empty());
        assert_eq!(
            k.lookup(&Chord::from_key("t", true, false, true)),
            Some(Action::NewTab)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("b", true, false, true)),
            Some(Action::ToggleSidebar)
        );
        assert_eq!(
            k.lookup(&Chord::from_key(",", true, false, false)),
            Some(Action::Settings)
        );
        let font = |change| Some(Action::ChangeFontSize { change });
        assert_eq!(
            k.lookup(&Chord::from_key("=", true, false, false)),
            font(FontChange::Increase)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("+", true, false, false)),
            font(FontChange::Increase)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("-", true, false, false)),
            font(FontChange::Decrease)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("0", true, false, false)),
            font(FontChange::Reset)
        );
        assert_eq!(
            k.lookup(&Chord::from_key("tab", true, false, false)),
            Some(Action::CycleTab {
                direction: TabDirection::Next
            })
        );
        assert_eq!(
            k.lookup(&Chord::from_key("tab", true, false, true)),
            Some(Action::CycleTab {
                direction: TabDirection::Prev
            })
        );
        assert_eq!(
            k.lookup(&Chord::from_key("c", true, false, false)),
            None,
            "Ctrl+C is the shell's"
        );
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(
                k.label(&Action::CommandPalette).as_deref(),
                Some("Ctrl+Shift+P")
            );
            assert_eq!(
                k.lookup(&Chord::from_key("q", true, false, true)),
                Some(Action::Quit)
            );
            assert_eq!(
                k.lookup(&Chord::from_key("q", true, false, false)),
                None,
                "plain Ctrl+Q stays with the shell (XON, quoted insert)"
            );
            assert_eq!(k.label(&Action::Quit).as_deref(), Some("Ctrl+Shift+Q"));
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                k.label(&Action::CommandPalette).as_deref(),
                Some("Cmd+Shift+P")
            );
            assert_eq!(
                k.lookup(&Chord::from_modifiers("p", true, false, true, false)),
                Some(Action::CommandPalette)
            );
            assert_eq!(
                k.lookup(&Chord::from_modifiers("p", false, false, true, true)),
                Some(Action::CommandPalette)
            );
            assert_eq!(
                k.lookup(&Chord::from_modifiers("q", false, false, false, true)),
                Some(Action::Quit)
            );
            assert_eq!(
                k.lookup(&Chord::from_key("q", true, false, false)),
                None,
                "plain Ctrl+Q stays with the shell (XON, quoted insert)"
            );
            assert_eq!(k.label(&Action::Quit).as_deref(), Some("Cmd+Q"));
            assert_eq!(
                k.lookup(&Chord::from_modifiers("t", false, false, false, true)),
                Some(Action::NewTab)
            );
            assert_eq!(
                k.lookup(&Chord::from_modifiers("w", false, false, false, true)),
                Some(Action::CloseTab)
            );
            assert_eq!(
                k.lookup(&Chord::from_modifiers(",", false, false, false, true)),
                Some(Action::Settings)
            );
            assert_eq!(
                k.lookup(&Chord::from_modifiers("f", false, false, false, true)),
                Some(Action::FindInTerminal)
            );
        }
    }

    #[test]
    fn rebinding_detects_conflicts_and_reserved_keys() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        let (new_tab, new_group, settings) = (Action::NewTab, Action::NewGroup, Action::Settings);
        assert_eq!(
            k.rebind(&new_tab, "ctrl-shift-w"),
            Err(BindError::Conflict(Action::ClosePane))
        );
        assert_eq!(
            k.rebind(&new_tab, "ctrl-shift-w").unwrap_err().to_string(),
            "already used by \"Close pane\""
        );
        assert_eq!(k.rebind(&new_tab, "t"), Err(BindError::NeedsModifier));
        assert_eq!(
            k.rebind(&new_tab, "ctrl-c"),
            Err(BindError::ReservedByTerminal)
        );
        assert_eq!(k.rebind(&new_tab, "banana"), Err(BindError::UnknownKey));
        assert_eq!(k.rebind(&new_tab, "ctrl-"), Err(BindError::Unparsable));
        // Re-binding an action to its own chord is not a conflict.
        assert_eq!(
            k.rebind(&new_tab, "ctrl-shift-t"),
            Ok("ctrl-shift-t".into())
        );
        // A free chord works and frees the old one.
        assert!(matches!(
            k.rebind(&new_tab, "alt-t"),
            Err(BindError::TerminalNeeds(_))
        ));
        assert_eq!(k.rebind_confirmed(&new_tab, "alt-t"), Ok("alt-t".into()));
        assert_eq!(
            k.lookup(&Chord::from_key("t", false, true, false)),
            Some(Action::NewTab)
        );
        assert_eq!(k.lookup(&Chord::from_key("t", true, false, true)), None);
        assert_eq!(
            k.rebind(&new_group, "ctrl-shift-t"),
            Ok("ctrl-shift-t".into())
        );
        // A bare function key is allowed, but only after a warning.
        assert!(matches!(
            k.rebind(&settings, "f12"),
            Err(BindError::TerminalNeeds(_))
        ));
        assert_eq!(k.rebind_confirmed(&settings, "f12"), Ok("f12".into()));
    }

    #[test]
    fn overrides_round_trip_and_hold_only_differences() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert!(k.overrides().is_empty());
        k.rebind_confirmed(&Action::Settings, "alt-s")
            .expect("rebind");
        k.unbind(&Action::ClosePane).expect("unbind");
        let o = k.overrides();
        assert_eq!(o.len(), 2);
        assert_eq!(o.get("settings").map(String::as_str), Some("alt-s"));
        assert_eq!(o.get("close_pane").map(String::as_str), Some(""));
        let k2 = Keymap::from_overrides(&o);
        assert_eq!(
            k2.lookup(&Chord::from_key("s", false, true, false)),
            Some(Action::Settings)
        );
        assert!(k2.chords(&Action::ClosePane).is_empty());
        let mut k3 = k2.clone();
        k3.reset(&Action::Settings);
        k3.reset(&Action::ClosePane);
        assert!(k3.overrides().is_empty());
    }

    #[test]
    fn keys_the_terminal_needs_are_refused_or_warned_about() {
        let k = Keymap::from_overrides(&BTreeMap::new());
        let g = Action::NewGroup;
        // Refused outright: a bare key, and Ctrl+letter (Ctrl+C, Ctrl+D, Ctrl+Z, ...).
        for c in ["c", "d", "z", "enter", "tab", "a"] {
            assert!(
                matches!(k.validate(&g, c), Err(BindError::NeedsModifier)),
                "{c}"
            );
        }
        for c in ["ctrl-c", "ctrl-d", "ctrl-z", "ctrl-r", "ctrl-a"] {
            assert_eq!(k.validate(&g, c), Err(BindError::ReservedByTerminal), "{c}");
        }
        // Allowed only with an explicit confirmation, and the text says why.
        for c in [
            "alt-b",
            "alt-enter",
            "ctrl-space",
            "ctrl-left",
            "f1",
            "alt-tab",
        ] {
            match k.validate(&g, c) {
                Err(BindError::TerminalNeeds(why)) => assert!(!why.is_empty(), "{c}"),
                other => panic!("{c}: {other:?}"),
            }
            assert!(k.validate_confirmed(&g, c).is_ok(), "{c} once confirmed");
        }
        // Ordinary app chords pass without a warning.
        for c in ["ctrl-shift-j", "ctrl-alt-j", "ctrl-9", "ctrl-1"] {
            assert!(k.validate(&g, c).is_ok(), "{c}");
        }
    }

    #[test]
    fn settings_and_the_palette_cannot_be_left_without_a_shortcut() {
        let mut k = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(
            k.unbind(&Action::Settings),
            Err(BindError::Essential(Action::Settings))
        );
        assert_eq!(
            k.unbind(&Action::CommandPalette),
            Err(BindError::Essential(Action::CommandPalette))
        );
        assert!(!k.chords(&Action::Settings).is_empty());
        assert!(
            k.unbind(&Action::CloseTab).is_ok(),
            "other actions may be unbound"
        );
        // A stored override that is empty or garbage falls back to the default for those two.
        let mut o = BTreeMap::new();
        o.insert("settings".to_string(), String::new());
        o.insert(
            "command_palette".to_string(),
            "not a chord at all".to_string(),
        );
        o.insert("close_tab".to_string(), String::new());
        let k = Keymap::from_overrides(&o);
        assert!(!k.chords(&Action::Settings).is_empty());
        assert!(!k.chords(&Action::CommandPalette).is_empty());
        assert!(
            k.chords(&Action::CloseTab).is_empty(),
            "a normal action can stay unbound"
        );
    }

    #[test]
    fn hand_edited_conflicting_overrides_are_reported() {
        let mut o = BTreeMap::new();
        o.insert("new_tab".to_string(), "alt-x".to_string());
        o.insert("close_tab".to_string(), "alt-x".to_string());
        let k = Keymap::from_overrides(&o);
        let c = k.conflicts();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].2.to_string_canonical(), "alt-x");
    }

    // ---- review fixes: regression tests (written against the behaviour before the fix) ----

    fn map(v: &[(&str, &str)]) -> BTreeMap<String, String> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    fn chord(s: &str) -> Chord {
        Chord::parse(s).expect("chord")
    }

    #[test]
    fn stored_chords_obey_the_recorder_rules() {
        // An imported file must not bind what the recorder refuses.
        let o = map(&[
            ("open_bookmark:id=evil", "ctrl-c"),
            ("switch_to_tab:index=2", "ctrl-d"),
            ("open_bookmark:id=evil2", "enter"),
            ("open_bookmark:id=evil3", "x"),
            ("new_tab", "ctrl-z"),
        ]);
        let k = Keymap::from_overrides(&o);
        for (key, c) in [("c", "ctrl"), ("d", "ctrl"), ("z", "ctrl")] {
            assert_eq!(
                k.lookup(&Chord::from_key(key, c == "ctrl", false, false)),
                None,
                "{key}"
            );
        }
        assert_eq!(
            k.lookup(&Chord::from_key("enter", false, false, false)),
            None
        );
        assert_eq!(k.lookup(&Chord::from_key("x", false, false, false)), None);
        assert_eq!(k.problems().len(), 5, "{:?}", k.problems());
        // Kept verbatim, so nothing is lost and the user can see it.
        assert_eq!(k.overrides(), o);
        // The listed action keeps its default rather than the refused chord.
        assert_eq!(
            k.lookup(&chord("ctrl-shift-t")),
            Some(Action::NewTab),
            "refused override leaves the default"
        );
    }

    #[test]
    fn spellings_of_one_action_are_canonicalised_before_the_duplicate_check() {
        // %61 is "a": two entries for one action. One wins, the other is reported by name, and
        // saving keeps both entries.
        let o = map(&[
            ("open_bookmark:id=%61", "alt-1"),
            ("open_bookmark:id=a", "alt-2"),
        ]);
        let k = Keymap::from_overrides(&o);
        assert_eq!(
            k.lookup(&chord("alt-2")),
            Some(bookmark("a")),
            "canonical wins"
        );
        assert_eq!(k.lookup(&chord("alt-1")), None);
        assert_eq!(k.problems().len(), 1);
        assert_eq!(k.problems()[0].key, "open_bookmark:id=%61");
        assert!(
            k.problems()[0].reason.contains("open_bookmark:id=a"),
            "{}",
            k.problems()[0].reason
        );
        assert_eq!(k.overrides(), o, "saving loses no entry");
        // A lone long spelling is applied, and is not reported as a duplicate of itself.
        let k = Keymap::from_overrides(&map(&[("cycle_tab:direction=next", "alt-m")]));
        assert!(k.problems().is_empty(), "{:?}", k.problems());
        assert_eq!(
            k.lookup(&chord("alt-m")),
            Some(Action::CycleTab {
                direction: TabDirection::Next
            })
        );
        assert_eq!(
            k.overrides(),
            map(&[("next_tab", "alt-m")]),
            "saved under the canonical spelling"
        );
        let k = Keymap::from_overrides(&map(&[("open_bookmark:id=%61", "alt-1")]));
        assert!(k.problems().is_empty());
        assert_eq!(k.lookup(&chord("alt-1")), Some(bookmark("a")));
    }

    #[test]
    fn a_garbage_chord_on_a_listed_id_is_a_problem_not_a_silent_unbind() {
        let o = map(&[("new_tab", "garbage value"), ("close_pane", "")]);
        let k = Keymap::from_overrides(&o);
        assert_eq!(k.problems().len(), 1, "{:?}", k.problems());
        assert_eq!(k.problems()[0].key, "new_tab");
        assert_eq!(k.lookup(&chord("ctrl-shift-t")), Some(Action::NewTab));
        assert!(
            k.chords(&Action::ClosePane).is_empty(),
            "\"\" still unbinds"
        );
        assert_eq!(k.overrides(), o, "kept verbatim until the row is changed");
    }

    #[test]
    fn untrusted_stored_text_is_capped() {
        let mut o = BTreeMap::new();
        for i in 0..2000 {
            o.insert(
                format!("open_bookmark:id=b{i:04}"),
                format!("alt-{}", i % 10),
            );
        }
        let k = Keymap::from_overrides(&o);
        assert!(k.rows().len() <= 512 + listed().len(), "{}", k.rows().len());
        assert_eq!(k.overrides().len(), o.len(), "the rest is kept verbatim");
        assert!(
            k.problems().len() <= 200,
            "reported once, not per entry: {}",
            k.problems().len()
        );
        // Long keys and values are refused on load, not parsed.
        let long_key = format!("open_bookmark:id={}", "%41".repeat(10_000));
        let o = map(&[
            (long_key.as_str(), "alt-1"),
            ("new_group", &"a".repeat(500)),
        ]);
        let k = Keymap::from_overrides(&o);
        assert_eq!(k.lookup(&chord("alt-1")), None);
        assert_eq!(k.problems().len(), 2, "{:?}", k.problems());
        assert_eq!(k.overrides(), o);
    }

    #[test]
    fn bookmark_ids_reject_format_and_bidi_characters() {
        for id in [
            "\u{202E}prod",
            "a\u{200B}b",
            "x\u{2066}",
            "\u{FEFF}",
            "a\u{AD}b",
        ] {
            assert!(bookmark(id).validate().is_err(), "{id:?}");
            let enc: String = id.bytes().map(|b| format!("%{b:02X}")).collect();
            assert!(parse(&format!("open_bookmark:id={enc}")).is_err(), "{id:?}");
        }
        assert!(bookmark("0b7f-ü").validate().is_ok());
    }

    #[test]
    fn a_chord_shared_by_stored_bindings_runs_neither() {
        let o = map(&[
            ("switch_to_tab:index=1", "alt-x"),
            ("switch_to_tab:index=2", "alt-x"),
        ]);
        let k = Keymap::from_overrides(&o);
        assert_eq!(k.lookup(&chord("alt-x")), None, "not 'first in enum order'");
        assert_eq!(k.conflicts().len(), 1);
        // A stored binding on a default chord disables neither silently: reported, runs neither.
        let k = Keymap::from_overrides(&map(&[("switch_to_tab:index=3", "ctrl-shift-t")]));
        assert_eq!(k.lookup(&chord("ctrl-shift-t")), None);
        assert_eq!(k.conflicts().len(), 1);
        // The recorder still sees the conflict.
        assert!(matches!(
            k.validate_confirmed(&Action::NewGroup, "ctrl-shift-t"),
            Err(BindError::Conflict(_))
        ));
    }

    #[test]
    fn values_are_parsed_strictly() {
        for t in [
            "open_bookmark:id=a%+1",
            "switch_to_tab:index=%+3",
            "open_bookmark:id=%-1",
            "open_bookmark:id=a:b",
            "open_bookmark:id=a=b",
            "open_bookmark:id=a b",
            "open_bookmark:id=\u{e9}",
            "switch_to_tab:index=+3",
            "switch_to_tab:index=03",
            "switch_to_tab:index=3 ",
            " switch_to_tab:index=3",
            "switch_to_tab:index=3,",
        ] {
            assert!(parse(t).is_err(), "{t:?} must be refused");
        }
        // Percent-encoded forms are fine, upper or lower case, and print canonically.
        assert_eq!(parse("open_bookmark:id=a%2c%2C"), Ok(bookmark("a,,")));
        assert_eq!(bookmark("a,,").text(), "open_bookmark:id=a%2C%2C");
        assert_eq!(parse("switch_to_tab:index=3"), Ok(tab(3)));
    }

    #[test]
    fn build_never_falls_back_to_another_choice() {
        // Every kind, every Choice word and Int bound goes through text and back.
        for k in KINDS {
            for spec in k.args {
                let values: Vec<String> = match spec.ty {
                    ArgType::Choice(w) => w.iter().map(|s| s.to_string()).collect(),
                    ArgType::Int { min, max } => (min..=max).map(|n| n.to_string()).collect(),
                    ArgType::BookmarkId => vec!["x".into(), "a,b=c:d%e f".into()],
                    ArgType::Text { .. } => vec!["ls -la\n".into(), "a,b=c:d%e f\t1".into()],
                };
                // The other required arguments (a kind with two) get a valid first value.
                let others: Vec<(String, String)> = k
                    .args
                    .iter()
                    .filter(|o| o.name != spec.name && o.default.is_none())
                    .map(|o| {
                        let v = match o.ty {
                            ArgType::Choice(w) => w[0].to_string(),
                            ArgType::Int { min, .. } => min.to_string(),
                            ArgType::BookmarkId | ArgType::Text { .. } => "x".to_string(),
                        };
                        (o.name.to_string(), v)
                    })
                    .collect();
                let with = |v: &str| {
                    let mut g = others.clone();
                    g.push((spec.name.to_string(), v.to_string()));
                    g
                };
                for v in values {
                    let a = build(k, with(&v))
                        .unwrap_or_else(|e| panic!("{} {}={v}: {e}", k.id, spec.name));
                    assert!(a.validate().is_ok());
                    assert!(a.parts().1.contains(&(spec.name, v.clone())), "{a:?}");
                    assert_eq!(parse(&a.text()), Ok(a), "{} {v}", k.id);
                }
                // A value outside the set is an error, never another choice.
                let bad = if matches!(spec.ty, ArgType::BookmarkId | ArgType::Text { .. }) {
                    ""
                } else {
                    "zzz"
                };
                assert!(build(k, with(bad)).is_err(), "{}", k.id);
            }
            if k.args.is_empty() {
                assert!(build(k, vec![]).is_ok(), "{}", k.id);
            }
        }
    }

    #[test]
    fn open_tmux_session_round_trips_and_is_listed_without_a_default_key() {
        let a = Action::OpenTmuxSession;
        assert_eq!(a.text(), "open_tmux_session");
        assert_eq!(parse(&a.text()), Ok(a.clone()));
        assert_eq!(a.title(), "Open tmux session as tabs");
        assert!(a.defaults().is_empty(), "no default key binding");
        assert!(!a.is_external());
        assert!(listed().contains(&a), "the palette lists it");
    }

    #[test]
    fn title_substitutes_in_one_pass() {
        // An id that looks like a placeholder is shown as written.
        assert_eq!(bookmark("{id}").title(), "Open bookmark {id}");
        // With two arguments a value that names the other one is not expanded again.
        let args = [("a", "{b}".to_string()), ("b", "x".to_string())];
        assert_eq!(fill_template("{a} {b} {c} {", &args), "{b} x {c} {");
    }

    #[test]
    fn every_variant_has_a_kinds_row_a_parts_arm_and_a_build_arm() {
        // Exhaustive on purpose: adding a variant stops this from compiling until it is
        // counted here, and the count must then match the KINDS table.
        fn ordinal(a: &Action) -> usize {
            match a {
                Action::NewTab => 0,
                Action::NewWindow => 1,
                Action::MoveTabToNewWindow => 2,
                Action::NewTabWithShell => 3,
                Action::CloseTab => 4,
                Action::CycleTab { .. } => 5,
                Action::MoveTab { .. } => 6,
                Action::QuickConnect => 7,
                Action::ToggleSidebar => 8,
                Action::ToggleQuickCommands => 9,
                Action::FocusSidebar => 10,
                Action::FocusSearch => 11,
                Action::NewBookmark => 12,
                Action::NewGroup => 13,
                Action::Settings => 14,
                Action::CommandPalette => 15,
                Action::ChangeFontSize { .. } => 16,
                Action::ImportExport => 17,
                Action::SyncNow => 18,
                Action::ImportSshConfig => 19,
                Action::Secrets => 20,
                Action::ManageKnownHosts => 21,
                Action::LockVault => 22,
                Action::CancelKeychainWait => 23,
                Action::Themes => 24,
                Action::Reconnect => 25,
                Action::ReconnectFresh => 26,
                Action::ToggleLogging => 27,
                Action::OpenLogFolder => 28,
                Action::SerialToggleDtr => 29,
                Action::SerialToggleRts => 30,
                Action::SerialSendBreak => 31,
                Action::SerialBaudUp => 32,
                Action::SerialBaudDown => 33,
                Action::TelnetDetails => 34,
                Action::DismissNotices => 35,
                Action::NoticeHistory => 36,
                Action::Quit => 37,
                Action::SwitchToTab { .. } => 38,
                Action::OpenBookmark { .. } => 39,
                Action::SplitPane { .. } => 40,
                Action::SplitPaneLocal { .. } => 41,
                Action::RenameTab => 42,
                Action::SaveLayout => 43,
                Action::OpenLayout { .. } => 44,
                Action::OpenFiles => 45,
                Action::PortForwards => 46,
                Action::FilesArrangement => 47,
                Action::ClosePane => 48,
                Action::DetachPane => 49,
                Action::FocusPane { .. } => 50,
                Action::ResizePane { .. } => 51,
                Action::ToggleZoom => 52,
                Action::ToggleFloatPane => 53,
                Action::Arrange { .. } => 54,
                Action::SnapPane { .. } => 55,
                Action::ToggleBroadcast { .. } => 56,
                Action::StopBroadcast => 57,
                Action::PreviousPrompt => 58,
                Action::NextPrompt => 59,
                Action::CopyLastOutput => 60,
                Action::FindInTerminal => 61,
                Action::ShowShellIntegration => 62,
                Action::RunQuickCommand { .. } => 63,
                Action::SendText { .. } => 64,
                Action::CustomizeToolbar => 65,
                Action::ToggleToolbar => 66,
                Action::CheckForUpdates => 67,
                Action::OpenProfiles => 68,
                Action::ReportProblem => 69,
                Action::ShowShortcuts => 70,
                Action::ShowAbout => 71,
                Action::ToggleAsciinemaRecord => 72,
                Action::ExportAsciinema => 73,
                Action::ManageTriggers => 74,
                Action::GenerateSshKey => 75,
                Action::Containers => 76,
                Action::ToggleAiAssistant => 77,
                Action::ToggleWidgets => 78,
                Action::ManageMcpServers => 79,
                Action::McpBridgeActivity => 98,
                Action::InbandSendFile => 80,
                Action::InbandReceiveFile => 81,
                Action::ToggleTransfers => 82,
                Action::FilesFollowTerminal => 83,
                Action::FilesGoTerminalFolder => 84,
                Action::FocusPanel { .. } => 85,
                Action::CyclePanelTab { .. } => 86,
                Action::ToggleObserveMode => 87,
                Action::ToggleFleetDiff => 88,
                Action::DiscoverHosts => 89,
                Action::NextTmuxWindow => 90,
                Action::PreviousTmuxWindow => 91,
                Action::OpenTmuxSession => 92,
                Action::SplitWithTab => 93,
                Action::ClearScrollback => 94,
                Action::SaveOutputText => 95,
                Action::OpenFilesPane => 96,
                Action::ImportBookmarks => 97,
                Action::ReopenClosedTab => 99,
                Action::CopyMode => 100,
                Action::QuickSelect => 101,
                Action::SearchAllTabs => 102,
                Action::SwapPaneNext => 103,
                Action::SwapPanePrev => 104,
                Action::RotateSplit => 105,
                Action::EqualizeSplits => 106,
                Action::TogglePinTab => 107,
                Action::AssignTabGroup => 108,
                Action::ToggleVerticalTabs => 109,
                Action::OpenCastReplay => 110,
                Action::ToggleVisor => 111,
                Action::SerialToggleHexView => 112,
                Action::SerialToggleTimestamps => 113,
                Action::SerialResetCounters => 114,
                Action::SerialSendHex => 115,
                Action::SerialSendFile => 116,
                Action::MultiHostRunner => 117,
                Action::ToggleFlightRecorder => 118,
            }
        }
        const VARIANTS: usize = 119;
        assert_eq!(KINDS.len(), VARIANTS, "one KINDS row per Action variant");
        // Each row builds an action (so `build` has an arm), whose `parts` names the same row
        // and which is a different variant from every other row's.
        let mut seen = HashSet::new();
        for k in KINDS {
            let given: Vec<(String, String)> = k
                .args
                .iter()
                .map(|s| {
                    let v = match s.ty {
                        ArgType::Choice(w) => w[0].to_string(),
                        ArgType::Int { min, .. } => min.to_string(),
                        ArgType::BookmarkId | ArgType::Text { .. } => "x".to_string(),
                    };
                    (s.name.to_string(), v)
                })
                .collect();
            let a = build(k, given).unwrap_or_else(|e| panic!("{}: {e}", k.id));
            assert_eq!(a.parts().0, k.id);
            assert!(seen.insert(ordinal(&a)), "{} repeats a variant", k.id);
        }
    }

    #[test]
    fn choice_tables_match_the_schema_and_cover_every_value() {
        let words = |id: &str, arg: &str| -> Vec<&'static str> {
            let spec = kind_by_id(id)
                .and_then(|k| k.args.iter().find(|s| s.name == arg))
                .expect("schema");
            match spec.ty {
                ArgType::Choice(w) => w.to_vec(),
                _ => panic!("not a choice"),
            }
        };
        let names: Vec<&str> = DIRECTIONS.iter().map(|(w, _)| *w).collect();
        assert_eq!(names, words("cycle_tab", "direction"));
        assert_eq!(names, words("cycle_panel_tab", "direction"));
        let names: Vec<&str> = PANEL_TARGETS.iter().map(|(w, _)| *w).collect();
        assert_eq!(names, words("focus_panel", "target"));
        let names: Vec<&str> = FONT_CHANGES.iter().map(|(w, _)| *w).collect();
        assert_eq!(names, words("change_font_size", "change"));
        let names: Vec<&str> = SPLIT_DIRECTIONS.iter().map(|(w, _)| *w).collect();
        assert_eq!(names, words("split_pane", "direction"));
        assert_eq!(names, words("split_pane_local", "direction"));
        let names: Vec<&str> = TAB_MOVES.iter().map(|(w, _)| *w).collect();
        assert_eq!(names, words("move_tab", "direction"));
        let names: Vec<&str> = FOCUS_TARGETS.iter().map(|(w, _)| *w).collect();
        assert_eq!(names, words("focus_pane", "target"));
        let names: Vec<&str> = RESIZE_DIRECTIONS.iter().map(|(w, _)| *w).collect();
        assert_eq!(names, words("resize_pane", "direction"));
        let names: Vec<&str> = ARRANGE_MODES.iter().map(|(w, _)| *w).collect();
        assert_eq!(names, words("arrange", "mode"));
        let names: Vec<&str> = SNAP_ZONES.iter().map(|(w, _)| *w).collect();
        assert_eq!(names, words("snap_pane", "zone"));
        for m in ArrangeMode::ALL {
            assert_ne!(word_of(ARRANGE_MODES, m), "?");
        }
        for z in SnapZone::ALL {
            assert_ne!(word_of(SNAP_ZONES, z), "?");
        }
        // Every value of the enums has a word (the matches are exhaustive).
        for d in [TabDirection::Next, TabDirection::Prev] {
            match d {
                TabDirection::Next | TabDirection::Prev => assert_ne!(word_of(DIRECTIONS, d), "?"),
            }
        }
        for c in [
            FontChange::Increase,
            FontChange::Decrease,
            FontChange::Reset,
        ] {
            match c {
                FontChange::Increase | FontChange::Decrease | FontChange::Reset => {
                    assert_ne!(word_of(FONT_CHANGES, c), "?")
                }
            }
        }
        // A value with no word is an action that fails validation, not another action.
        assert_eq!(word_of::<u8>(&[("a", 1)], 2), "?");
        assert!(value_of(DIRECTIONS, "direction", "sideways").is_err());
    }

    #[test]
    fn every_default_chord_obeys_the_rules_stored_chords_obey() {
        for a in listed() {
            for d in a.defaults() {
                let c = Chord::parse(d).expect("default parses");
                assert_eq!(chord_rules(&c), Ok(()), "{a:?} {d}");
            }
        }
        assert!(kind_by_id("open_bookmark").is_some_and(|k| k.external));
        assert!(bookmark("x").is_external() && !Action::NewTab.is_external());
    }

    #[test]
    fn changing_a_row_replaces_what_was_stored_for_it() {
        let o = map(&[
            ("open_bookmark:id=a", "ctrl-c"),
            ("open_bookmark:id=%61", "alt-5"),
            ("new_tab", "garbage"),
        ]);
        let mut k = Keymap::from_overrides(&o);
        assert_eq!(k.problems().len(), 3);
        // The user removes one entry for good.
        assert!(k.remove_problem("new_tab"));
        assert_eq!(k.problems().len(), 2);
        assert!(!k.overrides().contains_key("new_tab"));
        // Binding the action replaces every stored spelling of it.
        k.rebind_confirmed(&bookmark("a"), "alt-6").expect("bind");
        assert!(k.problems().is_empty(), "{:?}", k.problems());
        assert_eq!(k.overrides(), map(&[("open_bookmark:id=a", "alt-6")]));
        // Unbinding an added binding removes it.
        k.unbind(&bookmark("a")).expect("unbind");
        assert!(k.overrides().is_empty());
        assert!(!k.rows().contains(&bookmark("a")));
    }

    #[test]
    fn every_legacy_id_with_every_kind_of_value_loads_and_saves_as_before() {
        // From the review's probe: each id stored before arguments existed, with each value a
        // recorder could have written (and "" = unbound), round-trips byte for byte.
        let values = [
            "",
            "ctrl-alt-x",
            "alt-n",
            "f5",
            "ctrl-shift-k",
            "ctrl-shift-t",
        ];
        for a in listed() {
            let id = a.text();
            for v in values {
                if v.is_empty()
                    && (ESSENTIAL.contains(&a)
                        || PROTECTED.contains(&a) && !a.defaults().is_empty())
                {
                    continue; // an unbound protected action falls back to its default (reported)
                }
                if PROTECTED.contains(&a) && v == "ctrl-shift-t" {
                    continue; // another action's default: the protected one keeps its own (reported)
                }
                let o = map(&[(id.as_str(), v)]);
                let k = Keymap::from_overrides(&o);
                assert!(k.problems().is_empty(), "{id}={v:?}: {:?}", k.problems());
                if a.defaults().contains(&v) || v.is_empty() && a.defaults().is_empty() {
                    continue; // equal to the default: not written back
                }
                // Unbinding the old owner of a moved chord keeps the chord free, and the save
                // says so on the new owner too (`MOVED_CHORDS`).
                let mut want = o.clone();
                for (new, _, old) in MOVED_CHORDS {
                    if v.is_empty() && *old == a {
                        want.insert(new.text(), String::new());
                    }
                }
                assert_eq!(k.overrides(), want, "{id}={v:?}");
            }
        }
    }

    #[test]
    fn random_text_never_panics_and_what_parses_round_trips() {
        // A small deterministic fuzz of the review's (xorshift, fixed seed).
        let alpha = [
            "switch_to_tab",
            "open_bookmark",
            "cycle_tab",
            "next_tab",
            ":",
            ",",
            "=",
            "%",
            "%2C",
            "%C3",
            "%A9",
            "%FF",
            "%+1",
            "id",
            "index",
            "direction",
            "next",
            "9",
            "1",
            " ",
            "\u{e9}",
            "\0",
            "\n",
            "a",
            "-",
            "%%",
            "{id}",
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut parsed = 0;
        for _ in 0..60_000 {
            let n = (next() % 8) as usize;
            let s: String = (0..n)
                .map(|_| alpha[(next() % alpha.len() as u64) as usize])
                .collect();
            if let Ok(a) = parse(&s) {
                parsed += 1;
                assert!(a.validate().is_ok(), "{s:?}");
                let t = a.text();
                assert_eq!(parse(&t).as_ref(), Ok(&a), "{s:?} -> {t:?}");
                let _ = a.title();
                let k = Keymap::from_overrides(&map(&[(s.as_str(), "alt-z")]));
                let _ = k.overrides();
            }
            let bytes: Vec<u8> = (0..next() % 40).map(|_| (next() & 0xff) as u8).collect();
            let lossy = String::from_utf8_lossy(&bytes);
            let _ = parse(&lossy);
            let _ = Chord::parse(&lossy);
        }
        assert!(parsed > 100, "the fuzz must reach valid texts: {parsed}");
        // Any id that is accepted round-trips; any that is not fails validation.
        for _ in 0..20_000 {
            let len = 1 + (next() % 130) as usize;
            let id: String = (0..len)
                .map(|_| char::from_u32((next() % 0x3000) as u32).unwrap_or('x'))
                .collect();
            let a = bookmark(&id);
            match parse(&a.text()) {
                Ok(b) => assert_eq!(a, b),
                Err(_) => assert!(a.validate().is_err(), "{id:?}"),
            }
        }
        // A megabyte of escapes is refused at once, not decoded.
        let big = format!("open_bookmark:id={}", "%41".repeat(1_000_000));
        let t = std::time::Instant::now();
        assert!(parse(&big).is_err());
        assert!(t.elapsed() < std::time::Duration::from_millis(200));
    }

    #[test]
    fn the_import_preview_reads_a_binding_like_the_loader_does() {
        let l = describe_stored("open_bookmark:id=abc", "alt-1");
        assert_eq!(
            (l.title.as_str(), l.chord.as_str(), l.external, l.refused),
            ("Open bookmark abc", "Alt+1", true, None)
        );
        let l = describe_stored("open_bookmark:id=abc", "ctrl-c");
        assert!(l.refused.is_some_and(|r| r.contains("shell")));
        assert!(describe_stored("nope", "alt-1").refused.is_some());
        assert_eq!(describe_stored("new_tab", "").chord, "unbound");
        // Whatever the preview calls refused, the loader refuses too (and the reverse).
        for (k, v) in [
            ("new_tab", "ctrl-z"),
            ("new_tab", "x"),
            ("new_tab", "alt-q"),
            ("switch_to_tab:index=03", "alt-q"),
            ("open_bookmark:id=a", "garbage value"),
            ("open_bookmark:id=a", "alt-w"),
        ] {
            let k2 = Keymap::from_overrides(&map(&[(k, v)]));
            assert_eq!(
                describe_stored(k, v).refused.is_some(),
                !k2.problems().is_empty(),
                "{k} = {v}"
            );
        }
    }

    #[test]
    fn rows_and_load_scale_linearly() {
        // 512 and 20 000 stored bindings: the load, lookup and listing must not be quadratic.
        for n in [512usize, 20_000] {
            let mut o = BTreeMap::new();
            for i in 0..n {
                o.insert(format!("open_bookmark:id=b{i}"), format!("alt-{i}"));
            }
            let t = std::time::Instant::now();
            let k = Keymap::from_overrides(&o);
            let load = t.elapsed();
            let t = std::time::Instant::now();
            let rows = k.rows().len();
            let _ = k.lookup(&chord("ctrl-zz"));
            let list = t.elapsed();
            println!("bindings {n}: load {load:?}, rows({rows}) + lookup {list:?}");
            assert!(list < std::time::Duration::from_secs(2), "{list:?}");
            assert!(load < std::time::Duration::from_secs(5), "{load:?}");
        }
    }

    // ---- second review round

    /// Every action kind needs an explicit decision about `external` (does it send text to a
    /// session, run a snippet, open a URL or start anything?). The match has no wildcard: adding a
    /// variant does not compile until it is classified here, and the decision must agree with the
    /// `KINDS` flag.
    #[test]
    fn every_action_kind_has_an_explicit_external_decision() {
        fn decided_external(a: &Action) -> bool {
            match a {
                Action::NewTab
                | Action::MoveTabToNewWindow
                | Action::SplitWithTab
                | Action::NewTabWithShell
                | Action::CloseTab
                | Action::ReopenClosedTab
                | Action::CycleTab { .. }
                | Action::MoveTab { .. }
                | Action::QuickConnect
                | Action::ToggleSidebar
                | Action::ToggleQuickCommands
                | Action::FocusSidebar
                | Action::FocusSearch
                | Action::NewBookmark
                | Action::NewGroup
                | Action::Settings
                | Action::NewWindow
                | Action::CommandPalette
                | Action::ChangeFontSize { .. }
                | Action::ImportExport
                | Action::ImportBookmarks
                | Action::SyncNow
                | Action::ImportSshConfig
                | Action::Secrets
                | Action::ManageKnownHosts
                | Action::LockVault
                | Action::CancelKeychainWait
                | Action::Themes
                | Action::Reconnect
                | Action::ReconnectFresh
                | Action::ToggleLogging
                | Action::OpenLogFolder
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
                | Action::Quit
                | Action::SplitPane { .. }
                | Action::SplitPaneLocal { .. }
                | Action::RenameTab
                | Action::OpenFiles
                | Action::OpenFilesPane
                | Action::PortForwards
                | Action::FilesArrangement
                | Action::ClosePane
                | Action::DetachPane
                | Action::FocusPane { .. }
                | Action::ResizePane { .. }
                | Action::ToggleZoom
                | Action::ToggleFloatPane
                | Action::Arrange { .. }
                | Action::SnapPane { .. }
                | Action::StopBroadcast
                | Action::ToggleFleetDiff
                | Action::ToggleFlightRecorder
                | Action::NextTmuxWindow
                | Action::PreviousTmuxWindow
                | Action::OpenTmuxSession
                | Action::PreviousPrompt
                | Action::NextPrompt
                | Action::CopyLastOutput
                | Action::ShowShellIntegration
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
                | Action::CheckForUpdates
                | Action::OpenProfiles
                | Action::ReportProblem
                | Action::ShowShortcuts
                | Action::ShowAbout
                | Action::SwitchToTab { .. }
                | Action::CustomizeToolbar
                | Action::ToggleToolbar
                | Action::ToggleAsciinemaRecord
                | Action::ExportAsciinema
                | Action::OpenCastReplay
                | Action::ToggleVisor
                | Action::ManageTriggers
                | Action::GenerateSshKey
                | Action::Containers
                | Action::DiscoverHosts
                | Action::MultiHostRunner
                | Action::ToggleAiAssistant
                | Action::ToggleWidgets
                | Action::ManageMcpServers
                | Action::McpBridgeActivity
                | Action::SaveLayout
                | Action::InbandSendFile
                | Action::InbandReceiveFile
                | Action::FilesFollowTerminal
                | Action::FilesGoTerminalFolder
                | Action::ToggleTransfers
                | Action::FocusPanel { .. }
                | Action::CyclePanelTab { .. }
                | Action::ClearScrollback
                | Action::SaveOutputText
                | Action::ToggleObserveMode => false,
                Action::OpenBookmark { .. }
                | Action::ToggleBroadcast { .. }
                | Action::RunQuickCommand { .. }
                | Action::SendText { .. }
                | Action::OpenLayout { .. } => true,
            }
        }
        let mut samples = listed();
        samples.push(tab(1));
        samples.push(bookmark("x"));
        samples.push(Action::RunQuickCommand { id: "x".into() });
        samples.push(Action::SendText {
            text: "ls".into(),
            enter: true,
        });
        samples.push(Action::OpenLayout { id: "x".into() });
        for a in &samples {
            assert_eq!(
                decided_external(a),
                a.is_external(),
                "{}: the KINDS flag disagrees with the decision",
                a.text()
            );
        }
        // Every kind of the table is covered by a sample.
        for k in KINDS {
            assert!(
                samples
                    .iter()
                    .any(|a| a.kind().is_some_and(|x| x.id == k.id)),
                "no sample of kind {}",
                k.id
            );
        }
    }

    #[test]
    fn the_over_limit_summary_has_its_own_identity() {
        let mut o = BTreeMap::new();
        o.insert(String::new(), "alt-1".to_string()); // a stored key that is empty
        for i in 0..(MAX_BINDINGS + 5) {
            o.insert(
                format!("open_bookmark:id=z{i:04}"),
                "ctrl-alt-j".to_string(),
            );
        }
        let mut k = Keymap::from_overrides(&o);
        assert!(k.problems().iter().any(|p| p.over_limit > 0), "summary");
        // Removing the problem of the stored key "" leaves the summary and the over-limit entries.
        let before = k.overrides().len();
        assert!(k.remove_problem(""));
        assert!(k.problems().iter().any(|p| p.over_limit > 0));
        assert_eq!(k.overrides().len(), before - 1);
        // "Remove all" deletes the over-limit entries from what is stored.
        let n = k.remove_over_limit();
        assert!(n > 0);
        assert!(k.problems().iter().all(|p| p.over_limit == 0));
        assert_eq!(k.overrides().len(), before - 1 - n);
    }

    #[test]
    fn essential_actions_keep_their_default_chord_when_a_stored_binding_collides() {
        // Settings and the palette stored on one chord: neither would open by keyboard.
        let k =
            Keymap::from_overrides(&map(&[("settings", "alt-8"), ("command_palette", "alt-8")]));
        assert!(k.conflicts().is_empty(), "{:?}", k.conflicts());
        assert_eq!(k.lookup(&chord("ctrl-,")), Some(Action::Settings));
        assert_eq!(k.lookup(&chord("alt-8")), Some(Action::CommandPalette));
        assert!(
            k.problems().iter().any(|p| p.key == "settings"),
            "{:?}",
            k.problems()
        );
        // Another action stored on an essential action's default chord loses it, and is reported.
        let k = Keymap::from_overrides(&map(&[("new_tab", "ctrl-,"), ("quit", "ctrl-shift-w")]));
        assert_eq!(k.lookup(&chord("ctrl-,")), Some(Action::Settings));
        assert!(k.problems().iter().any(|p| p.key == "new_tab"));
        assert!(
            k.problems().iter().any(|p| p.key == "quit"),
            "{:?}",
            k.problems()
        );
        assert!(k.overrides().contains_key("new_tab"), "kept as stored");
        assert!(k.conflicts().is_empty());
    }

    #[test]
    fn an_action_that_starts_something_may_not_take_over_copy_and_paste() {
        for c in ["ctrl-shift-c", "ctrl-shift-v", "ctrl-insert"] {
            let k = Keymap::from_overrides(&map(&[("open_bookmark:id=a", c)]));
            assert_eq!(k.lookup(&chord(c)), None, "{c}");
            assert!(
                k.problems()
                    .iter()
                    .any(|p| p.reason.contains("copy and paste")),
                "{c}: {:?}",
                k.problems()
            );
            assert!(describe_stored("open_bookmark:id=a", c).refused.is_some());
            // The recorder refuses it too.
            let km = Keymap::from_overrides(&BTreeMap::new());
            assert!(matches!(
                km.validate(&bookmark("a"), c),
                Err(BindError::ShadowsClipboard(_))
            ));
        }
        // Nor may an action that only changes the window.
        let k = Keymap::from_overrides(&map(&[("toggle_sidebar", "ctrl-shift-c")]));
        assert_eq!(k.lookup(&chord("ctrl-shift-c")), None);
    }

    #[test]
    fn a_stored_chord_terminal_programs_use_is_applied_and_flagged() {
        let k = Keymap::from_overrides(&map(&[
            ("toggle_sidebar", "alt-n"),
            ("new_tab", "ctrl-shift-j"),
        ]));
        assert_eq!(
            k.lookup(&chord("alt-n")),
            Some(Action::ToggleSidebar),
            "applied, not refused"
        );
        assert!(k.problems().is_empty());
        assert!(k.terminal_flag(&Action::ToggleSidebar).is_some());
        assert!(k.terminal_flag(&Action::NewTab).is_none());
        assert!(
            describe_stored("toggle_sidebar", "alt-n")
                .terminal_use
                .is_some()
        );
        assert!(describe_stored("toggle_sidebar", "alt-n").refused.is_none());
    }

    #[test]
    fn unknown_key_names_are_refused_and_essentials_stay_reachable() {
        let mut o = BTreeMap::new();
        o.insert("settings".to_string(), "ctrl-alt-nosuchkey".to_string());
        o.insert("command_palette".to_string(), "f99".to_string());
        o.insert("quit".to_string(), "".to_string());
        let k = Keymap::from_overrides(&o);
        let essentials: &[Action] = &[Action::Settings, Action::CommandPalette, Action::Quit];
        for a in essentials {
            assert!(!k.chords(a).is_empty(), "{a:?} lost its chord");
            assert_eq!(k.chords(a), default_chords(a).as_slice(), "{a:?}");
        }
        let keys: Vec<&str> = k.problems().iter().map(|p| p.key.as_str()).collect();
        let expected_keys: &[&str] = &["settings", "command_palette", "quit"];
        for want in expected_keys {
            assert!(keys.contains(want), "{want} not reported: {keys:?}");
        }
        // Kept verbatim for the file.
        assert_eq!(k.overrides().get("quit").map(String::as_str), Some(""));
        assert_eq!(
            k.overrides().get("settings").map(String::as_str),
            Some("ctrl-alt-nosuchkey")
        );
        assert!(
            describe_stored("settings", "ctrl-alt-nosuchkey")
                .refused
                .is_some()
        );
        assert!(describe_stored("quit", "").refused.is_some());
        assert!(describe_stored("toggle_sidebar", "").refused.is_none());
    }

    #[test]
    fn protected_actions_cannot_be_unbound_but_can_be_rebound() {
        let mut km = Keymap::from_overrides(&BTreeMap::new());
        assert!(km.unbind(&Action::Quit).is_err());
        assert!(km.unbind(&Action::CommandPalette).is_err());
        assert!(km.unbind(&Action::Settings).is_err());
        assert!(km.rebind(&Action::Settings, "ctrl-alt-j").is_ok());
        assert_eq!(km.label(&Action::Settings).as_deref(), Some("Ctrl+Alt+J"));
    }

    #[test]
    fn clipboard_chords_are_refused_for_every_action() {
        let mut o = BTreeMap::new();
        o.insert("close_tab".to_string(), "ctrl-shift-v".to_string());
        o.insert("quit".to_string(), "shift-ctrl-C".to_string());
        let k = Keymap::from_overrides(&o);
        assert_eq!(k.lookup(&Chord::from_key("v", true, false, true)), None);
        assert_eq!(k.lookup(&Chord::from_key("c", true, false, true)), None);
        let keys: Vec<&str> = k.problems().iter().map(|p| p.key.as_str()).collect();
        assert!(
            keys.contains(&"close_tab") && keys.contains(&"quit"),
            "{keys:?}"
        );
        assert!(!k.chords(&Action::Quit).is_empty());
        assert!(
            describe_stored("close_tab", "ctrl-shift-v")
                .refused
                .is_some()
        );
        let km = Keymap::from_overrides(&BTreeMap::new());
        assert!(matches!(
            km.validate_confirmed(&Action::CloseTab, "ctrl-shift-v"),
            Err(BindError::ShadowsClipboard(_))
        ));
    }

    #[test]
    fn known_keys_cover_what_the_recorder_can_emit() {
        for k in [
            "a", "z", "0", "9", ",", ".", "/", "\\", "[", "-", "`", "enter", "pageup", "f1", "f24",
        ] {
            assert!(is_known_key(k), "{k}");
        }
        for k in ["f0", "f25", "f99", "nosuchkey", "ab", ""] {
            assert!(!is_known_key(k), "{k}");
        }
        let km = Keymap::from_overrides(&BTreeMap::new());
        assert!(km.validate(&Action::NewTab, "ctrl-alt-nosuchkey").is_err());
    }

    #[test]
    fn starting_broadcast_is_external_and_stopping_it_is_free() {
        let tab = Action::ToggleBroadcast {
            scope: BroadcastScope::Tab,
        };
        let all = Action::ToggleBroadcast {
            scope: BroadcastScope::All,
        };
        assert!(tab.is_external() && all.is_external());
        assert!(!Action::StopBroadcast.is_external());
        assert!(
            tab.fixed_fingerprint().is_some()
                && Action::StopBroadcast.fixed_fingerprint().is_none()
        );
        assert!(bookmark("x").fixed_fingerprint().is_none());
        // Neither takes a clipboard chord.
        let km = Keymap::from_overrides(&BTreeMap::new());
        for a in [&tab, &all, &Action::StopBroadcast] {
            for c in ["ctrl-shift-v", "ctrl-shift-c"] {
                assert!(
                    matches!(
                        km.validate_confirmed(a, c),
                        Err(BindError::ShadowsClipboard(_))
                    ),
                    "{} {c}",
                    a.text()
                );
            }
        }
        // An imported binding for it is flagged as one that asks first.
        let d = describe_stored("toggle_broadcast_tab", "ctrl-alt-b");
        assert!(d.external, "{d:?}");
        assert!(!describe_stored("stop_broadcast", "ctrl-alt-b").external);
    }

    #[test]
    fn a_key_that_stays_down_is_a_repeat_until_it_is_released() {
        use std::time::{Duration, Instant};
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let ca = (true, true, false, false);
        let mut k = KeyRepeat::default();
        // The press, then the stream of repeats after the initial delay.
        assert!(!k.press("r", ca, ms(0)));
        for i in 1..60 {
            assert!(k.press("r", ca, ms(600 + i * 33)), "repeat {i}");
        }
        // Released: the next press is a new one, and a second hold again repeats.
        k.release("r", ms(2600));
        assert!(!k.press("r", ca, ms(3000)));
        assert!(k.press("r", ca, ms(3600)));
        // Another key's release does not end it; another key's press replaces it.
        k.release("x", ms(3610));
        assert!(k.press("r", ca, ms(3633)));
        assert!(!k.press("x", ca, ms(3700)));
        assert!(!k.press("r", ca, ms(3733)));
        // The same key with other modifiers is another press.
        assert!(!k.press("r", (true, false, false, false), ms(3766)));
        assert!(!k.press("r", (false, false, false, true), ms(3790)));
        // A release that never arrives does not lock the key out: any other key ends the hold
        // (the held key itself does not).
        let mut k = KeyRepeat::default();
        assert!(!k.press("r", ca, ms(0)));
        k.other_key("r");
        assert!(k.press("r", ca, ms(100)));
        k.other_key("escape");
        assert!(!k.press("r", ca, ms(200)));
        // A busy main thread does not split a hold: a repeat handled late is still a repeat.
        let mut k = KeyRepeat::default();
        assert!(!k.press("r", ca, ms(0)));
        assert!(k.press("r", ca, ms(1500)));
        // The last bound: with no release and no other key, the key is new after the window.
        assert!(!k.press("r", ca, ms(1500 + 2000)));
        // Quick separate presses with their releases are never repeats.
        let mut k = KeyRepeat::default();
        for i in 0..5 {
            assert!(!k.press("r", ca, ms(i * 300)));
            k.release("r", ms(i * 300 + 60));
        }
        // A repeat whose release got through (X11 sends release and press together; the toolkit
        // drops the release only when both are in one batch): still a repeat.
        let mut k = KeyRepeat::default();
        assert!(!k.press("r", ca, ms(0)));
        for i in 1..40u64 {
            k.release("r", ms(600 + i * 33));
            assert!(k.press("r", ca, ms(600 + i * 33 + 20)), "repeat {i}");
        }
        // The real release at the end of that hold, then a press: new.
        k.release("r", ms(2000));
        assert!(!k.press("r", ca, ms(2000 + 100)));
    }

    #[test]
    fn a_held_key_never_repeats_an_external_action() {
        assert_eq!(key_press(false, true), KeyPress::Run);
        assert_eq!(key_press(true, true), KeyPress::IgnoreRepeat);
        // Ordinary actions keep their repeat (font size, tab cycling).
        assert_eq!(key_press(true, false), KeyPress::Run);
        assert_eq!(key_press(false, false), KeyPress::Run);
        // Every kind, through the real classification: external kinds ignore a repeat.
        for k in KINDS {
            let want = if k.external {
                KeyPress::IgnoreRepeat
            } else {
                KeyPress::Run
            };
            assert_eq!(key_press(true, k.external), want, "{}", k.id);
        }
        let q = Action::RunQuickCommand { id: "x".into() };
        assert_eq!(q.on_key_press(true), KeyPress::IgnoreRepeat);
        assert_eq!(q.on_key_press(false), KeyPress::Run);
        assert_eq!(Action::NewTab.on_key_press(true), KeyPress::Run);
        assert_eq!(
            Action::ToggleBroadcast {
                scope: BroadcastScope::All
            }
            .on_key_press(true),
            KeyPress::IgnoreRepeat
        );
    }

    #[test]
    fn a_held_key_does_not_split_or_reconnect_over_and_over() {
        let split = |d| Action::SplitPane { direction: d };
        for a in [
            split(SplitDirection::Right),
            Action::SplitPaneLocal {
                direction: SplitDirection::Down,
            },
            Action::Reconnect,
            Action::RenameTab,
        ] {
            assert_eq!(a.on_key_press(true), KeyPress::IgnoreRepeat, "{}", a.text());
            assert_eq!(a.on_key_press(false), KeyPress::Run, "{}", a.text());
        }
        // Not an external action, though: it needs no confirmation of its binding.
        assert!(!Action::Reconnect.is_external());
        // Ordinary actions keep their repeat.
        let next = Action::CycleTab {
            direction: TabDirection::Next,
        };
        assert_eq!(next.on_key_press(true), KeyPress::Run);
    }

    #[test]
    fn running_a_quick_command_is_external_bindable_and_not_listed() {
        let a = parse("run_quick_command:id=0b7f-c1").expect("parses");
        assert_eq!(
            a,
            Action::RunQuickCommand {
                id: "0b7f-c1".into()
            }
        );
        assert_eq!(a.text(), "run_quick_command:id=0b7f-c1");
        assert_eq!(a.quick_command_id(), Some("0b7f-c1"));
        assert!(a.is_external(), "it sends text to a session");
        assert!(kind_by_id("run_quick_command").is_some_and(|k| k.external));
        // It has no fixed word: its confirmation is bound to the command's content instead.
        assert!(a.fixed_fingerprint().is_none());
        // One entry per saved command is made by the palette, not one generic row.
        assert!(
            !listed()
                .iter()
                .any(|x| matches!(x, Action::RunQuickCommand { .. }))
        );
        // The id is checked like any id (no control characters, bounded).
        assert!(parse("run_quick_command:id=").is_err());
        assert!(parse("run_quick_command:id=%0A").is_err());
        assert!(parse(&format!("run_quick_command:id={}", "a".repeat(129))).is_err());
        assert!(parse("run_quick_command").is_err(), "the id is required");
        // A binding from a file applies, is flagged as asking first, and cannot take a
        // clipboard chord.
        let km = Keymap::from_overrides(&map(&[("run_quick_command:id=q1", "alt-9")]));
        assert_eq!(km.label(&a), None);
        let q1 = Action::RunQuickCommand { id: "q1".into() };
        assert_eq!(km.label(&q1).as_deref(), Some("Alt+9"));
        assert!(describe_stored("run_quick_command:id=q1", "alt-9").external);
        assert!(matches!(
            Keymap::from_overrides(&BTreeMap::new()).validate_confirmed(&q1, "ctrl-shift-v"),
            Err(BindError::ShadowsClipboard(_))
        ));
        let shadow = Keymap::from_overrides(&map(&[("run_quick_command:id=q1", "ctrl-shift-v")]));
        assert_eq!(shadow.label(&q1), None, "refused, not applied");
    }

    /// The actions that had no default key in rc.3 and got one in rc.4.
    fn rc4_defaults() -> Vec<(Action, &'static str)> {
        let cast = |s| Action::ToggleBroadcast { scope: s };
        vec![
            (Action::Reconnect, "ctrl-shift-r"),
            (Action::NewGroup, "ctrl-shift-f6"),
            (cast(BroadcastScope::Tab), "ctrl-shift-f3"),
            (cast(BroadcastScope::All), "ctrl-shift-f4"),
            (Action::StopBroadcast, "ctrl-shift-f5"),
        ]
    }

    #[test]
    fn the_rc4_actions_have_default_keys_that_clash_with_nothing() {
        let k = Keymap::from_overrides(&BTreeMap::new());
        for (a, c) in rc4_defaults() {
            assert_eq!(
                k.lookup(&chord(c)),
                Some(a.clone()),
                "{c} runs {}",
                a.text()
            );
            assert!(
                NEW_DEFAULTS.iter().any(|(x, y)| *x == a && *y == c),
                "{} is added through NEW_DEFAULTS",
                a.text()
            );
        }
        assert!(k.conflicts().is_empty(), "{:?}", k.conflicts());
    }

    #[test]
    fn a_users_own_binding_beats_a_new_default_key() {
        // A user who already put "new_tab" on a chord the update would give to another action.
        for (a, c) in rc4_defaults() {
            let k = Keymap::from_overrides(&map(&[("new_tab", c)]));
            assert_eq!(
                k.lookup(&chord(c)),
                Some(Action::NewTab),
                "{c} stays the user's"
            );
            assert!(
                k.chords(&a).is_empty(),
                "{} goes without its default",
                a.text()
            );
            assert!(k.conflicts().is_empty(), "{c}");
        }
        // A user who bound the action itself keeps that, and the default is not added.
        let k = Keymap::from_overrides(&map(&[("reconnect", "alt-r")]));
        assert_eq!(k.chords(&Action::Reconnect), &[chord("alt-r")]);
        assert_eq!(k.lookup(&chord("ctrl-shift-r")), None);
        // Unbinding it on purpose also stays unbound.
        let k = Keymap::from_overrides(&map(&[("new_group", "")]));
        assert!(k.chords(&Action::NewGroup).is_empty());
    }

    #[test]
    fn rename_tab_and_the_local_split_exist_as_actions() {
        let k = Keymap::from_overrides(&BTreeMap::new());
        assert!(listed().contains(&Action::RenameTab));
        assert_eq!(parse("rename_tab").ok(), Some(Action::RenameTab));
        assert_eq!(Action::RenameTab.title(), "Rename tab...");
        for (id, d) in [
            ("split_pane_local:direction=right", SplitDirection::Right),
            ("split_pane_local:direction=down", SplitDirection::Down),
        ] {
            let a = Action::SplitPaneLocal { direction: d };
            assert_eq!(parse(id).ok(), Some(a.clone()));
            assert!(listed().contains(&a));
            assert!(
                k.chords(&a).is_empty(),
                "no default: the plain split is the key"
            );
        }
    }

    #[test]
    fn non_canonical_override_key_cannot_bypass_protected_or_new_defaults() {
        // A percent-encoded argument parses to the same Action under a non-canonical raw key.
        let non_canon = "cycle_tab:direction=%6eext";
        let parsed = parse(non_canon).expect("non-canonical key parses");
        assert_ne!(non_canon, parsed.text());

        // Attempting to bind it to Settings' protected default chord must be rejected rather
        // than leaving both actions sharing the chord.
        let settings_chord = default_chords(&Action::Settings)
            .first()
            .expect("Settings has a default")
            .to_string_canonical();
        let km = Keymap::from_overrides(&map(&[(non_canon, &settings_chord)]));
        assert_eq!(
            km.lookup(&chord(&settings_chord)),
            Some(Action::Settings),
            "protected action keeps its shortcut"
        );
        assert!(
            km.problems().iter().any(|p| p.key == non_canon),
            "non-canonical offending key is reported as a problem"
        );
        assert!(km.conflicts().is_empty(), "no conflict left behind");

        // A user binding written under a non-canonical key also beats a NEW_DEFAULTS chord.
        let (new_action, new_chord) = NEW_DEFAULTS[0].clone();
        let km = Keymap::from_overrides(&map(&[(non_canon, new_chord)]));
        assert_eq!(
            km.lookup(&chord(new_chord)),
            Some(parsed),
            "non-canonical user binding wins over new default"
        );
        assert!(
            !km.chords(&new_action).contains(&chord(new_chord)),
            "new default chord dropped cleanly"
        );
        assert!(km.conflicts().is_empty(), "no conflict left behind");
    }

    #[test]
    fn remove_problem_and_changed_decrement_unlisted_problem_count() {
        let mut raw = BTreeMap::new();
        for i in 0..(MAX_PROBLEMS + 3) {
            raw.insert(format!("unknown_action_{i:03}"), "alt-x".into());
        }
        let mut km = Keymap::from_overrides(&raw);
        assert_eq!(km.problems().len(), MAX_PROBLEMS);
        assert_eq!(km.problem_count(), MAX_PROBLEMS + 3);

        // Removing an unlisted problem (beyond MAX_PROBLEMS) decrements problem_count.
        let unlisted_key = format!("unknown_action_{:03}", MAX_PROBLEMS + 2);
        assert!(
            !km.problems().iter().any(|p| p.key == unlisted_key),
            "key is in the unlisted tail"
        );
        assert!(km.remove_problem(&unlisted_key));
        assert_eq!(km.problem_count(), MAX_PROBLEMS + 2);
        assert!(!km.remove_problem(&unlisted_key));
        assert_eq!(km.problem_count(), MAX_PROBLEMS + 2);
    }

    #[test]
    fn send_text_is_external_bounded_sanitised_and_round_trips() {
        let a = Action::SendText {
            text: "uname -a\nuptime".into(),
            enter: true,
        };
        assert!(a.is_external());
        assert_eq!(a.on_key_press(true), KeyPress::IgnoreRepeat);
        let serialized = a.text();
        assert_eq!(parse(&serialized), Ok(a.clone()));
        assert!(parse("send_text:text=whoami").is_ok());
        assert_eq!(
            parse("send_text:text=whoami"),
            Ok(Action::SendText {
                text: "whoami".into(),
                enter: false
            })
        );
        // Empty, control characters, oversized text/lines are rejected.
        assert!(parse("send_text:text=").is_err());
        assert!(parse("send_text:text=%20%20").is_err());
        assert!(parse("send_text:text=bad%1Besc").is_err());
        assert!(parse("send_text:text=bad%0Dcr").is_err());
        assert!(
            parse(&format!(
                "send_text:text={}",
                "a".repeat(MAX_SEND_TEXT_BYTES + 1)
            ))
            .is_err()
        );
        assert!(
            Action::SendText {
                text: std::iter::repeat_n("x", MAX_SEND_TEXT_LINES + 1)
                    .collect::<Vec<_>>()
                    .join("\n"),
                enter: false,
            }
            .validate()
            .is_err()
        );
        // Title strips control/bidi chars so untrusted text never injects into single-line UI chrome.
        let evil = Action::SendText {
            text: "ls\n\u{202E}rm -rf /".into(),
            enter: false,
        };
        assert!(!evil.title().contains('\n'));
        assert!(!evil.title().contains('\u{202E}'));
    }

    /// A user who unbound the old owner of a moved chord freed it for the program in the
    /// terminal: the new owner does not take it, and the choice survives a save and reload.
    #[test]
    fn a_chord_the_user_freed_is_not_taken_by_its_new_owner() {
        for (old_id, new_action, c) in [
            ("focus_search", Action::FindInTerminal, "ctrl-shift-f"),
            ("close_tab", Action::ClosePane, "ctrl-shift-w"),
            ("quick_connect", Action::NewWindow, "ctrl-shift-n"),
        ] {
            let fresh = Keymap::from_overrides(&BTreeMap::new());
            assert_eq!(fresh.lookup(&chord(c)), Some(new_action.clone()), "{c}");
            let k = Keymap::from_overrides(&map(&[(old_id, "")]));
            assert!(k.problems().is_empty(), "{:?}", k.problems());
            assert_eq!(k.lookup(&chord(c)), None, "{old_id} unbound keeps {c} free");
            let again = Keymap::from_overrides(&k.overrides());
            assert_eq!(again.lookup(&chord(c)), None, "{c} still free after a save");
        }
    }

    /// The new-user pass (the owner, 2026-12-02): keys that moved away from an action leave it
    /// unbound, and the snap actions have no default keys (they stay in the palette).
    #[test]
    fn keys_moved_by_the_new_user_pass_leave_their_old_chords_free() {
        use crate::ui::floating::SnapZone;
        let k = Keymap::from_overrides(&BTreeMap::new());
        for old in [
            "ctrl-shift-h",
            "ctrl-shift-x",
            "ctrl-alt-n",
            "ctrl-alt-left",
            "ctrl-alt-right",
            "ctrl-alt-up",
            "ctrl-alt-down",
        ] {
            assert_eq!(k.lookup(&chord(old)), None, "{old} is unbound");
        }
        #[cfg(not(target_os = "macos"))]
        assert!(k.chords(&Action::CloseTab).is_empty());
        for zone in [
            SnapZone::LeftHalf,
            SnapZone::RightHalf,
            SnapZone::TopHalf,
            SnapZone::BottomHalf,
        ] {
            assert!(k.chords(&Action::SnapPane { zone }).is_empty());
        }
    }

    #[test]
    fn later_default_keys_are_in_new_defaults_and_non_altgr() {
        let expected = [
            (Action::ToggleFloatPane, "ctrl-shift-f7"),
            // The new-user pass: keys moved to the common terminal conventions.
            (Action::FindInTerminal, "ctrl-shift-f"),
            (Action::ClosePane, "ctrl-shift-w"),
            (Action::NewWindow, "ctrl-shift-n"),
            (Action::QuickConnect, "ctrl-shift-g"),
            (Action::FocusSearch, "ctrl-shift-l"),
            (Action::ReopenClosedTab, "ctrl-shift-a"),
            (Action::CopyMode, "ctrl-shift-m"),
            (Action::QuickSelect, "ctrl-shift-i"),
        ];
        let k = Keymap::from_overrides(&BTreeMap::new());
        assert!(k.conflicts().is_empty(), "{:?}", k.conflicts());
        for (a, c) in &expected {
            let parsed = chord(c);
            assert!(
                !(parsed.ctrl
                    && parsed.alt
                    && parsed.key.chars().count() == 1
                    && parsed.key.chars().all(|ch| ch.is_ascii_alphabetic())),
                "default chord {c} must not collide with Windows AltGr+letter"
            );
            assert_eq!(k.lookup(&parsed), Some(a.clone()), "{c} runs {}", a.text());
            assert!(
                NEW_DEFAULTS.iter().any(|(x, y)| x == a && y == c),
                "{} must be listed in NEW_DEFAULTS",
                a.text()
            );
            // User's own binding on that chord wins over the new default.
            let custom = Keymap::from_overrides(&map(&[("new_tab", c)]));
            assert_eq!(custom.lookup(&parsed), Some(Action::NewTab));
            assert!(custom.chords(a).is_empty());
            assert!(custom.conflicts().is_empty());
        }
    }

    #[test]
    fn platform_cmd_and_super_chords_parse_format_and_validate() {
        let q = Chord::parse("cmd-q").expect("cmd-q");
        assert!(q.platform && !q.ctrl && !q.alt && !q.shift && q.key == "q");
        assert_eq!(q.to_string_canonical(), "cmd-q");
        assert_eq!(Chord::parse("super-q"), Some(q.clone()));
        assert_eq!(
            Chord::parse("Cmd-Shift-P")
                .expect("p")
                .to_string_canonical(),
            "cmd-shift-p"
        );
        assert_eq!(
            Chord::parse("ctrl-alt-cmd-shift-f1")
                .expect("all")
                .to_string_canonical(),
            "ctrl-alt-cmd-shift-f1"
        );
        #[cfg(target_os = "macos")]
        {
            assert_eq!(q.pretty(), "Cmd+Q");
            assert_eq!(
                Chord::parse("cmd-shift-p").expect("p").pretty(),
                "Cmd+Shift+P"
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(q.pretty(), "Super+Q");
            assert_eq!(
                Chord::parse("cmd-shift-p").expect("p").pretty(),
                "Super+Shift+P"
            );
        }
        // Platform modifier satisfies NeedsModifier and never flags terminal_use.
        let km = Keymap::from_overrides(&BTreeMap::new());
        for s in ["cmd-k", "super-k", "cmd-alt-a", "cmd-enter", "ctrl-cmd-c"] {
            let c = Chord::parse(s).expect("parse");
            assert_eq!(chord_rules(&c), Ok(()), "{s}");
            assert_eq!(terminal_use(&c), None, "{s}");
            assert!(km.validate(&Action::NewGroup, s).is_ok(), "{s}");
        }
        // Lookup distinguishes platform chords from Ctrl/Alt/bare chords.
        let mut km = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(km.rebind(&Action::NewGroup, "cmd-k"), Ok("cmd-k".into()));
        assert_eq!(
            km.lookup(&Chord::from_modifiers("k", false, false, false, true)),
            Some(Action::NewGroup)
        );
        assert_eq!(km.lookup(&Chord::from_key("k", false, false, false)), None);
        // Cmd+C / Cmd+V / Cmd+A cannot be hijacked on macOS.
        #[cfg(target_os = "macos")]
        {
            for c in ["cmd-c", "cmd-v", "cmd-a"] {
                assert!(
                    matches!(
                        km.validate_confirmed(&Action::NewGroup, c),
                        Err(BindError::ShadowsClipboard(_))
                    ),
                    "{c}"
                );
                let bm = Action::OpenBookmark { id: "a".into() };
                assert!(
                    matches!(
                        km.validate_confirmed(&bm, c),
                        Err(BindError::ShadowsClipboard(_))
                    ),
                    "{c} external"
                );
            }
        }
    }

    #[test]
    fn repeated_cmd_presses_without_keyup_within_window_are_not_swallowed_when_not_held() {
        use std::time::{Duration, Instant};
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let cmd = (false, false, false, true);
        let mut k = KeyRepeat::default();
        // Rapidly pressing Cmd+1 twice within 2s without any release event (as AppKit behaves
        // while Cmd stays held) must not treat the second press (`is_held == false`) as a repeat.
        assert!(!k.check_held("1", cmd, ms(0), false, false));
        assert!(!k.check_held("1", cmd, ms(250), false, false));
        assert!(!k.check_held("1", cmd, ms(500), false, true));
        // An actual OS-reported auto-repeat (`is_held == true`) is still reported as held.
        assert!(k.check_held("1", cmd, ms(550), true, true));
        assert!(k.check_held("1", cmd, ms(580), true, false));
        // On macOS (`use_os_flag_only = true`), even non-Cmd chords trust `is_held == false` across
        // repeated presses within 2s without keyUp, and `clear()` resets X11 timer state on blur.
        let ca = (true, true, false, false);
        assert!(!k.check_held("r", ca, ms(600), false, true));
        assert!(!k.check_held("r", ca, ms(800), false, true));
        assert!(!k.check_held("r", ca, ms(1000), false, false));
        k.clear();
        assert!(!k.check_held("r", ca, ms(1100), false, false));
    }

    #[test]
    fn reset_all_restores_defaults_and_clears_overrides() {
        let mut overrides = BTreeMap::new();
        overrides.insert("new_tab".to_string(), "ctrl-alt-j".to_string());
        overrides.insert("open_bookmark:id=bm1".to_string(), "ctrl-alt-b".to_string());
        overrides.insert("bogus_action".to_string(), "ctrl-alt-z".to_string());
        let mut km = Keymap::from_overrides(&overrides);
        assert!(!km.overrides().is_empty());
        assert!(!km.problems().is_empty());

        km.reset_all();
        assert!(km.overrides().is_empty());
        assert!(km.problems().is_empty());
        assert!(km.conflicts().is_empty());
        #[cfg(target_os = "macos")]
        assert_eq!(km.label(&Action::NewTab).as_deref(), Some("Cmd+T"));
        #[cfg(not(target_os = "macos"))]
        assert_eq!(km.label(&Action::NewTab).as_deref(), Some("Ctrl+Shift+T"));
        assert_eq!(km.lookup(&chord("ctrl-alt-j")), None);
    }

    #[test]
    fn panel_navigation_default_chords_are_wm_safe_and_avoid_reserved_chords() {
        let km = Keymap::from_overrides(&BTreeMap::new());
        let expected = [
            (
                Action::FocusPanel {
                    target: PanelTarget::Next,
                },
                "ctrl-shift-f11",
            ),
            (
                Action::FocusPanel {
                    target: PanelTarget::Prev,
                },
                "ctrl-shift-f12",
            ),
            (
                Action::FocusPanel {
                    target: PanelTarget::Terminal,
                },
                "ctrl-shift-f10",
            ),
            (
                Action::CyclePanelTab {
                    direction: TabDirection::Next,
                },
                "ctrl-alt-shift-pagedown",
            ),
            (
                Action::CyclePanelTab {
                    direction: TabDirection::Prev,
                },
                "ctrl-alt-shift-pageup",
            ),
        ];
        for (act, text) in expected {
            let c = chord(text);
            assert_eq!(chord_rules(&c), Ok(()), "{text}");
            assert_eq!(terminal_use(&c), None, "{text}");
            assert_eq!(km.lookup(&c), Some(act), "{text}");
        }
        // WM-intercepted chords must remain unbound, and ctrl-shift-f9 stays bound to Observe Mode.
        for avoided in ["alt-f6", "alt-shift-f6", "alt-f7", "alt-shift-f7"] {
            assert_eq!(km.lookup(&chord(avoided)), None, "{avoided}");
        }
        assert_eq!(
            km.lookup(&chord("ctrl-shift-f9")),
            Some(Action::ToggleObserveMode),
            "ctrl-shift-f9 must stay reserved for ToggleObserveMode"
        );
    }
}
