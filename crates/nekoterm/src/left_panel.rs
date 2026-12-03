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
    pub const SBS_SPLIT: &str = "ui.files_split_side_by_side";
    pub const ARRANGE: &str = "ui.files_arrange";
    /// The docked remote browser follows the active SSH terminal's folder (a plain bool, off by
    /// default; kept apart from `PanelState` so a settings reload cannot disturb the panel).
    pub const FOLLOW: &str = "ui.files_follow_terminal";
}

/// How Browse = Both lays the two browsers out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Arrange {
    /// Local above remote.
    #[default]
    Stacked,
    /// Local left of remote (needs a panel wide enough for two lists).
    SideBySide,
}

impl Arrange {
    pub fn as_str(self) -> &'static str {
        match self {
            Arrange::Stacked => "stacked",
            Arrange::SideBySide => "side_by_side",
        }
    }

    pub fn parse(s: &str) -> Arrange {
        match s {
            "side_by_side" => Arrange::SideBySide,
            _ => Arrange::Stacked,
        }
    }

    pub fn toggled(self) -> Arrange {
        match self {
            Arrange::Stacked => Arrange::SideBySide,
            Arrange::SideBySide => Arrange::Stacked,
        }
    }
}

/// One of the two browsers of the Files view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Which {
    Local,
    #[default]
    Remote,
}

/// The short notes the panel shows where it gave something up, each with the tooltip that
/// explains it: (note, tooltip). A note shares a line with a switch or a title in a panel that
/// may be 200 px wide, so it is a few words; it still ends in "…" when cut.
pub mod notes {
    /// On the bar that stands for a folded half.
    pub const FOLDED: (&str, &str) = (
        "click to show",
        "Too little room for the bookmarks and the files together: click to show this one (the other folds to a bar).",
    );
    /// After the Browse switch, when side by side is chosen but does not fit.
    pub const STACKED: (&str, &str) = (
        "stacked",
        "Side by side is chosen, but the panel is too narrow for two lists: drag its right edge wider.",
    );
    /// After the Local | Remote switch, when only one list fits.
    pub const ONE_AT_A_TIME: (&str, &str) = (
        "one at a time",
        "Too little room for both lists: one is shown at a time. Use the switch to see the other, or make the window taller.",
    );
    #[cfg(test)]
    pub const ALL: [(&str, &str); 3] = [FOLDED, STACKED, ONE_AT_A_TIME];
    /// The longest note, in characters: about 90 px at 11-12 px text.
    #[cfg(test)]
    pub const MAX_CHARS: usize = 14;
}

/// Sizes of the docked Files view's parts, in logical pixels. The drawing code uses these same
/// numbers, so the plan below is what is on screen.
pub mod metrics {
    /// The Show switch at the top of the panel (the e2e scripts count on 32).
    pub const SHOW_BAR: f32 = 32.0;
    /// The Browse switch.
    pub const BROWSE_BAR: f32 = 26.0;
    /// The one toolbar of the Files view.
    pub const TOOLBAR: f32 = 26.0;
    /// A browser's one-line path (its breadcrumb, or the path field while it is edited).
    pub const CRUMB: f32 = 22.0;
    /// The column header of a list.
    pub const HEADER: f32 = 18.0;
    /// A row of a docked list.
    pub const ROW: f32 = 20.0;
    /// The count line under a list.
    pub const STATUS: f32 = 18.0;
    /// The divider between two halves: a line and a grip, never over a control.
    pub const GRIP: f32 = 6.0;
    /// The one-line bar that stands for a half that does not fit.
    pub const BAR: f32 = 24.0;
    /// Rows a list always shows when it is shown at all.
    pub const MIN_ROWS: f32 = 4.0;
    /// The bookmark half's least height: its search row and two rows.
    pub const BOOKMARKS_MIN: f32 = 96.0;
    /// The least width of one list when the two are side by side.
    pub const MIN_LIST_W: f32 = 170.0;
    /// Minimum horizontal space reserved for the side label in the docked Files toolbar before
    /// showing the optional Compare & Sync icon button directly on the bar (always in `...`).
    pub const MIN_TOOLBAR_LABEL_W: f32 = 48.0;
    const TOOLBAR_STRIPE_AND_PAD: f32 = 3.0 + 6.0 + 4.0;
    const TOOLBAR_BTN_W: f32 = 24.0;
    const TOOLBAR_GAP: f32 = 1.0;
    const TOOLBAR_BASE_BUTTONS: usize = 7;

    /// Total fixed pixel width of the docked Files toolbar chrome (excluding the flexible label).
    pub fn toolbar_fixed_width(show_compare_button: bool) -> f32 {
        let buttons = TOOLBAR_BASE_BUTTONS + usize::from(show_compare_button);
        // Stripe + label + N buttons => N + 1 inter-item gaps.
        TOOLBAR_STRIPE_AND_PAD
            + (buttons as f32) * TOOLBAR_BTN_W
            + ((buttons + 1) as f32) * TOOLBAR_GAP
    }

    /// True when `panel_width` is wide enough to show the Compare & Sync button directly on the
    /// docked Files toolbar while keeping at least [`MIN_TOOLBAR_LABEL_W`] for the label.
    pub fn toolbar_shows_compare(panel_width: f32) -> bool {
        panel_width.is_finite() && panel_width >= toolbar_fixed_width(true) + MIN_TOOLBAR_LABEL_W
    }

    /// The least height of one browser: path, header, four rows and the count line.
    pub fn side_min() -> f32 {
        CRUMB + HEADER + MIN_ROWS * ROW + STATUS
    }

