//! The terminal's right-click menu: what it holds for a given state, the words that turn text
//! into a link or a web search, and the "Right-click with a selection" setting.
//!
//! Everything here is a pure function of plain data (no window, no clipboard), so each rule is
//! unit tested. The view decides *whether* a right click opens the menu ([`decide`], following
//! the mouse-reporting rules of `mouse.rs`) and what the text under it is; the root builds the
//! menu from [`items`] and runs the answer.

use crate::ui::menu::MenuItem;
use gpui::{Pixels, Point};
use nekoterm_store::settings::AppSettings;
use std::ops::RangeInclusive;

/// The stored choice, under the generic `ui.*` settings keys (absent means the menu).
pub const KEY: &str = "ui.right_click";

/// What a right click does when no full-screen program wants it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RightClick {
    /// Open the menu (the default).
    #[default]
    Menu,
    /// PuTTY style: copy the selection and clear it; with no selection, paste.
    Copy,
}

pub fn serialize(m: RightClick) -> &'static str {
    match m {
        RightClick::Menu => "menu",
        RightClick::Copy => "copy",
    }
}

/// Unknown or missing text means the menu: a value from a newer build never breaks right click.
pub fn parse(s: &str) -> RightClick {
    match s {
        "copy" => RightClick::Copy,
        _ => RightClick::Menu,
    }
}

pub fn chosen(s: &AppSettings) -> RightClick {
    s.extra
        .get(KEY)
        .and_then(|v| v.as_str())
        .map_or(RightClick::Menu, parse)
}

/// What the view does with a right-button press on the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The program in the terminal asked for mouse events: the press goes to it.
    Report,
    OpenMenu,
    /// Copy the selection, then clear it.
    CopyAndClear,
    Paste,
}

/// `reporting` is `mouse::reporting(mode, shift)`: a mouse mode is on and Shift is not held.
/// Shift therefore opens the menu (or copies) even in a full-screen program, as it starts a local
/// selection there.
pub fn decide(mode: RightClick, has_selection: bool, reporting: bool) -> Decision {
    if reporting {
        return Decision::Report;
    }
    match (mode, has_selection) {
        (RightClick::Menu, _) => Decision::OpenMenu,
        (RightClick::Copy, true) => Decision::CopyAndClear,
        (RightClick::Copy, false) => Decision::Paste,
    }
}

/// A request from a terminal view to open its menu at a window position.
#[derive(Clone, Debug)]
pub struct MenuRequest {
    pub at: Point<Pixels>,
    /// The selected text (never empty), when there is a selection.
    pub selection: Option<String>,
    /// A web link: the selection when it is one, else the one under the cursor.
    pub url: Option<String>,
    /// A local file path (with optional `:line[:col]`) under the cursor or selection, when `url`
    /// is `None` and the pane is a plain local shell.
    pub file_link: Option<FileLink>,
    /// Prompt line of the finished command block under the right-click, if any.
    pub block_prompt_line: Option<nekoterm_core::shell_integration::marks::LineId>,
    /// Whether the finished command block under the right-click exited with a non-zero status.
    pub block_failed: bool,
}

/// What the menu is built from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MenuState {
    pub selection: Option<String>,
    pub url: Option<String>,
    pub file_link: Option<FileLink>,
    /// The pane is an SSH shell (so "Open files" has a host to open).
    pub ssh: bool,
    /// Why "Port forwards..." cannot be used in this pane, shown after its name.
    pub no_forwards: Option<&'static str>,
    /// A Mosh session: what needs a byte stream is disabled.
    pub mosh: bool,
    /// "Open tmux session as tabs" applies: a local or SSH terminal that is not already tmux.
    pub tmux_entry: bool,
    /// A plain split of this pane opens another session to the same host (`tab_label::split_target`):
    /// the entries say so.
    pub same_host: bool,
    /// A plain split of this local pane opens its own shell-list shell, container or discovered
    /// host again (`tab_label::splits_to_same_target`): the word the entries say ("shell",
    /// "container", "host").
    pub same_target: Option<&'static str>,
    /// How many panes the tab has.
    pub panes: usize,
    /// The tab shows one pane zoomed.
    pub zoomed: bool,
    /// The pane is currently floating above the tiled layout.
    pub floating: bool,
    /// Right-clicked inside a finished command block (offers Select/Copy command output).
    pub has_block: bool,
    /// Right-clicked inside a failed finished command block (offers "Explain failed command with AI").
    pub block_failed: bool,
    /// Asciinema `.cast` recording is active in this pane.
    pub recording: bool,
    /// Observe mode (read-only pane lock) is active on this pane.
    pub observe: bool,
    /// This pane is opted out of broadcast typing.
    pub broadcast_opt_out: bool,
    /// In-band file transfer is on (setting) and this pane has a session that can do it: the
    /// Session submenu offers Send file and Receive file.
    pub inband: bool,
    /// The chords shown next to the pane entries (the user's own bindings).
    pub keys: PaneKeys,
}

/// The shortcut text for the entries that close or zoom a pane; `None` when unbound.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaneKeys {
    pub copy: Option<String>,
    pub paste: Option<String>,
    pub zoom: Option<String>,
    pub float_pane: Option<String>,
    pub close_pane: Option<String>,
    pub close_tab: Option<String>,
    pub find: Option<String>,
    pub search_all_tabs: Option<String>,
    pub copy_mode: Option<String>,
    pub quick_select: Option<String>,
    pub swap_pane_next: Option<String>,
    pub swap_pane_prev: Option<String>,
    pub last_output: Option<String>,
    pub previous_prompt: Option<String>,
    pub next_prompt: Option<String>,
    pub observe: Option<String>,
}

impl PaneKeys {
    /// Collect live shortcut labels from `keymap` (and terminal clipboard chords).
    pub fn from_keymap(keymap: &crate::actions::Keymap) -> Self {
        use crate::actions::Action;
        Self {
            copy: Some(COPY_SHORTCUT.to_string()),
            paste: Some(PASTE_SHORTCUT.to_string()),
            zoom: keymap.label(&Action::ToggleZoom),
            float_pane: keymap.label(&Action::ToggleFloatPane),
            close_pane: keymap.label(&Action::ClosePane),
            close_tab: keymap.label(&Action::CloseTab),
            find: keymap.label(&Action::FindInTerminal),
            search_all_tabs: keymap.label(&Action::SearchAllTabs),
            copy_mode: keymap.label(&Action::CopyMode),
            quick_select: keymap.label(&Action::QuickSelect),
            swap_pane_next: keymap.label(&Action::SwapPaneNext),
            swap_pane_prev: keymap.label(&Action::SwapPanePrev),
            last_output: keymap.label(&Action::CopyLastOutput),
            previous_prompt: keymap.label(&Action::PreviousPrompt),
            next_prompt: keymap.label(&Action::NextPrompt),
            observe: keymap.label(&Action::ToggleObserveMode),
        }
    }
}

/// What a menu entry does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    Copy,
    Paste,
    SelectAll,
    Find,
    SearchAllTabs,
    CopyMode,
    QuickSelect,
    SwapPaneNext,
    SwapPanePrev,
    CopyOneLine,
    OpenLink,
    OpenFile,
    SearchWeb,
    ExplainSelection,
    ExplainCommandError,
    SplitRight,
    SplitDown,
    ZoomPane,
    FloatPane,
    DetachPane,
    ClosePane,
    OpenFiles,
    OpenFilesPane,
    PortForwards,
    OpenTmuxSession,
    CopyLastOutput,
    SelectCommandOutput,
    CopyCommandOutput,
    PreviousPrompt,
    NextPrompt,
    ToggleAsciinemaRecord,
    ExportAsciinema,
    ClearScrollback,
    SaveOutputText,
    ToggleObserve,
    ToggleBroadcastOptOut,
    /// Broadcast typing to the tab's panes, or to all tabs (on / off).
    ToggleBroadcastTab,
    ToggleBroadcastAll,
    /// A split with a local shell, from a remote pane.
    SplitRightLocal,
    SplitDownLocal,
    /// In-band file transfer (XMODEM / YMODEM / ZMODEM) over the terminal.
    SendFile,
    ReceiveFile,
    /// An entry that opens one of the menu's submenus.
    Submenu(Sub),
}

/// The submenus of the terminal menu: the rarely used entries, grouped by meaning, so the menu
/// itself stays short (the UI guard allows 12 rows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sub {
    /// Zoom, float, watch only, broadcast and local splits: what a pane can be.
    Pane,
    /// Command output, prompt jumps, saving and recording.
    Output,
    /// Port forwards, tmux and in-band file transfer: what the session offers.
    Session,
}

impl Sub {
    pub const ALL: [Sub; 3] = [Sub::Pane, Sub::Output, Sub::Session];

    pub const fn id(self) -> &'static str {
        match self {
            Sub::Pane => "sub_pane",
            Sub::Output => "sub_output",
            Sub::Session => "sub_session",
        }
    }

    /// The label of the entry that opens it ("..." : it opens a list).
    pub const fn label(self) -> &'static str {
        match self {
            Sub::Pane => "Pane...",
            Sub::Output => "Output...",
            Sub::Session => "Session...",
        }
    }
}

const IDS: &[(&str, Cmd)] = &[
    ("copy", Cmd::Copy),
    ("paste", Cmd::Paste),
    ("select_all", Cmd::SelectAll),
    ("find", Cmd::Find),
    ("search_all_tabs", Cmd::SearchAllTabs),
    ("copy_mode", Cmd::CopyMode),
    ("quick_select", Cmd::QuickSelect),
    ("swap_pane_next", Cmd::SwapPaneNext),
    ("swap_pane_prev", Cmd::SwapPanePrev),
    ("copy_one_line", Cmd::CopyOneLine),
    ("open_link", Cmd::OpenLink),
    ("open_file", Cmd::OpenFile),
    ("search_web", Cmd::SearchWeb),
    ("explain_selection", Cmd::ExplainSelection),
    ("explain_command_error", Cmd::ExplainCommandError),
    ("split_right", Cmd::SplitRight),
    ("split_down", Cmd::SplitDown),
    ("zoom_pane", Cmd::ZoomPane),
    ("float_pane", Cmd::FloatPane),
    ("detach_pane", Cmd::DetachPane),
    ("close_pane", Cmd::ClosePane),
    ("open_files", Cmd::OpenFiles),
    ("open_files_pane", Cmd::OpenFilesPane),
    ("port_forwards", Cmd::PortForwards),
    ("open_tmux_session", Cmd::OpenTmuxSession),
    ("copy_last_output", Cmd::CopyLastOutput),
    ("select_command_output", Cmd::SelectCommandOutput),
    ("copy_command_output", Cmd::CopyCommandOutput),
    ("previous_prompt", Cmd::PreviousPrompt),
    ("next_prompt", Cmd::NextPrompt),
    ("toggle_asciinema_record", Cmd::ToggleAsciinemaRecord),
    ("export_asciinema", Cmd::ExportAsciinema),
    ("clear_scrollback", Cmd::ClearScrollback),
    ("save_output_text", Cmd::SaveOutputText),
    ("toggle_observe", Cmd::ToggleObserve),
    ("toggle_broadcast_opt_out", Cmd::ToggleBroadcastOptOut),
    ("toggle_broadcast_tab", Cmd::ToggleBroadcastTab),
    ("toggle_broadcast_all", Cmd::ToggleBroadcastAll),
    ("split_right_local", Cmd::SplitRightLocal),
    ("split_down_local", Cmd::SplitDownLocal),
    ("send_file", Cmd::SendFile),
    ("receive_file", Cmd::ReceiveFile),
    ("sub_pane", Cmd::Submenu(Sub::Pane)),
    ("sub_output", Cmd::Submenu(Sub::Output)),
    ("sub_session", Cmd::Submenu(Sub::Session)),
];

pub fn cmd_of(id: &str) -> Option<Cmd> {
    IDS.iter().find(|(i, _)| *i == id).map(|(_, c)| *c)
}

/// The longest selection quoted in the "Search the web" entry.
const LABEL_CHARS: usize = 24;

/// The keys that copy and paste in the terminal, as `(copy, paste)`: Cmd on macOS, Ctrl+Shift
/// elsewhere (plain Ctrl+C and Ctrl+V belong to the program). The one place that names them.
pub const fn clipboard_chords(mac: bool) -> (&'static str, &'static str) {
    if mac {
        ("Cmd+C", "Cmd+V")
    } else {
        ("Ctrl+Shift+C", "Ctrl+Shift+V")
    }
}

const COPY_SHORTCUT: &str = clipboard_chords(cfg!(target_os = "macos")).0;
const PASTE_SHORTCUT: &str = clipboard_chords(cfg!(target_os = "macos")).1;

/// The entries for `state`, top to bottom.
///
/// With a selection: Copy, Paste, Select all, Find in terminal, Copy as one line, Open link (only
/// for a link) and Search the web. Without: Paste, Select all, Find in terminal, Split right, Split
/// down, Zoom pane (several panes only), the three submenus ([`Sub`]: Pane, Output, and Session when it has
/// entries), Open files (SSH panes) and Close pane (Close tab with one pane) last. At most 12
/// rows: the rarely used entries are in the submenus (UI guard `long-menu`). (A link under the
/// cursor with no selection also gets Open link, on top.)
pub fn items(st: &MenuState) -> Vec<MenuItem> {
    let mut v = Vec::new();
    let has_sel = st.selection.is_some();
    if has_sel {
        let mut copy = MenuItem::new("copy", "Copy");
        if let Some(k) = &st.keys.copy {
            copy = copy.shortcut(k.clone());
        }
        v.push(copy);
    } else if st.url.is_some() {
        v.push(MenuItem::new("open_link", "Open link"));
    } else if st.file_link.is_some() {
        v.push(MenuItem::new("open_file", "Open file in editor"));
    }
    let mut paste = MenuItem::new("paste", "Paste");
    if let Some(k) = &st.keys.paste {
        paste = paste.shortcut(k.clone());
    }
    v.push(paste);
    let select_all = MenuItem::new("select_all", "Select all");
    #[cfg(target_os = "macos")]
    let select_all = select_all.shortcut("Cmd+A");
    v.push(select_all);
    let mut find = MenuItem::new("find", "Find in terminal");
    if let Some(k) = &st.keys.find {
        find = find.shortcut(k.clone());
    }
    v.push(find);
    if let Some(sel) = &st.selection {
        v.push(MenuItem::new("copy_one_line", "Copy as one line"));
        if st.url.is_some() {
            v.push(MenuItem::new("open_link", "Open link").separator());
        } else if st.file_link.is_some() {
            v.push(MenuItem::new("open_file", "Open file in editor").separator());
        }
        let mut item = MenuItem::new(
            "search_web",
            format!("Search the web for {}", short_label(sel)),
        );
        item.separator_before = st.url.is_none() && st.file_link.is_none();
        v.push(item);
        v.push(MenuItem::new(
            "explain_selection",
            "Explain selection with AI",
        ));
    } else {
        let same = if st.same_host {
            Some("host")
        } else {
            st.same_target
        };
        let (right, down) = match same {
            Some(what) => (
                format!("Split right (same {what})"),
                format!("Split down (same {what})"),
            ),
            None => ("Split right".to_string(), "Split down".to_string()),
        };
        v.push(MenuItem::new("split_right", right).separator());
        v.push(MenuItem::new("split_down", down));
        // Zoom stays on the top level: it is used often, and so is its key letter in the e2e scripts.
        if st.panes > 1 {
            let label = if st.zoomed {
                "Unzoom pane"
            } else {
                "Zoom pane"
            };
            let mut z = MenuItem::new("zoom_pane", label);
            if let Some(k) = &st.keys.zoom {
                z = z.shortcut(k.clone());
            }
            v.push(z);
        }
        for (i, sub) in Sub::ALL.into_iter().enumerate() {
            if sub_items(sub, st).is_empty() {
                continue;
            }
            let mut m = MenuItem::new(sub.id(), sub.label());
            if i == 0 {
                m = m.separator();
            }
            v.push(m);
        }
        if st.ssh {
            v.push(MenuItem::new("open_files", OPEN_FILES_LABEL));
        }
        let (label, key) = if st.panes > 1 {
            ("Close pane", st.keys.close_pane.as_ref())
        } else {
            // One pane: Close pane closes the tab, so its key (else Close tab's) is the one to show.
            (
                "Close tab",
                st.keys.close_pane.as_ref().or(st.keys.close_tab.as_ref()),
            )
        };
        let mut c = MenuItem::new("close_pane", label).separator();
        if let Some(k) = key {
            c = c.shortcut(k.clone());
        }
        v.push(c);
    }
    v
}

/// The one name of the action that shows the Files side panel for the tab's host (the palette
/// title adds "for this host").
pub const OPEN_FILES_LABEL: &str = "Open files";

/// Whether the splits with a local shell are rows of their own: when a plain split opens another
/// session to the host, or the same local target again (`tab_label::splits_to_same_host` /
/// `splits_to_same_target`), not a plain local shell. The terminal menu and the tab bar's Split menu
/// both ask this.
pub fn local_split_rows_shown(same_host: bool, same_target: bool) -> bool {
    same_host || same_target
}