    /// How many whole rows a browser of `height` shows.
    #[cfg(test)]
    pub fn rows_in(height: f32) -> usize {
        let room = height - CRUMB - HEADER - STATUS;
        if room.is_finite() && room > 0.0 {
            (room / ROW).floor() as usize
        } else {
            0
        }
    }
}

/// What one part of the panel gets: nothing, the one-line bar, or a size along its stack.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Part {
    Hidden,
    /// Too little room: a one-line bar names it (a click brings it up instead of the other).
    Bar,
    Shown(f32),
}

impl Part {
    pub fn size(self) -> f32 {
        match self {
            Part::Hidden => 0.0,
            Part::Bar => metrics::BAR,
            Part::Shown(h) => h,
        }
    }

    pub fn is_shown(self) -> bool {
        matches!(self, Part::Shown(_))
    }
}

/// What the plan of the panel is made from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockInput {
    /// The panel below the Show switch.
    pub width: f32,
    pub height: f32,
    pub state: PanelState,
    /// The height the bookmark half needs for everything it has (it never gets more).
    pub bookmarks_content: f32,
    /// In a panel too short for both: show the bookmarks (else the files).
    pub prefer_bookmarks: bool,
    /// The browser the toolbar acts on (shown when only one fits).
    pub active: Which,
    /// What the remote side draws besides its path line, header, list and count line (the row
    /// of open browsers, the transfer strip, a banner of its connection), as last measured: its
    /// least height grows by this, so its list still keeps its rows.
    pub remote_extra: f32,
}

/// Where everything in the panel goes. Bookmarks and Files are stacked (sizes are heights);
/// local and remote are stacked or, side by side, sized by width (both then get `files_body`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockPlan {
    pub bookmarks: Part,
    pub files: Part,
    pub local: Part,
    pub remote: Part,
    pub side_by_side: bool,
    /// Side by side was chosen but the panel is too narrow for two lists: stacked instead.
    pub side_by_side_refused: bool,
    /// The height under the Browse switch and the toolbar.
    pub files_body: f32,
}

/// A size that is a number and not below zero.
fn sane(v: f32) -> f32 {
    if v.is_finite() { v.max(0.0) } else { 0.0 }
}

/// The least height of the remote browser: the usual one plus what it draws besides.
fn remote_min(extra: f32) -> f32 {
    metrics::side_min() + sane(extra)
}

/// The least height the Files view needs to show its browsers (each with its minimum).
fn files_min(side: FilesSide, side_by_side: bool, extra: f32) -> f32 {
    let browsers = match side {
        FilesSide::Local => metrics::side_min(),
        FilesSide::Remote => remote_min(extra),
        FilesSide::Both if side_by_side => remote_min(extra),
        FilesSide::Both => metrics::side_min() + remote_min(extra) + metrics::GRIP,
    };
    metrics::BROWSE_BAR + metrics::TOOLBAR + browsers
}

/// Two halves of `room` (the divider already taken off) at `fraction`, each with its minimum.
fn share(room: f32, fraction: f32, first_min: f32, second_min: f32) -> (f32, f32) {
    let first = (room * clamp_split(f64::from(fraction)))
        .min(room - second_min)
        .max(first_min);
    (first, room - first)
}

/// Is side by side shown for this input?
fn side_by_side_of(i: &DockInput) -> bool {
    let s = i.state;
    s.side == FilesSide::Both
        && s.arrange == Arrange::SideBySide
        && sane(i.width) - metrics::GRIP >= 2.0 * metrics::MIN_LIST_W
}

/// The most the bookmark half may get: what it has to show, and what leaves the Files view its
/// minimum.
fn bookmarks_cap(i: &DockInput, room: f32) -> f32 {
    let need = files_min(i.state.side, side_by_side_of(i), i.remote_extra);
    i.bookmarks_content
        .max(metrics::BOOKMARKS_MIN)
        .min(room - need)
}

/// The split the bookmark divider gives when dragged to `pointer` in a panel body that starts
/// at `top`: the bookmark half follows the pointer between its minimum and its cap, and the
/// fraction saved is exactly the one [`plan`] draws (no dead zone past the content height).
pub fn bookmarks_split_at(pointer: f32, top: f32, i: &DockInput) -> f32 {
    let room = sane(i.height) - metrics::GRIP;
    if room <= 1.0 || !pointer.is_finite() || !top.is_finite() {
        return i.state.split;
    }
    let cap = bookmarks_cap(i, room).max(metrics::BOOKMARKS_MIN);
    let b = (pointer - top).clamp(metrics::BOOKMARKS_MIN, cap);
    unit(b / room)
}