/// The entries of one submenu of the terminal menu. Empty for a menu with a selection (it has no
/// submenus) and for a [`Sub`] that has nothing to offer in this state.
pub fn sub_items(sub: Sub, st: &MenuState) -> Vec<MenuItem> {
    let mut v = Vec::new();
    if st.selection.is_some() {
        return v;
    }
    match sub {
        Sub::Pane => {
            if st.panes > 1 {
                v.push(MenuItem::new("detach_pane", "Detach pane to new tab"));
                let mut sn = MenuItem::new("swap_pane_next", "Swap pane with next");
                if let Some(k) = &st.keys.swap_pane_next {
                    sn = sn.shortcut(k.clone());
                }
                v.push(sn);
                let mut sp = MenuItem::new("swap_pane_prev", "Swap pane with previous");
                if let Some(k) = &st.keys.swap_pane_prev {
                    sp = sp.shortcut(k.clone());
                }
                v.push(sp);
            }
            let float_label = if st.floating {
                DOCK_PANE_LABEL
            } else {
                FLOAT_PANE_LABEL
            };
            let mut fl = MenuItem::new("float_pane", float_label);
            if let Some(k) = &st.keys.float_pane {
                fl = fl.shortcut(k.clone());
            }
            v.push(fl);
            // A plain split of a remote pane opens another session to the host, and one of a local
            // pane its own shell again: the way to a plain local shell is here.
            if local_split_rows_shown(st.same_host, st.same_target.is_some()) {
                v.push(
                    MenuItem::new("split_right_local", "Split right with local shell").separator(),
                );
                v.push(MenuItem::new(
                    "split_down_local",
                    "Split down with local shell",
                ));
            }
            let mut obs =
                MenuItem::new("toggle_observe", crate::watch_only::menu_label(st.observe))
                    .separator();
            if let Some(k) = &st.keys.observe {
                obs = obs.shortcut(k.clone());
            }
            v.push(obs);
            v.push(MenuItem::new("toggle_broadcast_tab", BROADCAST_TAB_LABEL));
            v.push(MenuItem::new("toggle_broadcast_all", BROADCAST_ALL_LABEL));
            let bcast_label = if st.broadcast_opt_out {
                "Include in broadcast"
            } else {
                "Exclude from broadcast"
            };
            v.push(MenuItem::new("toggle_broadcast_opt_out", bcast_label));
        }
        Sub::Output => {
            if st.has_block {
                v.push(MenuItem::new(
                    "select_command_output",
                    "Select command output",
                ));
                v.push(MenuItem::new("copy_command_output", "Copy command output"));
                if st.block_failed {
                    v.push(MenuItem::new(
                        "explain_command_error",
                        "Explain failed command with AI",
                    ));
                }
            }
            let mut copy_mode = MenuItem::new("copy_mode", "Copy mode");
            if st.has_block {
                copy_mode = copy_mode.separator();
            }
            if let Some(k) = &st.keys.copy_mode {
                copy_mode = copy_mode.shortcut(k.clone());
            }
            v.push(copy_mode);
            let mut quick_select = MenuItem::new("quick_select", "Quick select");
            if let Some(k) = &st.keys.quick_select {
                quick_select = quick_select.shortcut(k.clone());
            }
            v.push(quick_select);
            let mut search_all = MenuItem::new("search_all_tabs", "Search all tabs...");
            if let Some(k) = &st.keys.search_all_tabs {
                search_all = search_all.shortcut(k.clone());
            }
            v.push(search_all);
            // The shell-integration commands: they say so when the shell sends no prompt marks.
            for (idx, (id, label, key)) in [
                (
                    "copy_last_output",
                    COPY_LAST_OUTPUT_LABEL,
                    &st.keys.last_output,
                ),
                (
                    "previous_prompt",
                    "Scroll to the previous prompt",
                    &st.keys.previous_prompt,
                ),
                (
                    "next_prompt",
                    "Scroll to the next prompt",
                    &st.keys.next_prompt,
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let mut item = MenuItem::new(id, label);
                if idx == 0 {
                    item = item.separator();
                }
                if let Some(k) = key {
                    item = item.shortcut(k.clone());
                }
                v.push(item);
            }
            v.push(MenuItem::new("save_output_text", "Save output as text...").separator());
            v.push(MenuItem::new("clear_scrollback", "Clear scrollback"));
        }
        Sub::Session => {
            if st.ssh {
                v.push(match st.no_forwards {
                    Some(why) => {
                        MenuItem::new("port_forwards", format!("Port forwards ({why})")).disabled()
                    }
                    None => MenuItem::new("port_forwards", "Port forwards..."),
                });
                v.push(MenuItem::new("open_files_pane", "Open files as a pane"));
            }
            if st.tmux_entry {
                v.push(if st.mosh {
                    MenuItem::new(
                        "open_tmux_session",
                        "Open tmux session as tabs (not in a Mosh session)",
                    )
                    .disabled()
                } else {
                    MenuItem::new("open_tmux_session", "Open tmux session as tabs")
                });
            }
            if st.inband {
                let send = if st.mosh {
                    MenuItem::new("send_file", "Send file (not in a Mosh session)").disabled()
                } else {
                    MenuItem::new("send_file", "Send file...")
                };
                v.push(send.separator());
                v.push(if st.mosh {
                    MenuItem::new("receive_file", "Receive file (not in a Mosh session)").disabled()
                } else {
                    MenuItem::new("receive_file", "Receive file...")
                });
            }
            let rec_label = if st.recording {
                "Stop recording (.cast)"
            } else {
                "Record terminal (.cast)"
            };
            let mut rec = MenuItem::new("toggle_asciinema_record", rec_label);
            if !v.is_empty() {
                rec = rec.separator();
            }
            v.push(rec);
            v.push(MenuItem::new(
                "export_asciinema",
                "Export recording (.cast)...",
            ));
        }
    }
    v
}

/// The two names of the float toggle: the pane header, the terminal menu and the palette (which
/// says both) use them.
pub const FLOAT_PANE_LABEL: &str = "Float pane";
pub const DOCK_PANE_LABEL: &str = "Dock pane";

/// The pane header's buttons are the short words: a header in a narrow pane has no room for more
/// (a longer "Float pane" pushed the Close button into the next pane in a three-pane tab). Their
/// tooltips say the full names above, with the key.
pub const FLOAT_BUTTON_LABEL: &str = "Float";
pub const DOCK_BUTTON_LABEL: &str = "Dock";

/// The words of the broadcast entries (menus, the palette adds "(on / off)").
pub const BROADCAST_TAB_LABEL: &str = "Broadcast typing to this tab's panes";
pub const BROADCAST_ALL_LABEL: &str = "Broadcast typing to all tabs";
/// The one wording of "copy the output of the last command" (menu and palette).
pub const COPY_LAST_OUTPUT_LABEL: &str = "Copy the output of the last command";

/// Did the tab change under an open menu in a way that changes what Zoom pane / Close pane mean
/// (the tab went from several panes to one, or the other way, or its zoom was switched)? The
/// choice is then dropped: it was made for a different menu.
pub fn pane_entries_stale(st: &MenuState, panes_now: usize, zoomed_now: bool) -> bool {
    (st.panes > 1) != (panes_now > 1) || st.zoomed != zoomed_now
}

/// The selection as it reads in a menu label: one line, short, quoted.
fn short_label(sel: &str) -> String {
    // Control characters become spaces; bidi controls, zero-width and other invisible format
    // characters are dropped (they could reorder or hide what the label shows).
    let one: String = one_line(sel)
        .chars()
        .filter(|c| !crate::ui::display::is_hidden_format_char(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut shown: String = one.chars().take(LABEL_CHARS).collect();
    if one.chars().count() > LABEL_CHARS {
        shown.push('\u{2026}');
    }
    format!("\"{shown}\"")
}

/// The text with every line break (and the spaces around it) replaced by one space: a command
/// that wrapped over several lines, or a list, pasted into one line.
pub fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

/// Must the open menu close without an answer? The window lost focus, its pane is no longer the
/// active one (closed, another tab or pane), or a palette or dialog opened over it.
pub fn menu_is_stale(
    window_active: bool,
    pane_is_active: bool,
    palette_open: bool,
    modal_open: bool,
) -> bool {
    !window_active || !pane_is_active || palette_open || modal_open
}

// ---------------------------------------------------------------- links and web search

/// Longest link that is recognised or opened.
const URL_MAX: usize = 2048;

/// Longest text sent to a search engine; more is cut (the confirmation shows what is sent).
pub const SEARCH_MAX_CHARS: usize = 200;

/// The search engine's address, up to the encoded query.
pub const SEARCH_BASE: &str = "https://duckduckgo.com/?q=";

/// A web link as it will be opened: the parsed address and its host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// `Url::as_str()` of the parsed address: what opens, exactly (a backslash is a slash, a
    /// non-ASCII character is percent-encoded, an upper-case host is lower-case).
    pub href: String,
    /// The host as the address means it: letters, digits, dots (an internationalised name in its
    /// `xn--` form), or an IP address.
    pub host: String,
}

/// `s` as a web link: `http` or `https`, parsed by the `url` crate, with a host and no user name
/// or password (`https://good.example@evil.example/` is refused: the part before `@` is a
/// disguise more often than a login), no spaces, control or invisible characters, and an address
/// that stays within [`URL_MAX`] characters after parsing. Only the parsed form is ever used.
pub fn parse_link(s: &str) -> Option<Link> {
    let s = s.trim();
    if s.is_empty() || s.chars().count() > URL_MAX {
        return None;
    }
    if s.chars().any(|c| {
        c.is_whitespace() || c.is_control() || crate::ui::display::is_hidden_format_char(c)
    }) {
        return None;
    }
    // The parser forgives extra slashes (`https:///x` becomes `https://x/`); what is shown and
    // opened must be what was written, so an empty authority is refused here.
    if let Some((_, rest)) = s.split_once("://")
        && rest.starts_with(['/', '\\'])
    {
        return None;
    }
    let u = url::Url::parse(s).ok()?;
    if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() || u.password().is_some()
    {
        return None;
    }
    let host = u.host_str().filter(|h| !h.is_empty())?.to_string();
    let href = u.as_str().to_string();
    (href.chars().count() <= URL_MAX).then_some(Link { href, host })
}

/// The address [`parse_link`] makes of `s`.
pub fn as_http_url(s: &str) -> Option<String> {
    parse_link(s).map(|l| l.href)
}

/// Maximum number of soft-wrapped rows joined when resolving a single link.
pub(crate) const MAX_WRAP_ROWS: usize = 32;

/// A local file path (with optional 1-based line and column) parsed from terminal output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileLink {
    pub path: String,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

/// What a hovered or clicked terminal link points to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    Url(Link),
    File(FileLink),
}

/// Maximum raw token length considered for [`parse_file_link`].
const FILE_LINK_MAX: usize = 1024;

fn parse_pos_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok().filter(|&n| n > 0)
}

fn has_windows_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

/// Split optional `:line[:col]` or `(line[,col])` location suffix off `s`, preserving a leading
/// Windows drive letter (`C:\...`).
fn split_file_location(s: &str) -> (&str, Option<u32>, Option<u32>) {
    // Form 1: `path(line,col)` or `path(line)` (MSVC / C# / TypeScript diagnostics).
    if let Some(without_close) = s.strip_suffix(')')
        && let Some(open) = without_close.rfind('(')
    {
        let inner = &without_close[open + 1..];
        let head = &without_close[..open];
        if !head.is_empty() {
            if let Some((l_str, c_str)) = inner.split_once(',') {
                if let (Some(l), Some(c)) = (parse_pos_u32(l_str), parse_pos_u32(c_str)) {
                    return (head, Some(l), Some(c));
                }
            } else if let Some(l) = parse_pos_u32(inner) {
                return (head, Some(l), None);
            }
        }
    }
    // Form 2: `path:line:col` or `path:line` (rustc / gcc / grep / Python / Node).
    let min_colon = if has_windows_drive_prefix(s) { 2 } else { 0 };
    if let Some(last_colon) = s.rfind(':')
        && last_colon > min_colon
        && let Some(n_last) = parse_pos_u32(&s[last_colon + 1..])
    {
        let before_last = &s[..last_colon];
        if let Some(prev_colon) = before_last.rfind(':')
            && prev_colon > min_colon
            && let Some(n_prev) = parse_pos_u32(&before_last[prev_colon + 1..])
        {
            return (&before_last[..prev_colon], Some(n_prev), Some(n_last));
        }
        return (before_last, Some(n_last), None);
    }
    (s, None, None)
}

fn file_extension_part(segment: &str) -> Option<&str> {
    let dot = segment.rfind('.')?;
    if dot == 0 || dot + 1 >= segment.len() {
        return None;
    }
    let ext = &segment[dot + 1..];
    if (1..=12).contains(&ext.len())
        && ext.as_bytes()[0].is_ascii_alphabetic()
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        Some(ext)
    } else {
        None
    }
}

fn is_domain_tld_like(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "com"
            | "org"
            | "net"
            | "edu"
            | "gov"
            | "mil"
            | "int"
            | "local"
            | "localhost"
            | "arpa"
            | "dev"
            | "io"
            | "app"
            | "ai"
            | "internal"
            | "svc"
            | "cloud"
            | "co"
            | "me"
            | "uk"
            | "de"
            | "jp"
            | "lan"
            | "home"
    )
}

fn has_double_or_mixed_slash(s: &str) -> bool {
    s.as_bytes()
        .windows(2)
        .any(|w| matches!(w[0], b'/' | b'\\') && matches!(w[1], b'/' | b'\\'))
}

fn has_ascii_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Pure, zero-I/O parser for clickable local file paths (`src/foo.rs:42:10`, `./foo.rs:10`,
/// `~/foo.rs:5`, `/abs/path.rs:12:3`, `C:\dir\foo.rs:42:10`, `foo.rs(42,10)`, `src/foo.rs`).
///
/// Rejects URLs (`://`), UNC / network shares (`\\`, `//`, `/\`, `\/`), `~otheruser/...`,
/// control/NUL/bidi characters, timestamps (`12:34:56`), `host:port` (`localhost:8080`,
/// `example.com:443`, `api.dev:3000`, `db.internal:5432`), and English slash words (`and/or`).
pub fn parse_file_link(token: &str) -> Option<FileLink> {
    let trimmed = trim_file_token(token);
    if trimmed.is_empty() || trimmed.chars().count() > FILE_LINK_MAX {
        return None;
    }
    if trimmed.chars().any(|c| {
        c.is_whitespace() || c.is_control() || crate::ui::display::is_hidden_format_char(c)
    }) {
        return None;
    }
    if trimmed.contains("://") || has_double_or_mixed_slash(trimmed) {
        return None;
    }

    let (path, line, col) = split_file_location(trimmed);
    if path.is_empty() || path == "." || path == ".." || path.ends_with(['/', '\\']) {
        return None;
    }
    if let Some(after_tilde) = path.strip_prefix('~') {
        let rest = after_tilde
            .strip_prefix('/')
            .or_else(|| after_tilde.strip_prefix('\\'))?;
        if rest.is_empty() || rest.starts_with(['/', '\\']) || has_ascii_drive_prefix(rest) {
            return None;
        }
    }

    let has_sep = path.contains('/') || path.contains('\\');
    let last_seg = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if last_seg.is_empty() || last_seg == "." || last_seg == ".." {
        return None;
    }
    let ext = file_extension_part(last_seg);

    let accepted = if has_windows_drive_prefix(path)
        || path.starts_with("./")
        || path.starts_with("../")
        || path.starts_with("~/")
        || path.starts_with(".\\")
        || path.starts_with("..\\")
        || path.starts_with("~\\")
    {
        true
    } else if let Some(rest) = path.strip_prefix('/') {
        // Absolute POSIX path: require a location, a file extension, or >= 2 segments (`/etc/hosts`).
        !rest.is_empty() && (line.is_some() || ext.is_some() || rest.contains('/'))
    } else if has_sep {
        // Relative multi-segment path: require `:line` or a file extension so `and/or` is rejected.
        line.is_some() || ext.is_some()
    } else {
        // Bare filename without directory separator: require both a location and a non-TLD extension
        // so `localhost:8080`, `12:34:56`, and `example.com:443` are rejected.
        line.is_some() && ext.is_some_and(|e| !is_domain_tld_like(e))
    };

    accepted.then(|| FileLink {
        path: path.to_string(),
        line,
        col,
    })
}

/// Trim surrounding quotes/brackets/trailing punctuation from a terminal token while preserving
/// balanced `(line,col)` suffixes.
fn trim_file_token(w: &str) -> &str {
    let mut w = w
        .trim()
        .trim_start_matches(['(', '[', '{', '"', '\'', '`', '<']);
    while let Some(last) = w.chars().last() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '`' | '>' => true,
            ')' => w.matches(')').count() > w.matches('(').count(),
            ']' => w.matches(']').count() > w.matches('[').count(),
            '}' => w.matches('}').count() > w.matches('{').count(),
            _ => false,
        };
        if !strip {
            break;
        }
        w = &w[..w.len() - last.len_utf8()];
    }
    w
}

/// A resolved link under a terminal cell, together with the viewport/grid spans it covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLink {
    pub target: LinkTarget,
    /// `(row_index, start_col..=end_col)` in the row slice passed to [`link_at`].
    pub spans: Vec<(usize, RangeInclusive<usize>)>,
}

#[cfg(test)]
impl ResolvedLink {
    pub fn as_url(&self) -> Option<&Link> {
        match &self.target {
            LinkTarget::Url(link) => Some(link),
            LinkTarget::File(_) => None,
        }
    }

    pub fn as_file(&self) -> Option<&FileLink> {
        match &self.target {
            LinkTarget::File(file) => Some(file),
            LinkTarget::Url(_) => None,
        }
    }
}

/// One row of terminal cells for [`link_at`].
pub trait LinkRowSource {
    fn cols(&self) -> usize;
    fn wrapped(&self) -> bool;
    /// Character at `col`, or `'\0'` for a wide-character trailing spacer cell.
    fn cell_char(&self, col: usize) -> char;
    /// OSC 8 hyperlink URI attached to `col`, if any.
    fn cell_hyperlink(&self, col: usize) -> Option<&str>;
}

fn is_link_stop(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | '\0')
}

fn is_link_edge(c: char) -> bool {
    c != '\0' && is_link_stop(c)
}

/// Resolve an OSC 8 hyperlink or (possibly soft-wrapped) plain HTTP(S) URL at `(target_row, target_col)`.
#[cfg(test)]
pub fn link_at<R: LinkRowSource>(
    rows: &[R],
    target_row: usize,
    target_col: usize,
) -> Option<ResolvedLink> {
    link_at_with_files(rows, target_row, target_col, false)
}

/// Resolve an OSC 8 hyperlink, plain HTTP(S) URL, or (when `allow_files` is true) a local
/// `file[:line[:col]]` path at `(target_row, target_col)`. URLs and OSC 8 always take precedence.
pub fn link_at_with_files<R: LinkRowSource>(
    rows: &[R],
    target_row: usize,
    target_col: usize,
    allow_files: bool,
) -> Option<ResolvedLink> {
    let row = rows.get(target_row)?;
    if target_col >= row.cols() {
        return None;
    }

    if let Some(uri) = row.cell_hyperlink(target_col) {
        let link = parse_link(uri)?;
        let mut start_r = target_row;
        let mut start_c = target_col;
        loop {
            while start_c > 0 && rows[start_r].cell_hyperlink(start_c - 1) == Some(uri) {
                start_c -= 1;
            }
            if start_c == 0
                && start_r > 0
                && target_row - start_r < MAX_WRAP_ROWS
                && rows[start_r - 1].wrapped()
            {
                let prev_cols = rows[start_r - 1].cols();
                if prev_cols > 0 && rows[start_r - 1].cell_hyperlink(prev_cols - 1) == Some(uri) {
                    start_r -= 1;
                    start_c = prev_cols - 1;
                    continue;
                }
            }
            break;
        }

        let mut end_r = target_row;
        let mut end_c = target_col;
        loop {
            let cols = rows[end_r].cols();
            while end_c + 1 < cols && rows[end_r].cell_hyperlink(end_c + 1) == Some(uri) {
                end_c += 1;
            }
            if end_c + 1 == cols
                && rows[end_r].wrapped()
                && end_r + 1 < rows.len()
                && end_r - start_r < MAX_WRAP_ROWS
                && rows[end_r + 1].cols() > 0
                && rows[end_r + 1].cell_hyperlink(0) == Some(uri)
            {
                end_r += 1;
                end_c = 0;
                continue;
            }
            break;
        }

        let mut spans = Vec::with_capacity(end_r - start_r + 1);
        for (r_idx, r) in rows.iter().enumerate().take(end_r + 1).skip(start_r) {
            let cols = r.cols();
            if cols == 0 {
                continue;
            }
            let s = if r_idx == start_r { start_c } else { 0 };
            let e = if r_idx == end_r { end_c } else { cols - 1 };
            if s <= e {
                spans.push((r_idx, s..=e));
            }
        }
        return (!spans.is_empty()).then_some(ResolvedLink {
            target: LinkTarget::Url(link),
            spans,
        });
    }

    // Plain URL (possibly spanning soft-wrapped rows).
    let mut start_row = target_row;
    while start_row > 0 && target_row - start_row < MAX_WRAP_ROWS && rows[start_row - 1].wrapped() {
        start_row -= 1;
    }
    let mut end_row = target_row;
    while end_row + 1 < rows.len() && end_row - start_row < MAX_WRAP_ROWS && rows[end_row].wrapped()
    {
        end_row += 1;
    }

    let mut flat: Vec<(usize, usize, char)> = Vec::new();
    let mut target_idx = None;
    for (r_idx, r) in rows.iter().enumerate().take(end_row + 1).skip(start_row) {
        for c_idx in 0..r.cols() {
            if r_idx == target_row && c_idx == target_col {
                target_idx = Some(flat.len());
            }
            flat.push((r_idx, c_idx, r.cell_char(c_idx)));
        }
    }
    let target_idx = target_idx?;
    if is_link_edge(flat[target_idx].2) {
        return None;
    }

    let mut a = target_idx;
    while a > 0 && !is_link_edge(flat[a - 1].2) {
        a -= 1;
    }
    let mut b = target_idx;
    while b + 1 < flat.len() && !is_link_edge(flat[b + 1].2) {
        b += 1;
    }

    let raw: String = flat[a..=b]
        .iter()
        .map(|(_, _, ch)| *ch)
        .filter(|c| *c != '\0')
        .collect();

    let (trimmed, target) = {
        let url_trimmed = trim_link(&raw);
        if let Some(link) = (!url_trimmed.is_empty())
            .then(|| parse_link(url_trimmed))
            .flatten()
        {
            (url_trimmed, LinkTarget::Url(link))
        } else if allow_files {
            let file_trimmed = trim_file_token(&raw);
            let file = (!file_trimmed.is_empty())
                .then(|| parse_file_link(file_trimmed))
                .flatten()?;
            (file_trimmed, LinkTarget::File(file))
        } else {
            return None;
        }
    };

    let front_bytes = trimmed.as_ptr() as usize - raw.as_ptr() as usize;
    let front_chars = raw[..front_bytes].chars().count();
    let keep_chars = trimmed.chars().count();

    let mut trimmed_a = a;
    let mut skipped = 0;
    while trimmed_a <= b && (skipped < front_chars || flat[trimmed_a].2 == '\0') {
        if flat[trimmed_a].2 != '\0' {
            skipped += 1;
        }
        trimmed_a += 1;
    }

    let mut trimmed_b = trimmed_a;
    let mut kept = 0;
    while trimmed_b <= b {
        if flat[trimmed_b].2 != '\0' {
            if kept == keep_chars {
                break;
            }
            kept += 1;
        }
        trimmed_b += 1;
    }
    if kept != keep_chars || trimmed_b == 0 {
        return None;
    }
    trimmed_b -= 1;

    if target_idx < trimmed_a || target_idx > trimmed_b {
        return None;
    }

    let mut spans: Vec<(usize, RangeInclusive<usize>)> = Vec::new();
    for &(r_idx, c_idx, _) in &flat[trimmed_a..=trimmed_b] {
        match spans.last_mut() {
            Some((last_r, range)) if *last_r == r_idx && *range.end() + 1 == c_idx => {
                *range = *range.start()..=c_idx;
            }
            _ => spans.push((r_idx, c_idx..=c_idx)),
        }
    }
    (!spans.is_empty()).then_some(ResolvedLink { target, spans })
}