/// The plan of the panel. Rules, in order:
/// * Show = Both: the bookmark half gets its share (at most what it has to show), the Files
///   view the rest. When both cannot keep their minimum, one is shown and the other is a bar.
/// * Browse = Both: the same between local and remote; side by side when chosen and the panel
///   is wide enough for two lists, else stacked (and the refusal is reported).
/// * A list that is shown always has at least [`metrics::MIN_ROWS`] rows (the remote one with
///   room for what it draws besides, `remote_extra`).
pub fn plan(i: &DockInput) -> DockPlan {
    let h = sane(i.height);
    let w = sane(i.width);
    let s = i.state;
    let both_sides = s.side == FilesSide::Both;
    let side_by_side = side_by_side_of(i);
    let refused = both_sides && s.arrange == Arrange::SideBySide && !side_by_side;
    let extra = sane(i.remote_extra);
    let (bookmarks, files) = match s.mode {
        PanelMode::Bookmarks => (Part::Shown(h), Part::Hidden),
        PanelMode::Files => (Part::Hidden, Part::Shown(h)),
        PanelMode::QuickCommands => (Part::Hidden, Part::Hidden),
        PanelMode::Both => {
            let room = h - metrics::GRIP;
            let need = files_min(s.side, side_by_side, extra);
            if room >= metrics::BOOKMARKS_MIN + need {
                let cap = bookmarks_cap(i, room);
                // The bookmark half: its share, between its least height and its cap (the
                // divider saves fractions inside those limits, see `bookmarks_split_at`).
                let b = (room * unit(s.split)).min(cap).max(metrics::BOOKMARKS_MIN);
                (Part::Shown(b), Part::Shown(room - b))
            } else if i.prefer_bookmarks {
                (Part::Shown((h - metrics::BAR).max(0.0)), Part::Bar)
            } else {
                (Part::Bar, Part::Shown((h - metrics::BAR).max(0.0)))
            }
        }
    };
    let mut out = DockPlan {
        bookmarks,
        files,
        local: Part::Hidden,
        remote: Part::Hidden,
        side_by_side,
        side_by_side_refused: refused,
        files_body: 0.0,
    };
    let Part::Shown(fh) = files else {
        return out;
    };
    let body = (fh - metrics::BROWSE_BAR - metrics::TOOLBAR).max(0.0);
    out.files_body = body;
    match s.side {
        FilesSide::Local => out.local = Part::Shown(body),
        FilesSide::Remote => out.remote = Part::Shown(body),
        FilesSide::Both if side_by_side => {
            let (a, b) = share(
                w - metrics::GRIP,
                s.sbs_split,
                metrics::MIN_LIST_W,
                metrics::MIN_LIST_W,
            );
            out.local = Part::Shown(a);
            out.remote = Part::Shown(b);
        }
        FilesSide::Both => {
            let (one, other) = (metrics::side_min(), remote_min(extra));
            let room = body - metrics::GRIP;
            if room >= one + other {
                let (a, b) = share(room, s.files_split, one, other);
                out.local = Part::Shown(a);
                out.remote = Part::Shown(b);
            } else {
                let shown = Part::Shown((body - metrics::BAR).max(0.0));
                match i.active {
                    Which::Local => {
                        out.local = shown;
                        out.remote = Part::Bar;
                    }
                    Which::Remote => {
                        out.local = Part::Bar;
                        out.remote = shown;
                    }
                }
            }
        }
    }
    out
}

/// What the left panel shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PanelMode {
    #[default]
    Bookmarks,
    Files,
    /// Both stacked: the bookmarks above, the files below.
    Both,
    /// Dedicated Quick Commands drawer.
    QuickCommands,
}