/// The link under column `col` of a row of text (one char per cell), if the word there is one.
/// A word is what lies between white space and the quote and bracket characters that never end
/// up inside a link; sentence punctuation and a closing bracket at the end are not part of it.
#[cfg(test)]
pub fn url_in_row(row: &[char], col: usize) -> Option<String> {
    struct SliceRow<'a>(&'a [char]);
    impl LinkRowSource for SliceRow<'_> {
        fn cols(&self) -> usize {
            self.0.len()
        }
        fn wrapped(&self) -> bool {
            false
        }
        fn cell_char(&self, col: usize) -> char {
            self.0[col]
        }
        fn cell_hyperlink(&self, _col: usize) -> Option<&str> {
            None
        }
    }
    link_at(&[SliceRow(row)], 0, col).and_then(|r| r.as_url().map(|l| l.href.clone()))
}

/// A link as it is usually written inside a sentence: no opening bracket in front, no sentence
/// punctuation or unbalanced closing bracket behind.
fn trim_link(w: &str) -> &str {
    let mut w = w.trim_start_matches(['(', '[', '{']);
    while let Some(last) = w.chars().last() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => w.matches(')').count() > w.matches('(').count(),
            ']' => w.matches(']').count() > w.matches('[').count(),
            '}' => w.matches('}').count() > w.matches('{').count(),
            _ => false,
        };
        if !strip {
            break;
        }
        w = &w[..w.len() - last.len_utf8()];
    }
    w
}

/// The address a web search for `text` opens, or None when there is nothing to search for.
/// White space collapses to one space, the text is cut at [`SEARCH_MAX_CHARS`] characters, control
/// and invisible characters are dropped, and everything but letters, digits and `-_.~` is
/// percent-encoded (a space as `%20`), so the text cannot add a parameter or change the address.
pub fn search_url(text: &str) -> Option<String> {
    let cleaned: String = text
        .chars()
        .filter(|c| !crate::ui::display::is_hidden_format_char(*c))
        .map(|c| {
            if c.is_whitespace() || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned: String = cleaned.chars().take(SEARCH_MAX_CHARS).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return None;
    }
    let mut url = String::from(SEARCH_BASE);
    for b in cleaned.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                url.push(b as char)
            }
            _ => url.push_str(&format!("%{b:02X}")),
        }
    }
    Some(url)
}

/// The text a search for `text` really sends (what the confirmation shows next to the address).
pub fn search_text(text: &str) -> String {
    let url = search_url(text).unwrap_or_default();
    let q = url.strip_prefix(SEARCH_BASE).unwrap_or("");
    let mut bytes = Vec::new();
    let mut it = q.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let h: Vec<u8> = it.by_ref().take(2).collect();
            if let Some(v) = std::str::from_utf8(&h)
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                bytes.push(v);
            }
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(selection: Option<&str>, url: Option<&str>, ssh: bool) -> MenuState {
        MenuState {
            selection: selection.map(str::to_string),
            url: url.map(str::to_string),
            file_link: None,
            ssh,
            no_forwards: None,
            mosh: false,
            tmux_entry: false,
            same_host: false,
            same_target: None,
            panes: 1,
            zoomed: false,
            floating: false,
            has_block: false,
            block_failed: false,
            recording: false,
            observe: false,
            broadcast_opt_out: false,
            inband: false,
            keys: PaneKeys::default(),
        }
    }

    fn ids(st: &MenuState) -> Vec<String> {
        items(st).into_iter().map(|i| i.id).collect()
    }

    #[test]
    fn with_a_selection_the_menu_has_copy_paste_select_all_one_line_and_search() {
        assert_eq!(
            ids(&st(Some("ls -l"), None, false)),
            [
                "copy",
                "paste",
                "select_all",
                "find",
                "copy_one_line",
                "search_web",
                "explain_selection"
            ]
        );
        // The pane actions are for the menu with no selection only.
        assert_eq!(
            ids(&st(Some("ls -l"), None, true)),
            [
                "copy",
                "paste",
                "select_all",
                "find",
                "copy_one_line",
                "search_web",
                "explain_selection"
            ]
        );
    }

    #[test]
    fn a_pane_that_splits_to_the_same_host_says_so() {
        let mut s = st(None, None, true);
        assert_eq!(
            entry(&s, "split_right").map(|i| i.label),
            Some("Split right".into())
        );
        s.same_host = true;
        assert_eq!(
            entry(&s, "split_right").map(|i| i.label),
            Some("Split right (same host)".into())
        );
        assert_eq!(
            entry(&s, "split_down").map(|i| i.label),
            Some("Split down (same host)".into())
        );
    }

    #[test]
    fn a_local_pane_that_splits_to_its_own_target_says_what_it_opens() {
        let mut s = st(None, None, false);
        s.same_target = Some("container");
        assert_eq!(
            entry(&s, "split_right").map(|i| i.label),
            Some("Split right (same container)".into())
        );
        assert_eq!(
            entry(&s, "split_down").map(|i| i.label),
            Some("Split down (same container)".into())
        );
    }

    #[test]
    fn open_tmux_session_shows_only_where_it_applies() {
        let off = st(None, None, false);
        assert!(!all_ids(&off).contains(&"open_tmux_session".to_string()));
        let on = MenuState {
            tmux_entry: true,
            ..off
        };
        // It lives in the Session submenu, which the top level opens.
        assert!(ids(&on).contains(&"sub_session".to_string()));
        let sub: Vec<String> = sub_items(Sub::Session, &on)
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(
            sub,
            [
                "open_tmux_session",
                "toggle_asciinema_record",
                "export_asciinema"
            ]
        );
        // Not with a selection: that menu is for text.
        let sel = MenuState {
            tmux_entry: true,
            ..st(Some("x"), None, false)
        };
        assert!(!all_ids(&sel).contains(&"open_tmux_session".to_string()));
    }

    #[test]
    fn open_link_shows_only_for_a_link() {
        let sel = st(
            Some("https://example.com/a"),
            Some("https://example.com/a"),
            false,
        );
        assert!(ids(&sel).contains(&"open_link".to_string()));
        assert!(!ids(&st(Some("plain words"), None, false)).contains(&"open_link".to_string()));
        // Under the cursor with nothing selected: first in the menu.
        let under = st(None, Some("https://example.com"), false);
        assert_eq!(ids(&under)[0], "open_link");
        assert!(!ids(&st(None, None, false)).contains(&"open_link".to_string()));
    }

    #[test]
    fn without_a_selection_it_has_paste_select_all_and_the_pane_actions() {
        // A local pane: the three entries, the split pair, the submenus that have something, Close.
        assert_eq!(
            ids(&st(None, None, false)),
            [
                "paste",
                "select_all",
                "find",
                "split_right",
                "split_down",
                "sub_pane",
                "sub_output",
                "sub_session",
                "close_pane"
            ]
        );
        // An SSH pane adds Open files and the Session submenu (port forwards, files pane).
        assert_eq!(
            ids(&st(None, None, true)),
            [
                "paste",
                "select_all",
                "find",
                "split_right",
                "split_down",
                "sub_pane",
                "sub_output",
                "sub_session",
                "open_files",
                "close_pane"
            ]
        );
        let sub = |s: Sub, st: &MenuState| -> Vec<String> {
            sub_items(s, st).into_iter().map(|i| i.id).collect()
        };
        assert_eq!(
            sub(Sub::Pane, &st(None, None, false)),
            [
                "float_pane",
                "toggle_observe",
                "toggle_broadcast_tab",
                "toggle_broadcast_all",
                "toggle_broadcast_opt_out"
            ]
        );
        assert_eq!(
            sub(Sub::Output, &st(None, None, false)),
            [
                "copy_mode",
                "quick_select",
                "search_all_tabs",
                "copy_last_output",
                "previous_prompt",
                "next_prompt",
                "save_output_text",
                "clear_scrollback"
            ]
        );
        assert_eq!(
            sub(Sub::Session, &st(None, None, true)),
            [
                "port_forwards",
                "open_files_pane",
                "toggle_asciinema_record",
                "export_asciinema"
            ]
        );
        let mut with_block = st(None, None, false);
        with_block.has_block = true;
        with_block.block_failed = true;
        with_block.recording = true;
        assert!(all_ids(&with_block).contains(&"select_command_output".to_string()));
        assert!(all_ids(&with_block).contains(&"copy_command_output".to_string()));
        assert!(all_ids(&with_block).contains(&"explain_command_error".to_string()));
        assert_eq!(
            entry(&with_block, "toggle_asciinema_record").map(|i| i.label),
            Some("Stop recording (.cast)".into())
        );
    }

    #[test]
    fn the_session_submenu_offers_file_transfer_only_while_it_is_on_and_a_remote_pane_gets_a_local_split()
     {
        let mut s = st(None, None, false);
        assert!(
            !sub_items(Sub::Session, &s)
                .iter()
                .any(|i| i.id == "send_file")
        );
        s.inband = true;
        let v: Vec<String> = sub_items(Sub::Session, &s)
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(
            v,
            [
                "send_file",
                "receive_file",
                "toggle_asciinema_record",
                "export_asciinema"
            ]
        );
        assert_eq!(
            entry(&s, "send_file").map(|i| i.label),
            Some("Send file...".into())
        );
        assert_eq!(
            entry(&s, "receive_file").map(|i| i.label),
            Some("Receive file...".into())
        );
        assert!(
            entry(&s, "split_right_local").is_none(),
            "a plain local pane splits to a local shell"
        );
        s.same_host = true;
        assert_eq!(
            entry(&s, "split_right_local").map(|i| i.label),
            Some("Split right with local shell".into())
        );
        assert_eq!(
            entry(&s, "split_down_local").map(|i| i.label),
            Some("Split down with local shell".into())
        );
    }

    #[test]
    fn broadcast_typing_is_in_the_pane_submenu_and_no_menu_is_over_the_cap() {
        let s = st(None, None, false);
        assert_eq!(
            entry(&s, "toggle_broadcast_tab").map(|i| i.label),
            Some("Broadcast typing to this tab's panes".into())
        );
        assert_eq!(
            entry(&s, "toggle_broadcast_all").map(|i| i.label),
            Some("Broadcast typing to all tabs".into())
        );
        let mut all = st(None, Some("https://a.b"), true);
        all.tmux_entry = true;
        all.same_host = true;
        all.panes = 3;
        all.has_block = true;
        all.block_failed = true;
        all.inband = true;
        all.same_target = Some("host");
        assert!(items(&all).len() <= 12, "{}", items(&all).len());
        for sub in Sub::ALL {
            assert!(sub_items(sub, &all).len() <= 12, "{sub:?}");
        }
    }

    #[test]
    fn port_forwards_is_offered_only_on_running_ssh_panes_without_selection() {
        assert!(all_ids(&st(None, None, true)).contains(&"port_forwards".to_string()));
        assert!(!all_ids(&st(None, None, false)).contains(&"port_forwards".to_string()));
        assert!(!ids(&st(Some("ls"), None, true)).contains(&"port_forwards".to_string()));
        let item = entry(&st(None, None, true), "port_forwards").expect("port_forwards");
        assert_eq!(item.label, "Port forwards...");
    }

    fn multi(panes: usize, zoomed: bool) -> MenuState {
        MenuState {
            panes,
            zoomed,
            keys: PaneKeys {
                zoom: Some("Ctrl+Shift+Z".into()),
                close_pane: Some("Ctrl+Shift+W".into()),
                close_tab: None,
                find: Some("Ctrl+Shift+F".into()),
                ..PaneKeys::default()
            },
            ..st(None, None, false)
        }
    }

    /// The top-level entries and then those of every submenu.
    fn all_ids(st: &MenuState) -> Vec<String> {
        let mut v = ids(st);
        for sub in Sub::ALL {
            v.extend(sub_items(sub, st).into_iter().map(|i| i.id));
        }
        v
    }

    fn entry(st: &MenuState, id: &str) -> Option<MenuItem> {
        let mut all = items(st);
        for sub in Sub::ALL {
            all.extend(sub_items(sub, st));
        }
        all.into_iter().find(|i| i.id == id)
    }

    #[test]
    fn zoom_is_offered_only_with_several_panes_and_toggles_its_label() {
        assert!(entry(&multi(1, false), "zoom_pane").is_none());
        let z = entry(&multi(2, false), "zoom_pane").expect("zoom");
        assert_eq!(z.label, "Zoom pane");
        assert_eq!(z.shortcut.as_deref(), Some("Ctrl+Shift+Z"));
        let u = entry(&multi(3, true), "zoom_pane").expect("unzoom");
        assert_eq!(u.label, "Unzoom pane");
    }

    #[test]
    fn float_is_offered_and_toggles_between_float_and_dock() {
        let mut s = multi(1, false);
        s.keys.float_pane = Some("Ctrl+Alt+F".into());
        let f = entry(&s, "float_pane").expect("float");
        assert_eq!(f.label, "Float pane");
        assert_eq!(f.shortcut.as_deref(), Some("Ctrl+Alt+F"));
        s.floating = true;
        let d = entry(&s, "float_pane").expect("dock");
        assert_eq!(d.label, "Dock pane");
    }

    #[test]
    fn close_is_the_pane_with_several_panes_and_the_tab_with_one() {
        let one = entry(&multi(1, false), "close_pane").expect("close");
        assert_eq!(one.label, "Close tab");
        assert_eq!(one.shortcut.as_deref(), Some("Ctrl+Shift+W"));
        let many = entry(&multi(2, false), "close_pane").expect("close");
        assert_eq!(many.label, "Close pane");
        assert_eq!(many.shortcut.as_deref(), Some("Ctrl+Shift+W"));
        // Close pane unbound, Close tab bound: the one-pane entry shows Close tab's key.
        let mut s = multi(1, false);
        s.keys.close_pane = None;
        s.keys.close_tab = Some("Ctrl+Alt+W".into());
        let one = entry(&s, "close_pane").expect("close");
        assert_eq!(one.shortcut.as_deref(), Some("Ctrl+Alt+W"));
        // Last in the menu, whatever else is there.
        let mut s = multi(2, false);
        s.ssh = true;
        assert_eq!(ids(&s).last().map(String::as_str), Some("close_pane"));
        assert!(all_ids(&s).contains(&"zoom_pane".to_string()));
        assert!(all_ids(&s).contains(&"detach_pane".to_string()));
        assert!(!all_ids(&multi(1, false)).contains(&"detach_pane".to_string()));
    }

    #[test]
    fn a_choice_is_dropped_when_the_pane_count_or_zoom_changed_under_the_menu() {
        let open = multi(2, false);
        assert!(!pane_entries_stale(&open, 2, false));
        // The other pane exited: Close pane would now close the tab.
        assert!(pane_entries_stale(&open, 1, false));
        // Zoom was switched by a key or the chip.
        assert!(pane_entries_stale(&open, 2, true));
        // A third pane closing leaves the wording true.
        assert!(!pane_entries_stale(&multi(3, false), 2, false));
        // A second pane appeared: the menu said Close tab.
        assert!(pane_entries_stale(&multi(1, false), 2, false));
    }

    #[test]
    fn unbound_pane_actions_show_no_shortcut() {
        let mut s = multi(2, false);
        s.keys = PaneKeys::default();
        assert_eq!(entry(&s, "zoom_pane").expect("zoom").shortcut, None);
        assert_eq!(entry(&s, "close_pane").expect("close").shortcut, None);
    }

    #[test]
    fn a_selection_menu_has_no_pane_actions() {
        let mut s = multi(2, false);
        s.selection = Some("x".into());
        let v = all_ids(&s);
        assert!(!v.contains(&"zoom_pane".to_string()) && !v.contains(&"close_pane".to_string()));
    }

    #[test]
    fn nothing_without_a_selection_copies_or_searches() {
        let v = all_ids(&st(None, None, true));
        for gone in ["copy", "copy_one_line", "search_web"] {
            assert!(!v.contains(&gone.to_string()), "{gone}");
        }
    }

    #[test]
    fn every_entry_has_a_command_and_ids_are_unique() {
        let all = [
            st(Some("x"), Some("https://a.b"), true),
            st(None, Some("https://a.b"), true),
            st(None, None, false),
            MenuState {
                tmux_entry: true,
                ..st(None, None, false)
            },
            MenuState {
                panes: 2,
                has_block: true,
                block_failed: true,
                ..st(None, None, false)
            },
            MenuState {
                file_link: Some(FileLink {
                    path: "src/main.rs".into(),
                    line: Some(10),
                    col: None,
                }),
                ..st(None, None, false)
            },
            MenuState {
                inband: true,
                same_host: true,
                tmux_entry: true,
                ..st(None, None, true)
            },
        ];
        let mut seen = std::collections::BTreeSet::new();
        for s in &all {
            let mut v = items(s);
            for sub in Sub::ALL {
                v.extend(sub_items(sub, s));
            }
            let mut local = std::collections::BTreeSet::new();
            for i in &v {
                assert!(cmd_of(&i.id).is_some(), "{}", i.id);
                assert!(local.insert(i.id.clone()), "{} twice", i.id);
                seen.insert(i.id.clone());
            }
        }
        for (id, _) in IDS {
            assert!(seen.contains(*id), "{id} is never offered");
        }
        assert_eq!(cmd_of("nonsense"), None);
    }

    #[test]
    fn the_search_entry_names_a_short_one_line_version_of_the_selection() {
        let s = st(
            Some("first\nsecond line that is long enough to be cut"),
            None,
            false,
        );
        let label = entry(&s, "search_web").expect("search_web").label;
        assert_eq!(
            label,
            "Search the web for \"first second line that i\u{2026}\""
        );
        let s = st(Some("a\u{1b}[31mb"), None, false);
        let label = entry(&s, "search_web").expect("search_web").label;
        assert!(!label.chars().any(|c| c.is_control()), "{label:?}");
    }

    #[test]
    fn right_click_goes_to_a_program_that_uses_the_mouse_unless_shift_is_held() {
        // `reporting` is `mouse::reporting(mode, shift)`.
        use crate::mouse::reporting;
        use alacritty_terminal::term::TermMode;
        let mouse = TermMode::MOUSE_REPORT_CLICK;
        for m in [RightClick::Menu, RightClick::Copy] {
            for sel in [false, true] {
                assert_eq!(decide(m, sel, reporting(mouse, false)), Decision::Report);
            }
        }
        assert_eq!(
            decide(RightClick::Menu, true, reporting(mouse, true)),
            Decision::OpenMenu
        );
        assert_eq!(
            decide(RightClick::Copy, true, reporting(mouse, true)),
            Decision::CopyAndClear
        );
        // No mouse mode: Shift changes nothing.
        assert_eq!(
            decide(RightClick::Menu, false, reporting(TermMode::empty(), false)),
            Decision::OpenMenu
        );
    }

    #[test]
    fn copy_mode_copies_a_selection_and_pastes_without_one() {
        assert_eq!(
            decide(RightClick::Copy, true, false),
            Decision::CopyAndClear
        );
        assert_eq!(decide(RightClick::Copy, false, false), Decision::Paste);
        assert_eq!(decide(RightClick::Menu, true, false), Decision::OpenMenu);
        assert_eq!(decide(RightClick::Menu, false, false), Decision::OpenMenu);
    }

    #[test]
    fn the_setting_defaults_to_the_menu_and_ignores_unknown_values() {
        let mut s = AppSettings::default();
        assert_eq!(chosen(&s), RightClick::Menu);
        s.extra.insert(KEY.into(), "copy".into());
        assert_eq!(chosen(&s), RightClick::Copy);
        s.extra.insert(KEY.into(), "something-newer".into());
        assert_eq!(chosen(&s), RightClick::Menu);
        s.extra.insert(KEY.into(), 5.into());
        assert_eq!(chosen(&s), RightClick::Menu);
        for m in [RightClick::Menu, RightClick::Copy] {
            assert_eq!(parse(serialize(m)), m);
        }
    }

    #[test]
    fn the_setting_choices_match_the_registry() {
        use nekoterm_store::settings_registry::{Kind, find};
        let info = find(KEY).expect("registered");
        let Kind::Choice(choices) = &info.kind else {
            panic!("a choice")
        };
        let words: Vec<&str> = choices.iter().map(|c| c.value).collect();
        assert_eq!(words, ["menu", "copy"]);
        for w in words {
            assert_eq!(serialize(parse(w)), w);
        }
    }

    #[test]
    fn lines_join_into_one() {
        assert_eq!(one_line("a\nb\nc"), "a b c");
        assert_eq!(
            one_line("  git commit \\\n    -m msg  \r\n"),
            "git commit \\ -m msg"
        );
        assert_eq!(one_line("a\n\n\nb\n"), "a b");
        assert_eq!(one_line("single"), "single");
        assert_eq!(one_line(""), "");
        assert_eq!(one_line("\n\n"), "");
    }

    #[test]
    fn the_search_address_is_encoded_and_cannot_add_a_parameter() {
        assert_eq!(
            search_url("rust borrow checker").as_deref(),
            Some("https://duckduckgo.com/?q=rust%20borrow%20checker")
        );
        let u = search_url("a&b=c#d?e/f").expect("url");
        assert_eq!(u, "https://duckduckgo.com/?q=a%26b%3Dc%23d%3Fe%2Ff");
        assert_eq!(u.matches('?').count(), 1);
        assert_eq!(u.matches('&').count(), 0);
        assert_eq!(u.matches('#').count(), 0);
        // Non-ASCII goes out as UTF-8 bytes.
        assert_eq!(
            search_url("caf\u{e9}").as_deref(),
            Some("https://duckduckgo.com/?q=caf%C3%A9")
        );
    }

    #[test]
    fn the_search_collapses_white_space_drops_control_text_and_is_bounded() {
        assert_eq!(
            search_url("  a \n\t b\r\nc ").as_deref(),
            Some("https://duckduckgo.com/?q=a%20b%20c")
        );
        assert_eq!(
            search_url("a\u{1b}[31mb\u{202e}c").as_deref(),
            Some("https://duckduckgo.com/?q=a%20%5B31mbc")
        );
        assert_eq!(search_url(""), None);
        assert_eq!(search_url(" \n\t "), None);
        assert_eq!(search_url("\u{200b}\u{202e}"), None);
        let long = "x".repeat(5000);
        let u = search_url(&long).expect("url");
        assert_eq!(u.len(), SEARCH_BASE.len() + SEARCH_MAX_CHARS);
    }

    #[test]
    fn the_search_text_is_what_the_address_carries() {
        assert_eq!(search_text("a &  b\nc"), "a & b c");
        assert_eq!(search_text("caf\u{e9}"), "caf\u{e9}");
        assert_eq!(search_text("   "), "");
    }

    fn row(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn a_link_is_found_under_any_cell_of_it() {
        let r = row("see https://example.com/path?q=1 now");
        for col in 4..=31 {
            assert_eq!(
                url_in_row(&r, col).as_deref(),
                Some("https://example.com/path?q=1"),
                "col {col}"
            );
        }
        assert_eq!(url_in_row(&r, 0), None);
        assert_eq!(url_in_row(&r, 3), None, "the space before it");
        assert_eq!(url_in_row(&r, 32), None, "the space after it");
        assert_eq!(url_in_row(&r, 99), None, "past the row");
    }

    #[test]
    fn sentence_punctuation_and_brackets_are_not_part_of_the_link() {
        let at = |s: &str| url_in_row(&row(s), 8);
        assert_eq!(
            at("go to: https://a.example/x."),
            Some("https://a.example/x".into())
        );
        assert_eq!(
            at("(see https://a.example/x)"),
            Some("https://a.example/x".into())
        );
        assert_eq!(
            at("<https://a.example/x>"),
            Some("https://a.example/x".into())
        );
        assert_eq!(
            at("\"https://a.example/x\","),
            Some("https://a.example/x".into())
        );
        assert_eq!(
            at("  https://en.example/wiki/Rust_(language)"),
            Some("https://en.example/wiki/Rust_(language)".into())
        );
    }

    #[test]
    fn only_http_and_https_with_a_host_are_links() {
        for s in [
            "ftp://example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ssh://host",
            "http://",
            "https:///path",
            "example.com",
            "https://exa mple.com",
            "https://a.example/\u{1b}[31m",
            "https://a.example/\u{202e}x",
            "",
        ] {
            assert_eq!(as_http_url(s), None, "{s:?}");
        }
        // What opens is the parsed address, not the text.
        assert_eq!(
            as_http_url(" HTTP://Example.com "),
            Some("http://example.com/".into())
        );
        assert_eq!(
            as_http_url("https://example.com:8080/x"),
            Some("https://example.com:8080/x".into())
        );
        let long = format!("https://a.example/{}", "x".repeat(URL_MAX));
        assert_eq!(as_http_url(&long), None);
        assert_eq!(url_in_row(&row("ftp://example.com"), 3), None);
    }

    #[test]
    fn a_link_with_a_user_name_or_password_is_refused() {
        for s in [
            "https://good.example@evil.example/",
            "https://good.example:443@evil.example/",
            "https://user:pass@example.com/",
            "https://good.example%40evil.example@evil.example/",
        ] {
            assert_eq!(parse_link(s), None, "{s}");
        }
        // The same text in a row of the grid is no link either.
        assert_eq!(
            url_in_row(&row("x https://good.example@evil.example/ y"), 6),
            None
        );
    }

    #[test]
    fn a_backslash_is_read_the_way_the_parser_reads_it() {
        // `\` ends the host like `/` does: the host is evil.example, and the part after it is a
        // path; there is no userinfo to hide behind. The parsed address is what opens.
        let l = parse_link(r"http://evil.example\@good.example/").expect("a link");
        assert_eq!(l.host, "evil.example");
        assert_eq!(l.href, "http://evil.example/@good.example/");
    }

    #[test]
    fn the_host_is_shown_in_ascii_and_the_address_is_what_opens() {
        let l = parse_link("https://B\u{fc}cher.example/Path?q=\u{e9}").expect("a link");
        assert_eq!(l.host, "xn--bcher-kva.example");
        assert_eq!(l.href, "https://xn--bcher-kva.example/Path?q=%C3%A9");
        let l = parse_link("HTTPS://Example.COM:443/a/../b").expect("a link");
        assert_eq!(
            (l.host.as_str(), l.href.as_str()),
            ("example.com", "https://example.com/b")
        );
        let l = parse_link("http://[::1]:8080/").expect("a link");
        assert_eq!(l.host, "[::1]");
        assert_eq!(
            as_http_url("https://a.example/x").as_deref(),
            Some("https://a.example/x")
        );
    }

    #[test]
    fn the_full_address_is_always_within_the_cap_the_dialog_shows() {
        // A link whose parsed form would be longer than the cap is refused, not cut.
        let tail = "\u{e9}".repeat(URL_MAX / 3);
        assert_eq!(parse_link(&format!("https://a.example/{tail}")), None);
        let ok = format!("https://a.example/{}", "x".repeat(100));
        let l = parse_link(&ok).expect("a link");
        assert!(l.href.chars().count() <= URL_MAX);
        // A search address is shown whole by the dialog; its length is bounded by the text cap.
        let u = search_url(&"\u{10348}".repeat(500)).expect("url");
        assert!(u.len() <= SEARCH_BASE.len() + SEARCH_MAX_CHARS * 12);
    }

    #[test]
    fn the_menu_label_drops_bidi_and_invisible_characters() {
        let s = st(Some("pay\u{202e}drowssap\u{200b}x\u{2066}y"), None, false);
        let label = entry(&s, "search_web").expect("search_web").label;
        assert_eq!(label, "Search the web for \"paydrowssapxy\"");
        for c in label.chars() {
            assert!(!crate::ui::display::is_hidden_format_char(c), "{c:?}");
        }
    }

    #[test]
    fn the_open_menu_closes_when_what_it_was_for_goes_away() {
        // (window active, pane active, palette open, dialog open)
        assert!(!menu_is_stale(true, true, false, false));
        assert!(
            menu_is_stale(false, true, false, false),
            "window lost focus"
        );
        assert!(
            menu_is_stale(true, false, false, false),
            "pane closed or not active"
        );
        assert!(menu_is_stale(true, true, true, false), "palette opened");
        assert!(menu_is_stale(true, true, false, true), "dialog opened");
    }
    #[test]
    fn the_second_half_of_a_wide_character_is_inside_a_word() {
        // `\0` marks that cell; it is skipped in the link and never ends the word. The address
        // that opens is the parsed one (the character is percent-encoded).
        let want = "https://a.example/%E3%81%82b";
        let r = row("https://a.example/\u{3042}\0b end");
        assert_eq!(url_in_row(&r, 2).as_deref(), Some(want));
        assert_eq!(url_in_row(&r, 19).as_deref(), Some(want));
    }

    #[test]
    fn copy_and_paste_menu_items_use_keys_from_state() {
        let mut s = st(Some("hello"), None, false);
        s.keys = PaneKeys {
            copy: Some("Alt+C".into()),
            paste: Some("Alt+V".into()),
            ..PaneKeys::default()
        };
        assert_eq!(
            entry(&s, "copy").expect("copy").shortcut.as_deref(),
            Some("Alt+C")
        );
        assert_eq!(
            entry(&s, "paste").expect("paste").shortcut.as_deref(),
            Some("Alt+V")
        );

        s.keys = PaneKeys::default();
        assert_eq!(entry(&s, "copy").expect("copy").shortcut, None);
        assert_eq!(entry(&s, "paste").expect("paste").shortcut, None);

        let km = crate::actions::Keymap::from_overrides(&std::collections::BTreeMap::new());
        let from_km = PaneKeys::from_keymap(&km);
        assert_eq!(from_km.copy.as_deref(), Some(COPY_SHORTCUT));
        assert_eq!(from_km.paste.as_deref(), Some(PASTE_SHORTCUT));
    }

    struct MockRow {
        chars: Vec<char>,
        links: Vec<Option<String>>,
        wrapped: bool,
    }

    impl MockRow {
        fn plain(s: &str, wrapped: bool) -> Self {
            let chars: Vec<char> = s.chars().collect();
            let links = vec![None; chars.len()];
            Self {
                chars,
                links,
                wrapped,
            }
        }

        fn osc8(s: &str, range: RangeInclusive<usize>, uri: &str, wrapped: bool) -> Self {
            let chars: Vec<char> = s.chars().collect();
            let mut links = vec![None; chars.len()];
            for i in range {
                if let Some(slot) = links.get_mut(i) {
                    *slot = Some(uri.to_string());
                }
            }
            Self {
                chars,
                links,
                wrapped,
            }
        }
    }

    impl LinkRowSource for MockRow {
        fn cols(&self) -> usize {
            self.chars.len()
        }
        fn wrapped(&self) -> bool {
            self.wrapped
        }
        fn cell_char(&self, col: usize) -> char {
            self.chars[col]
        }
        fn cell_hyperlink(&self, col: usize) -> Option<&str> {
            self.links[col].as_deref()
        }
    }

    #[test]
    fn wrapped_plain_url_is_reconstructed_across_soft_wrapped_rows() {
        let rows = [
            MockRow::plain("see (https://example.", true),
            MockRow::plain("com/path/to/page?a=1", true),
            MockRow::plain("&b=2). next", false),
        ];
        // Hovering on the second row reconstructs the full URL and covers all 3 rows.
        let resolved = link_at(&rows, 1, 5).expect("wrapped link");
        assert_eq!(
            resolved.as_url().expect("url").href,
            "https://example.com/path/to/page?a=1&b=2"
        );
        assert_eq!(resolved.spans, vec![(0, 5..=20), (1, 0..=19), (2, 0..=3)]);
        // Hovering the surrounding opening paren or trailing `).` is not part of the link.
        assert_eq!(link_at(&rows, 0, 4), None);
        assert_eq!(link_at(&rows, 2, 4), None);
        assert_eq!(link_at(&rows, 2, 5), None);
    }

    #[test]
    fn hard_newline_does_not_join_plain_urls_across_rows() {
        let rows = [
            MockRow::plain("https://example.", false),
            MockRow::plain("com/path", false),
        ];
        assert_eq!(link_at(&rows, 1, 2), None);
        // `https://example.` trims the trailing dot and parses `example`.
        let first = link_at(&rows, 0, 2).expect("first row url");
        assert_eq!(first.as_url().expect("url").href, "https://example/");
        assert_eq!(first.spans, vec![(0, 0..=14)]);
    }

    #[test]
    fn osc8_hyperlink_resolves_across_wrapped_rows_and_rejects_unsafe_schemes() {
        let rows = [
            MockRow::osc8("open click ", 5..=10, "https://example.com/docs", true),
            MockRow::osc8("here please", 0..=3, "https://example.com/docs", false),
        ];
        let resolved = link_at(&rows, 1, 2).expect("osc8 link");
        assert_eq!(
            resolved.as_url().expect("url").href,
            "https://example.com/docs"
        );
        assert_eq!(resolved.spans, vec![(0, 5..=10), (1, 0..=3)]);
        assert_eq!(link_at(&rows, 0, 0), None);
        assert_eq!(link_at(&rows, 1, 5), None);

        // Unsafe schemes and control characters are rejected even inside OSC 8.
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://good.example@evil.example/",
            "https://example.com/\x1b[31m",
        ] {
            let bad_rows = [MockRow::osc8("click", 0..=4, bad, false)];
            assert_eq!(link_at(&bad_rows, 0, 1), None, "{bad:?}");
        }
    }

    #[test]
    fn observe_and_broadcast_opt_out_menu_entries_reflect_pane_state() {
        let mut s = st(None, None, false);
        assert_eq!(
            entry(&s, "toggle_observe").map(|i| i.label),
            Some(crate::watch_only::menu_label(false).into())
        );
        assert_eq!(
            entry(&s, "toggle_broadcast_opt_out").map(|i| i.label),
            Some("Exclude from broadcast".into())
        );
        assert_eq!(cmd_of("toggle_observe"), Some(Cmd::ToggleObserve));
        assert_eq!(
            cmd_of("toggle_broadcast_opt_out"),
            Some(Cmd::ToggleBroadcastOptOut)
        );

        s.observe = true;
        s.broadcast_opt_out = true;
        assert_eq!(
            entry(&s, "toggle_observe").map(|i| i.label),
            Some(crate::watch_only::menu_label(true).into())
        );
        assert_eq!(
            entry(&s, "toggle_broadcast_opt_out").map(|i| i.label),
            Some("Include in broadcast".into())
        );
    }

    #[test]
    fn parse_file_link_recognizes_paths_and_rejects_false_positives() {
        let fl = |p: &str, l: Option<u32>, c: Option<u32>| {
            Some(FileLink {
                path: p.into(),
                line: l,
                col: c,
            })
        };
        assert_eq!(
            parse_file_link("src/foo.rs:42:10"),
            fl("src/foo.rs", Some(42), Some(10))
        );
        assert_eq!(
            parse_file_link("src/foo.rs:42:10:"),
            fl("src/foo.rs", Some(42), Some(10))
        );
        assert_eq!(
            parse_file_link("./foo.rs:10"),
            fl("./foo.rs", Some(10), None)
        );
        assert_eq!(parse_file_link("~/foo.rs:5"), fl("~/foo.rs", Some(5), None));
        assert_eq!(
            parse_file_link("/abs/path.rs:12:3"),
            fl("/abs/path.rs", Some(12), Some(3))
        );
        assert_eq!(
            parse_file_link(r"C:\dir\foo.rs:42:10"),
            fl(r"C:\dir\foo.rs", Some(42), Some(10))
        );
        assert_eq!(
            parse_file_link("foo.rs(42,10)"),
            fl("foo.rs", Some(42), Some(10))
        );
        assert_eq!(parse_file_link("foo.rs(42)"), fl("foo.rs", Some(42), None));
        assert_eq!(
            parse_file_link("src/view.rs"),
            fl("src/view.rs", None, None)
        );
        assert_eq!(parse_file_link("/etc/hosts"), fl("/etc/hosts", None, None));

        // Rejected false positives & hostile inputs.
        for bad in [
            "",
            "https://example.com/foo.rs:10",
            "http://localhost:8080/a.rs",
            r"\\server\share\foo.rs:1",
            "//server/share/foo.rs:1",
            r"/\attacker.com\share\foo.rs:1",
            r"\/attacker.com\share\foo.rs:1",
            r"~/\\attacker.com\share\foo.rs:1",
            "~//etc/passwd:1",
            "~otheruser/foo.rs:1",
            r"~/C:\Windows\win.ini:1",
            "12:34:56",
            "localhost:8080",
            "example.com:443",
            "api.dev:3000",
            "db.internal:5432",
            "app.svc:8080",
            "127.0.0.1:8080",
            "and/or",
            "foo.rs",
            "src/foo.rs\0:1",
            "src/foo\x1b.rs:1",
            "src/foo\u{202E}.rs:1",
        ] {
            assert_eq!(parse_file_link(bad), None, "must reject {bad:?}");
        }
    }

    #[test]
    fn link_at_with_files_prefers_urls_and_respects_allow_files_flag() {
        let rows = [MockRow::plain(" --> src/view.rs:42:10 here", false)];
        assert_eq!(link_at(&rows, 0, 8), None);
        let res = link_at_with_files(&rows, 0, 8, true).expect("file link");
        assert_eq!(
            res.as_file(),
            Some(&FileLink {
                path: "src/view.rs".into(),
                line: Some(42),
                col: Some(10),
            })
        );
        assert_eq!(res.spans, vec![(0, 5..=21)]);

        // URL still wins over file parsing when both flags are on.
        let url_rows = [MockRow::plain(
            "see https://example.com/foo.rs:10 ok",
            false,
        )];
        let url_res = link_at_with_files(&url_rows, 0, 12, true).expect("url");
        assert!(url_res.as_url().is_some());
    }

    #[test]
    fn open_file_menu_item_shares_url_slot_and_stays_under_row_cap() {
        let mut s = st(None, None, true);
        s.file_link = Some(FileLink {
            path: "src/main.rs".into(),
            line: Some(12),
            col: Some(4),
        });
        let its = items(&s);
        assert_eq!(its[0].id, "open_file");
        assert_eq!(its[0].label, "Open file in editor");
        assert!(its.len() <= 12, "menu has {} rows", its.len());
        assert_eq!(cmd_of("open_file"), Some(Cmd::OpenFile));

        // URL takes precedence over file_link so both never appear simultaneously.
        s.url = Some("https://example.com".into());
        let both = items(&s);
        assert_eq!(both[0].id, "open_link");
        assert!(both.iter().all(|i| i.id != "open_file"));
    }
}