impl PanelMode {
    #[cfg(test)]
    pub const ALL: [PanelMode; 4] = [
        PanelMode::Bookmarks,
        PanelMode::Files,
        PanelMode::Both,
        PanelMode::QuickCommands,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            PanelMode::Bookmarks => "bookmarks",
            PanelMode::Files => "files",
            PanelMode::Both => "both",
            PanelMode::QuickCommands => "quick_commands",
        }
    }

    /// Anything unknown (a settings file from another version) is the bookmark list.
    pub fn parse(s: &str) -> PanelMode {
        match s {
            "files" => PanelMode::Files,
            "both" => PanelMode::Both,
            "quick_commands" => PanelMode::QuickCommands,
            _ => PanelMode::Bookmarks,
        }
    }

    /// The label of its segment: words, never a colour or an icon alone.
    pub fn label(self) -> &'static str {
        match self {
            PanelMode::Bookmarks => "Bookmarks",
            PanelMode::Files => "Files",
            PanelMode::Both => "Both",
            PanelMode::QuickCommands => "Commands",
        }
    }

    pub fn shows_bookmarks(self) -> bool {
        matches!(self, PanelMode::Bookmarks | PanelMode::Both)
    }

    pub fn shows_files(self) -> bool {
        matches!(self, PanelMode::Files | PanelMode::Both)
    }

    pub fn shows_quick_commands(self) -> bool {
        matches!(self, PanelMode::QuickCommands)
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

/// A fraction kept between 0 and 1; anything that is not a number is the middle. The bookmark
/// split uses it (its limits are heights: the least height and the content, in `plan`).
pub fn unit(f: f32) -> f32 {
    if f.is_finite() {
        f.clamp(0.0, 1.0)
    } else {
        0.5
    }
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
    /// The local browser's share of the Files view's height when both browsers are stacked.
    pub files_split: f32,
    /// The local browser's share of the width when both are side by side. Its own value:
    /// the stacked divider's fraction (often dragged well off the middle to give one list more
    /// rows) gave the local side a third of the width (rc.4 second on-screen check, item 6).
    pub sbs_split: f32,
    /// Browse = Both: stacked or side by side.
    pub arrange: Arrange,
}

impl Default for PanelState {
    fn default() -> Self {
        PanelState {
            mode: PanelMode::Bookmarks,
            // The bookmarks take at most 40% (and never more than they have to show).
            split: 0.4,
            side: FilesSide::Remote,
            files_split: 0.5,
            sbs_split: 0.5,
            arrange: Arrange::Stacked,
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
            split: get_f64(keys::SPLIT).map_or(d.split, |f| unit(f as f32)),
            side: get_str(keys::SIDE).map_or(d.side, |s| FilesSide::parse(&s)),
            files_split: get_f64(keys::FILES_SPLIT).map_or(d.files_split, clamp_split),
            sbs_split: get_f64(keys::SBS_SPLIT).map_or(d.sbs_split, clamp_split),
            arrange: get_str(keys::ARRANGE).map_or(d.arrange, |s| Arrange::parse(&s)),
        }
    }

    /// The values as the settings store them.
    pub fn to_settings(self) -> [(&'static str, serde_json::Value); 6] {
        [
            (keys::MODE, self.mode.as_str().into()),
            (keys::SPLIT, f64::from(self.split).into()),
            (keys::SIDE, self.side.as_str().into()),
            (keys::FILES_SPLIT, f64::from(self.files_split).into()),
            (keys::SBS_SPLIT, f64::from(self.sbs_split).into()),
            (keys::ARRANGE, self.arrange.as_str().into()),
        ]
    }
}

/// What a settings reload does to the panel.
/// * The first read takes the stored state.
/// * A read that started before the panel's last write landed (`read_gen <= written_gen`) is
///   older than the panel's own state: it changes nothing (it would put an old Show mode back).
/// * A newer read is a real change (an import, another window): it applies, except that a mode or
///   side shown for now (`current.mode != saved_mode` or `current.side != saved_side`) stays
///   while the stored choice is the same one.
///
/// `current`: the panel's state and the mode/side the user chose, None before the first read.
/// `pending_writes`: number of panel saves currently in flight; while any write is pending,
/// reloads cannot overwrite the user's in-flight panel choice.
/// Returns the new state and chosen mode/side, or None to keep the panel as it is.
pub fn on_reload(
    current: Option<(PanelState, PanelMode, FilesSide)>,
    stored: PanelState,
    read_gen: u64,
    written_gen: u64,
    pending_writes: u64,
) -> Option<(PanelState, PanelMode, FilesSide)> {
    match current {
        None => Some((stored, stored.mode, stored.side)),
        Some(_) if pending_writes > 0 || read_gen <= written_gen => None,
        Some((cur, saved_mode, saved_side)) => {
            let mut s = stored;
            if cur.mode != saved_mode && stored.mode == saved_mode {
                s.mode = cur.mode;
            }
            if cur.side != saved_side && stored.side == saved_side {
                s.side = cur.side;
            }
            Some((s, stored.mode, stored.side))
        }
    }
}

/// Transiently reveal the remote Files view in the left panel without mutating saved preferences.
///
/// Returns `(next_panel, prefer_bookmarks, files_reveal_opened_sidebar)`.
pub fn reveal_dock_files_state(
    mut panel: PanelState,
    sidebar_visible: bool,
    mut files_reveal_opened_sidebar: bool,
) -> (PanelState, bool, bool) {
    if !panel.mode.shows_files() {
        panel.mode = PanelMode::Both;
    }
    if !panel.side.shows_remote() {
        panel.side = FilesSide::Both;
    }
    if !sidebar_visible {
        files_reveal_opened_sidebar = true;
    }
    (panel, false, files_reveal_opened_sidebar)
}

/// Which side the toolbar acts on, after a look at where the keyboard is. A click sets the side
/// directly; the keyboard only takes over when it moves (`now` differs from `last_seen`) and
/// into a side that is shown. gpui keeps the keyboard in a view that is no longer drawn, so
/// "where the keyboard is" alone would undo a click on the other side, or on a part of it that
/// takes no keyboard (a path part). Returns the side and the new `last_seen`.
pub fn follow_focus(
    active: Which,
    last_seen: Option<Which>,
    now: Option<Which>,
    local_shown: bool,
    remote_shown: bool,
) -> (Which, Option<Which>) {
    if now == last_seen {
        return (active, last_seen);
    }
    let shown = |w: Which| match w {
        Which::Local => local_shown,
        Which::Remote => remote_shown,
    };
    match now {
        Some(w) if shown(w) => (w, now),
        _ => (active, now),
    }
}

/// May a choice from the toolbar's "..." menu run? Only on the side it was opened for, and for
/// the remote side only for the same server (the menu does not follow a tab switch).
pub fn menu_still_applies<H: PartialEq>(
    opened: &(Which, Option<H>),
    now: &(Which, Option<H>),
) -> bool {
    opened.0 == now.0 && (opened.0 == Which::Local || opened.1 == now.1)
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
#[cfg(test)]
pub fn remote_for(active: Option<&HostKey>, open: &[HostKey]) -> Remote {
    remote_for_iter(active, open.iter())
}

/// Non-allocating counterpart to [`remote_for`] over any iterator of `&HostKey`.
pub fn remote_for_iter<'a>(
    active: Option<&HostKey>,
    open: impl IntoIterator<Item = &'a HostKey>,
) -> Remote {
    match active {
        None => Remote::NotSsh,
        Some(h) => match open.into_iter().position(|k| k == h) {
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
/// user opened it for now while the window was narrow. A wide window follows the user's choice;
/// a narrow one shows the panel only while it is opened for now.
pub fn sidebar_shown(pref: bool, forced_open: bool, window_width: f32) -> bool {
    if window_width < AUTO_COLLAPSE_WIDTH {
        forced_open
    } else {
        pref
    }
}

/// The user's toggle: the new `(pref, forced_open)`.
/// * In a wide window it flips the remembered choice.
/// * In a narrow window it only opens or closes the panel for now: the remembered choice is
///   not touched (a peek is not a decision).
pub fn sidebar_toggled(pref: bool, forced_open: bool, window_width: f32) -> (bool, bool) {
    if window_width < AUTO_COLLAPSE_WIDTH {
        (pref, !forced_open)
    } else {
        (!pref, false)
    }
}

/// What to do with a docked browser once a tab or pane has closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockFate {
    /// A pane of the host is still open: the browser stays.
    Keep,
    /// Close it now.
    Close,
    /// Transfers are running: ask before closing.
    Ask,
}

/// The fate of the docked browser of a host. A private connection's browser never outlives its
/// private tab (what it listed and queued belongs to that tab); any other goes with the last
/// pane of its host, after a question while transfers are running.
pub fn dock_fate(private: bool, host_has_pane: bool, transfers_running: bool) -> DockFate {
    if host_has_pane {
        DockFate::Keep
    } else if private || !transfers_running {
        DockFate::Close
    } else {
        DockFate::Ask
    }
}

/// How long a started opening of a host's browser blocks a second one (an unlock question or a
/// host key question can be open that long; after it the opening is taken as given up).
pub const OPENING_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// May a browser for a host be opened now? `exists`: one is docked already; `opening_for`: how
/// long ago another opening of the same host started (None: none under way).
pub fn may_open_dock(exists: bool, opening_for: Option<std::time::Duration>) -> bool {
    !exists && opening_for.is_none_or(|d| d >= OPENING_WINDOW)
}

/// Where the local browser is and where a running listing is taking it. The place shown only
/// changes when the listing of the new folder succeeded: a folder that cannot be read leaves the
/// browser where it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nav<T: Clone + PartialEq> {
    shown: T,
    target: T,
}

impl<T: Clone + PartialEq> Nav<T> {
    pub fn new(at: T) -> Nav<T> {
        Nav {
            shown: at.clone(),
            target: at,
        }
    }

    pub fn shown(&self) -> &T {
        &self.shown
    }

    pub fn target(&self) -> &T {
        &self.target
    }

    /// Start going to `to` (the place shown does not change yet).
    pub fn go(&mut self, to: T) {
        self.target = to;
    }

    /// The listing of `loc` finished. True when it is the one under way and moved the browser
    /// to a new place (false for a refresh or a listing of a place already left).
    pub fn arrived(&mut self, loc: &T) -> bool {
        if *loc != self.target {
            return false;
        }
        let moved = self.shown != self.target;
        self.shown = self.target.clone();
        moved
    }

    /// The listing of `loc` failed: stay where the browser was. False for a stale listing.
    pub fn failed(&mut self, loc: &T) -> bool {
        if *loc != self.target {
            return false;
        }
        self.target = self.shown.clone();
        true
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
        assert!(
            PanelMode::QuickCommands.shows_quick_commands()
                && !PanelMode::QuickCommands.shows_bookmarks()
                && !PanelMode::QuickCommands.shows_files()
        );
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
            sbs_split: 0.35,
            arrange: Arrange::SideBySide,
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
        assert!((back.sbs_split - 0.35).abs() < 1e-6);
        assert_eq!(back.arrange, Arrange::SideBySide);
        assert_eq!(Arrange::parse("x"), Arrange::Stacked);
    }

    /// The panel below the Show switch in a window `h` logical px high (the tab bar is 30).
    fn panel_h(window_h: f32) -> f32 {
        window_h - 30.0 - metrics::SHOW_BAR
    }

    fn input(window: (f32, f32), mode: PanelMode, side: FilesSide) -> DockInput {
        DockInput {
            // The panel's default width.
            width: 260.0,
            height: panel_h(window.1),
            state: PanelState {
                mode,
                side,
                ..PanelState::default()
            },
            // Four bookmarks and a Recent row: what the owner's screenshots show.
            bookmarks_content: 40.0 + 4.0 * 26.0 + 70.0,
            prefer_bookmarks: false,
            active: Which::Remote,
            remote_extra: 0.0,
        }
    }

    /// The window sizes the panel must work in (logical px): 1280x720 and 1366x768 at 100%,
    /// 1424x829 at 150% (949x553), and 2000x1280 at 150% (1333x853).
    const WINDOWS: [(f32, f32); 4] = [
        (1280.0, 720.0),
        (1366.0, 768.0),
        (949.0, 553.0),
        (1333.0, 853.0),
    ];

    #[test]
    fn every_list_that_is_shown_has_at_least_four_rows_at_every_window_size() {
        for win in WINDOWS {
            for mode in [PanelMode::Files, PanelMode::Both] {
                for side in FilesSide::ALL {
                    let p = plan(&input(win, mode, side));
                    let mut shown = 0;
                    for (name, part) in [("local", p.local), ("remote", p.remote)] {
                        if let Part::Shown(h) = part {
                            shown += 1;
                            assert!(
                                metrics::rows_in(h) >= 4,
                                "{win:?} {mode:?} {side:?}: {name} shows {} rows ({h} px)",
                                metrics::rows_in(h)
                            );
                        }
                    }
                    assert!(shown >= 1, "{win:?} {mode:?} {side:?}: no list at all");
                }
            }
        }
    }

    #[test]
    fn show_both_and_browse_both_keep_both_lists_in_a_normal_window() {
        for win in [(1280.0, 720.0), (1366.0, 768.0), (1333.0, 853.0)] {
            let p = plan(&input(win, PanelMode::Both, FilesSide::Both));
            assert!(p.bookmarks.is_shown(), "{win:?}: {p:?}");
            assert!(p.local.is_shown() && p.remote.is_shown(), "{win:?}: {p:?}");
        }
    }

    #[test]
    fn the_parts_never_add_up_to_more_than_the_panel() {
        for win in WINDOWS {
            for mode in PanelMode::ALL {
                for side in FilesSide::ALL {
                    let i = input(win, mode, side);
                    let p = plan(&i);
                    let grip = if p.bookmarks != Part::Hidden && p.files != Part::Hidden {
                        if p.bookmarks.is_shown() && p.files.is_shown() {
                            metrics::GRIP
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };
                    let outer = p.bookmarks.size() + p.files.size() + grip;
                    assert!(outer <= i.height + 0.01, "{win:?} {mode:?} {side:?}: {p:?}");
                    if p.files.is_shown() && !p.side_by_side {
                        let inner_grip = if p.local.is_shown() && p.remote.is_shown() {
                            metrics::GRIP
                        } else {
                            0.0
                        };
                        let inner = p.local.size() + p.remote.size() + inner_grip;
                        assert!(
                            inner <= p.files_body + 0.01,
                            "{win:?} {mode:?} {side:?}: {p:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_bookmark_half_gets_at_most_what_it_has_to_show() {
        let mut i = input((1333.0, 853.0), PanelMode::Both, FilesSide::Remote);
        i.bookmarks_content = 120.0;
        let p = plan(&i);
        assert_eq!(p.bookmarks, Part::Shown(120.0));
        // With much to show it stops at its share (40% by default).
        i.bookmarks_content = 5000.0;
        let p = plan(&i);
        let room = i.height - metrics::GRIP;
        assert!((p.bookmarks.size() - room * 0.4).abs() < 0.01, "{p:?}");
    }

    #[test]
    fn a_panel_too_short_for_both_shows_one_and_a_bar_for_the_other() {
        // Tiny: bookmarks collapse to a bar, files keep the room.
        let mut i = input((800.0, 360.0), PanelMode::Both, FilesSide::Both);
        let p = plan(&i);
        assert_eq!(p.bookmarks, Part::Bar);
        assert!(p.files.is_shown());
        // ... and the two browsers become one plus the Local | Remote bar, the active one shown.
        assert_eq!(p.local, Part::Bar);
        assert!(p.remote.is_shown());
        i.active = Which::Local;
        let p = plan(&i);
        assert!(p.local.is_shown());
        assert_eq!(p.remote, Part::Bar);
        // The user asked for the bookmarks: they get the room, the files a bar.
        i.prefer_bookmarks = true;
        let p = plan(&i);
        assert!(p.bookmarks.is_shown());
        assert_eq!(p.files, Part::Bar);
    }

    #[test]
    fn side_by_side_needs_room_for_two_lists_and_says_so_when_refused() {
        let mut i = input((1333.0, 853.0), PanelMode::Files, FilesSide::Both);
        i.state.arrange = Arrange::SideBySide;
        let p = plan(&i);
        assert!(
            p.side_by_side_refused && !p.side_by_side,
            "260 px is too narrow: {p:?}"
        );
        assert!(p.local.is_shown() && p.remote.is_shown());
        i.width = 520.0;
        let p = plan(&i);
        assert!(p.side_by_side && !p.side_by_side_refused);
        let (a, b) = (p.local.size(), p.remote.size());
        assert!(a >= metrics::MIN_LIST_W && b >= metrics::MIN_LIST_W);
        assert!((a + b + metrics::GRIP - 520.0).abs() < 0.01);
        // Only one side shown: nothing to arrange, nothing refused.
        i.state.side = FilesSide::Local;
        i.width = 200.0;
        assert!(!plan(&i).side_by_side_refused);
    }

    #[test]
    fn the_panel_notes_are_short_and_their_tooltips_explain_them() {
        // rc.4 second on-screen check, item 3: "too little room for both: click to" and "one at
        // a time: too little ro" were cut at the panel's edge in a 260 px panel.
        for (note, tip) in notes::ALL {
            assert!(
                note.chars().count() <= notes::MAX_CHARS,
                "{note:?} is too long for the line it shares"
            );
            assert!(tip.len() > note.len() && tip.ends_with('.'), "{tip:?}");
        }
    }

    #[test]
    fn side_by_side_splits_the_width_evenly_whatever_the_stacked_divider_says() {
        // rc.4 second on-screen check, item 6: the stacked divider had been dragged to give the
        // remote list more rows, and side by side then gave the local side a third of the width.
        let mut i = input((1333.0, 853.0), PanelMode::Files, FilesSide::Both);
        i.state.arrange = Arrange::SideBySide;
        i.state.files_split = 0.3;
        i.width = 600.0;
        let p = plan(&i);
        assert!(p.side_by_side);
        let (a, b) = (p.local.size(), p.remote.size());
        assert!((a - b).abs() < 0.01, "local {a}, remote {b}");
        // The side-by-side divider still moves it, and only it.
        i.state.sbs_split = 0.6;
        let p = plan(&i);
        assert!(p.local.size() > p.remote.size());
        i.state.arrange = Arrange::Stacked;
        i.width = 260.0;
        let p = plan(&i);
        assert!(
            p.local.size() < p.remote.size(),
            "stacked keeps its own 0.3"
        );
    }

    #[test]
    fn a_wild_size_gives_no_negative_part() {
        for (w, h) in [(f32::NAN, f32::NAN), (-5.0, -5.0), (0.0, 0.0)] {
            let mut i = input((0.0, 0.0), PanelMode::Both, FilesSide::Both);
            i.width = w;
            i.height = h;
            let p = plan(&i);
            for part in [p.bookmarks, p.files, p.local, p.remote] {
                assert!(part.size() >= 0.0, "{part:?}");
            }
        }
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
        assert_eq!(huge.split, 1.0);
    }

    /// A possible cause of the Show switch ignoring a click on Files (on-screen pass): every
    /// settings write reloads the settings and the panel took the stored state each time, so a
    /// read that started before the click put the old mode back. Only such stale reads are
    /// dropped: a newer one (an import) still applies.
    #[test]
    fn a_settings_read_older_than_the_panels_last_write_changes_nothing() {
        let stored = PanelState {
            mode: PanelMode::Both,
            ..PanelState::default()
        };
        let (first, saved_mode, saved_side) =
            on_reload(None, stored, 1, 0, 0).expect("the first read applies");
        assert_eq!(
            (first.mode, saved_mode, saved_side),
            (PanelMode::Both, PanelMode::Both, FilesSide::Remote)
        );
        let clicked = PanelState {
            mode: PanelMode::Files,
            ..first
        };
        // The click was written when read 5 was the latest started: reads up to 5 are stale.
        assert_eq!(
            on_reload(
                Some((clicked, PanelMode::Files, saved_side)),
                stored,
                5,
                5,
                0
            ),
            None
        );
        assert_eq!(
            on_reload(
                Some((clicked, PanelMode::Files, saved_side)),
                stored,
                3,
                5,
                0
            ),
            None
        );
        // While a write is in flight (`pending_writes > 0`), even a newer read cannot overwrite
        // the panel's local state before the write commits and latches `written_gen`.
        assert_eq!(
            on_reload(
                Some((clicked, PanelMode::Files, saved_side)),
                stored,
                6,
                0,
                1
            ),
            None
        );
        // A read that started after the write is a real change and applies.
        let imported = PanelState {
            side: FilesSide::Local,
            ..stored
        };
        let (s, saved_mode, saved_side) = on_reload(
            Some((clicked, PanelMode::Files, FilesSide::Remote)),
            imported,
            6,
            5,
            0,
        )
        .expect("applies");
        assert_eq!(
            (s.mode, s.side, saved_mode, saved_side),
            (
                PanelMode::Both,
                FilesSide::Local,
                PanelMode::Both,
                FilesSide::Local
            )
        );
    }

    #[test]
    fn a_mode_or_side_shown_for_now_survives_a_reload_of_the_same_choice() {
        let stored = PanelState {
            mode: PanelMode::Bookmarks,
            side: FilesSide::Local,
            ..PanelState::default()
        };
        let (now, prefer_bookmarks, opened_sidebar) = reveal_dock_files_state(stored, false, false);
        assert_eq!(now.mode, PanelMode::Both);
        assert_eq!(now.side, FilesSide::Both);
        assert!(!prefer_bookmarks);
        assert!(opened_sidebar);

        // Reloading the same stored settings preserves the transient reveal without clobbering
        // saved mode or saved side.
        let (reloaded, saved_mode, saved_side) = on_reload(
            Some((now, PanelMode::Bookmarks, FilesSide::Local)),
            stored,
            9,
            1,
            0,
        )
        .expect("applies");
        assert_eq!(reloaded.mode, PanelMode::Both);
        assert_eq!(reloaded.side, FilesSide::Both);
        assert_eq!(saved_mode, PanelMode::Bookmarks);
        assert_eq!(saved_side, FilesSide::Local);

        // In a short window, prefer_bookmarks = false ensures Files is shown (not folded to Bar).
        let mut short = input((800.0, 360.0), now.mode, now.side);
        short.prefer_bookmarks = prefer_bookmarks;
        assert!(plan(&short).files.is_shown());
    }

    /// Review finding: the panel set the acting side from wherever the keyboard was on every
    /// draw, so a click on "Local" in the short switch (keyboard still in the hidden remote
    /// list) snapped back to Remote at the next draw.
    #[test]
    fn a_click_wins_until_the_keyboard_moves() {
        use Which::*;
        // The keyboard is in the remote list; the user clicks Local.
        let (a, seen) = follow_focus(Local, Some(Remote), Some(Remote), true, false);
        assert_eq!((a, seen), (Local, Some(Remote)), "the click stays");
        // The keyboard moves into the local list: Local (already).
        let (a, seen) = follow_focus(Remote, seen, Some(Local), true, true);
        assert_eq!((a, seen), (Local, Some(Local)));
        // The keyboard moves into a side that is not drawn: no change.
        let (a, seen) = follow_focus(Local, seen, Some(Remote), true, false);
        assert_eq!((a, seen), (Local, Some(Remote)));
        // That side is shown again with the keyboard still there: no flip by itself.
        let (a, _) = follow_focus(Local, seen, Some(Remote), true, true);
        assert_eq!(a, Local);
        // The keyboard leaves the Files view: the side stays.
        assert_eq!(
            follow_focus(Remote, Some(Local), None, true, true).0,
            Remote
        );
    }

    /// Review finding: the plan capped the bookmark half at its content but the divider saved
    /// the pointer's fraction, so a drag past the content did nothing visible and a nudge up did
    /// nothing until the saved value came back under the cap.
    #[test]
    fn the_divider_saves_exactly_the_split_that_is_drawn() {
        let mut i = input((1366.0, 768.0), PanelMode::Both, FilesSide::Remote);
        i.bookmarks_content = 150.0;
        let top = 100.0;
        for pointer in [
            top + 60.0,
            top + 120.0,
            top + 150.0,
            top + 300.0,
            top + 2000.0,
        ] {
            let f = bookmarks_split_at(pointer, top, &i);
            i.state.split = f;
            let drawn = plan(&i).bookmarks.size();
            let want = (pointer - top).clamp(metrics::BOOKMARKS_MIN, 150.0);
            assert!(
                (drawn - want).abs() < 0.5,
                "pointer {pointer}: drawn {drawn}, want {want}"
            );
        }
        // A nudge from the drawn place moves it at once.
        i.state.split = bookmarks_split_at(top + 150.0, top, &i);
        let at = plan(&i).bookmarks.size();
        i.state.split = bookmarks_split_at(top + at - 16.0, top, &i);
        assert!((plan(&i).bookmarks.size() - (at - 16.0)).abs() < 0.5);
    }

    /// Review finding: the plan did not count what the remote side draws besides its list (the
    /// row of open browsers, the transfer strip, a connection banner).
    #[test]
    fn the_remote_list_keeps_four_rows_with_extras_drawn_above_or_below_it() {
        for win in WINDOWS {
            for extra in [0.0, 26.0, 60.0, 120.0] {
                let mut i = input(win, PanelMode::Both, FilesSide::Both);
                i.remote_extra = extra;
                let p = plan(&i);
                if let Part::Shown(h) = p.remote {
                    assert!(
                        metrics::rows_in(h - extra) >= 4,
                        "{win:?} extra {extra}: {} rows",
                        metrics::rows_in(h - extra)
                    );
                }
                assert!(p.local.is_shown() || p.remote.is_shown());
            }
        }
    }

    /// Review finding: the "..." menu acted on whatever was current when a choice was made, so
    /// a tab switch while it was open sent "Delete" to another server's browser.
    #[test]
    fn a_menu_choice_only_runs_for_the_side_and_server_it_was_opened_for() {
        let a = (Which::Remote, Some(bm("a")));
        assert!(menu_still_applies(&a, &(Which::Remote, Some(bm("a")))));
        assert!(!menu_still_applies(&a, &(Which::Remote, Some(bm("b")))));
        assert!(!menu_still_applies(&a, &(Which::Remote, None)));
        assert!(!menu_still_applies(&a, &(Which::Local, Some(bm("a")))));
        // The local side is this computer whichever tab is active.
        assert!(menu_still_applies(
            &(Which::Local, Some(bm("a"))),
            &(Which::Local, Some(bm("b")))
        ));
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
    use std::time::Duration;

    #[test]
    fn a_narrow_window_hides_the_panel_unless_it_is_opened_for_now() {
        assert!(!sidebar_shown(true, false, 899.0));
        assert!(sidebar_shown(true, true, 899.0));
        assert!(
            sidebar_shown(false, true, 899.0),
            "a peek works when it was turned off too"
        );
        assert!(sidebar_shown(true, false, 900.0));
        assert!(!sidebar_shown(false, false, 1400.0));
    }

    #[test]
    fn a_peek_in_a_narrow_window_keeps_the_remembered_choice() {
        let (pref, forced) = sidebar_toggled(false, false, 700.0);
        assert!(!pref, "the choice made in a wide window is not overwritten");
        assert!(sidebar_shown(pref, forced, 700.0));
        let (pref, forced) = sidebar_toggled(pref, forced, 700.0);
        assert!(!sidebar_shown(pref, forced, 700.0));
        assert!(!pref);
        let (pref, forced) = sidebar_toggled(true, false, 700.0);
        assert!(pref && forced);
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

    #[test]
    fn the_last_pane_of_a_host_takes_its_browser_with_it() {
        assert_eq!(dock_fate(false, true, false), DockFate::Keep);
        assert_eq!(dock_fate(false, true, true), DockFate::Keep);
        assert_eq!(dock_fate(false, false, false), DockFate::Close);
        assert_eq!(dock_fate(false, false, true), DockFate::Ask);
    }

    #[test]
    fn a_private_browser_never_outlives_its_private_tab() {
        assert_eq!(dock_fate(true, false, false), DockFate::Close);
        assert_eq!(
            dock_fate(true, false, true),
            DockFate::Close,
            "no question: it goes"
        );
        assert_eq!(dock_fate(true, true, true), DockFate::Keep);
    }

    #[test]
    fn a_second_opening_of_the_same_host_is_ignored_while_the_first_is_under_way() {
        assert!(may_open_dock(false, None));
        assert!(!may_open_dock(true, None), "one is docked already");
        assert!(!may_open_dock(false, Some(Duration::from_secs(5))));
        assert!(
            may_open_dock(false, Some(OPENING_WINDOW)),
            "a given-up opening does not block"
        );
    }

    #[test]
    fn the_local_browser_moves_only_when_the_new_folder_was_read() {
        let mut n = Nav::new("a".to_string());
        n.go("b".to_string());
        assert_eq!(n.shown(), "a", "not moved before the read");
        assert!(n.failed(&"b".to_string()));
        assert_eq!((n.shown().as_str(), n.target().as_str()), ("a", "a"));
        n.go("c".to_string());
        assert!(n.arrived(&"c".to_string()), "moved");
        assert_eq!(n.shown(), "c");
        // A refresh is not a move.
        n.go("c".to_string());
        assert!(!n.arrived(&"c".to_string()));
    }

    #[test]
    fn a_listing_of_a_folder_already_left_changes_nothing() {
        let mut n = Nav::new("a".to_string());
        n.go("b".to_string());
        n.go("c".to_string());
        assert!(!n.arrived(&"b".to_string()));
        assert!(!n.failed(&"b".to_string()));
        assert_eq!(n.shown(), "a");
        assert!(n.arrived(&"c".to_string()));
    }

    #[test]
    fn docked_files_toolbar_hides_compare_icon_at_min_sidebar_width_and_leaves_label_room() {
        const MIN_SIDEBAR_WIDTH: f32 = 180.0;
        assert!(
            !metrics::toolbar_shows_compare(MIN_SIDEBAR_WIDTH),
            "at 180px the extra compare icon must stay in the ... menu to avoid overflow"
        );
        assert!(
            !metrics::toolbar_shows_compare(f32::NAN),
            "non-finite width hides optional button"
        );
        let threshold = metrics::toolbar_fixed_width(true) + metrics::MIN_TOOLBAR_LABEL_W;
        assert!(!metrics::toolbar_shows_compare(threshold - 1.0));
        assert!(metrics::toolbar_shows_compare(threshold));
        assert!(
            threshold - metrics::toolbar_fixed_width(true) >= metrics::MIN_TOOLBAR_LABEL_W,
            "when shown, the label keeps at least MIN_TOOLBAR_LABEL_W"
        );
    }
}
