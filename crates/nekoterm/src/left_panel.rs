//! The left panel's state and decisions, as plain data (the window side is `root/left.rs`).
//!
//! The panel under the tab bar shows up to two views, one above the other with a draggable
//! divider: the bookmark list, the Recent section, the Files view, the Transfers view and the
//! Quick commands drawer (the icon rail picks them). The Files view has a remote browser (for
//! the host of the active SSH tab) and a local one (this computer's folders), shown one at a
//! time or both stacked.
//!
//! Everything here is decided from facts the root gathers; nothing is remembered between calls
//! except what is written to the settings ([`PanelState::to_settings`]).

use crate::files_toggle::HostKey;

/// Settings keys (all in the store's `extra`, next to the sidebar's width).
pub mod keys {
    /// The old single word ("bookmarks", "files", "both", "quick_commands"): still read, and
    /// still written (the nearest old value) so an older version keeps a sensible layout.
    pub const MODE: &str = "ui.left_panel";
    /// The shown views, top to bottom, as a comma list ("bookmarks,files"). Wins over `MODE`.
    pub const VIEWS: &str = "ui.left_views";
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
    /// The icon rail at the window's left edge (always shown, also with the panel collapsed).
    pub const RAIL_W: f32 = 38.0;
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
    // `bookmarks` is the half that is not the Files view: the bookmark list, the Recent list or
    // the Quick commands drawer.
    let (bookmarks, files) = match (s.mode.shows_other(), s.mode.shows_files()) {
        (true, false) => (Part::Shown(h), Part::Hidden),
        (false, true) => (Part::Hidden, Part::Shown(h)),
        (false, false) => (Part::Hidden, Part::Hidden),
        (true, true) => {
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

/// One entry of the icon rail: a view the panel can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Bookmarks,
    Files,
    Recent,
    Transfers,
    QuickCommands,
}

impl View {
    /// The rail's icons, top to bottom.
    pub const RAIL: [View; 5] = [
        View::Bookmarks,
        View::Files,
        View::Recent,
        View::Transfers,
        View::QuickCommands,
    ];

    /// The word in the settings and in the stored list of shown views.
    pub fn key(self) -> &'static str {
        match self {
            View::Bookmarks => "bookmarks",
            View::Files => "files",
            View::Recent => "recent",
            View::Transfers => "transfers",
            View::QuickCommands => "quick_commands",
        }
    }

    /// A stored word; None for anything unknown or for a view the panel cannot show.
    pub fn parse_key(s: &str) -> Option<View> {
        View::RAIL.into_iter().find(|v| v.key() == s)
    }

    /// The name on the rail's tooltip, menu and accessible label.
    pub fn label(self) -> &'static str {
        match self {
            View::Bookmarks => "Bookmarks",
            View::Files => "Files",
            View::Recent => "Recent",
            View::Transfers => "Transfers",
            View::QuickCommands => "Quick commands",
        }
    }
}

/// What the left panel shows: one view, or two stacked (the first above the second). Never more
/// than two, never the same twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelMode {
    first: View,
    second: Option<View>,
}

impl Default for PanelMode {
    fn default() -> Self {
        PanelMode::BOOKMARKS
    }
}

impl PanelMode {
    pub const BOOKMARKS: PanelMode = PanelMode::one(View::Bookmarks);
    pub const FILES: PanelMode = PanelMode::one(View::Files);
    #[cfg(test)]
    pub const RECENT: PanelMode = PanelMode::one(View::Recent);
    pub const QUICK_COMMANDS: PanelMode = PanelMode::one(View::QuickCommands);
    /// What "Both" was: the bookmarks above, the files below.
    pub const BOOKMARKS_FILES: PanelMode = PanelMode {
        first: View::Bookmarks,
        second: Some(View::Files),
    };

    /// Every mode the old switch had (the old settings values).
    #[cfg(test)]
    pub const ALL: [PanelMode; 4] = [
        PanelMode::BOOKMARKS,
        PanelMode::FILES,
        PanelMode::BOOKMARKS_FILES,
        PanelMode::QUICK_COMMANDS,
    ];

    const fn one(v: View) -> PanelMode {
        PanelMode {
            first: v,
            second: None,
        }
    }

    /// One view alone.
    pub fn alone(v: View) -> PanelMode {
        PanelMode::one(v)
    }

    /// `first` above `second`; the same view twice is that view alone.
    pub fn pair(first: View, second: View) -> PanelMode {
        if first == second {
            return PanelMode::one(first);
        }
        PanelMode {
            first,
            second: Some(second),
        }
    }

    pub fn first(self) -> View {
        self.first
    }

    pub fn second(self) -> Option<View> {
        self.second
    }

    /// The shown views, top to bottom.
    pub fn views(self) -> impl Iterator<Item = View> {
        std::iter::once(self.first).chain(self.second)
    }

    pub fn shows(self, v: View) -> bool {
        self.first == v || self.second == Some(v)
    }

    /// The old settings word (`ui.left_panel`): kept readable by older versions. A pair or a
    /// view the old switch did not have is the nearest old one.
    pub fn as_str(self) -> &'static str {
        if self.shows_files() && self.shows_bookmarks() {
            "both"
        } else if self.shows_files() {
            "files"
        } else if self.first == View::QuickCommands {
            "quick_commands"
        } else {
            "bookmarks"
        }
    }

    /// An old settings word. Anything unknown (a settings file from another version) is the
    /// bookmark list.
    pub fn parse(s: &str) -> PanelMode {
        match s {
            "files" => PanelMode::FILES,
            "both" => PanelMode::BOOKMARKS_FILES,
            "quick_commands" => PanelMode::QUICK_COMMANDS,
            _ => PanelMode::BOOKMARKS,
        }
    }

    /// The stored list of shown views, top to bottom ("bookmarks,files").
    pub fn to_list(self) -> String {
        match self.second {
            Some(b) => format!("{},{}", self.first.key(), b.key()),
            None => self.first.key().to_string(),
        }
    }

    /// A stored list. Words that are not panel views are skipped, repeats too, and only the first
    /// two count. None when no view is left (the caller falls back to the old setting).
    pub fn parse_list(s: &str) -> Option<PanelMode> {
        let mut seen: Vec<View> = Vec::new();
        for w in s.split(',') {
            if let Some(v) = View::parse_key(w.trim())
                && !seen.contains(&v)
            {
                seen.push(v);
            }
        }
        match seen.as_slice() {
            [] => None,
            [a] => Some(PanelMode::one(*a)),
            [a, b, ..] => Some(PanelMode::pair(*a, *b)),
        }
    }

    /// The mode the two stored values give. The list of views is the newer one, but this version
    /// writes both keys together: when the old word is a known one that is not what the list
    /// comes to (an older build, an import or an edit of the file changed only the old key), the
    /// old word is the later choice and wins. Without a usable list the old word is read alone;
    /// an unknown old word is the bookmark list. None when neither key exists.
    pub fn from_stored(views: Option<&str>, old: Option<&str>) -> Option<PanelMode> {
        let list = views.and_then(PanelMode::parse_list);
        let known_old =
            old.filter(|o| matches!(*o, "bookmarks" | "files" | "both" | "quick_commands"));
        match (list, known_old, old) {
            (Some(m), Some(o), _) if m.as_str() != o => Some(PanelMode::parse(o)),
            (Some(m), _, _) => Some(m),
            (None, _, Some(o)) => Some(PanelMode::parse(o)),
            (None, _, None) => None,
        }
    }

    pub fn shows_bookmarks(self) -> bool {
        self.shows(View::Bookmarks)
    }

    pub fn shows_files(self) -> bool {
        self.shows(View::Files)
    }

    pub fn shows_recent(self) -> bool {
        self.shows(View::Recent)
    }

    pub fn shows_quick_commands(self) -> bool {
        self.shows(View::QuickCommands)
    }

    pub fn shows_transfers(self) -> bool {
        self.shows(View::Transfers)
    }

    /// Does it show something that sits above or below the Files view (the "other half" of
    /// the docked plan): the bookmarks, the Recent list or the Quick commands drawer?
    pub fn shows_other(self) -> bool {
        self.shows_bookmarks()
            || self.shows_recent()
            || self.shows_quick_commands()
            || self.shows_transfers()
    }

    /// What is on screen, as the window draws it (see [`Slot`]), top to bottom.
    pub fn slots(self) -> Vec<Slot> {
        let mut out: Vec<Slot> = Vec::new();
        for v in self.views() {
            match v {
                View::Files => out.push(Slot::Files),
                View::QuickCommands => out.push(Slot::Quick),
                View::Bookmarks | View::Recent => {
                    let part = match (self.shows_bookmarks(), self.shows_recent()) {
                        (true, true) => SidebarPart::Full,
                        (true, false) => SidebarPart::Bookmarks,
                        _ => SidebarPart::Recent,
                    };
                    // Bookmarks and Recent together are the one list with its Recent section.
                    if !out.iter().any(|s| matches!(s, Slot::Sidebar(_))) {
                        out.push(Slot::Sidebar(part));
                    }
                }
                View::Transfers => out.push(Slot::Transfers),
            }
        }
        out
    }
}

/// Which parts of the one bookmark list entity are drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SidebarPart {
    /// The list, its Recent section and the rest (Bookmarks and Recent shown together).
    #[default]
    Full,
    /// The bookmark list without the Recent section.
    Bookmarks,
    /// The Recent section alone.
    Recent,
}

/// One thing the window draws in the panel (Bookmarks and Recent shown together are one slot).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Sidebar(SidebarPart),
    Files,
    Quick,
    Transfers,
}

/// The panel's width when its right edge is dragged to `pointer_x` (window coordinates): the panel
/// starts after the icon rail, which is not part of the width or of the room the content keeps.
pub fn panel_width_at(pointer_x: f32, window_width: f32, min: f32) -> f32 {
    crate::ui::split::clamp_sidebar(
        pointer_x - metrics::RAIL_W,
        (window_width - metrics::RAIL_W).max(0.0),
        min,
        0.5,
    )
}

/// What each of two stacked views that are not the Files view gets in a panel of `height`
/// (the divider taken off), with `split` the first one's share.
pub fn pair_sizes(height: f32, split: f32) -> (f32, f32) {
    let room = (sane(height) - metrics::GRIP).max(0.0);
    let (a, b) = share(room, split, metrics::BOOKMARKS_MIN, metrics::BOOKMARKS_MIN);
    (a.min(room), b.max(0.0))
}

// ---------------------------------------------------------------- the rail

/// What the rail's clicks work on: which views are shown, and whether the panel is open (not
/// collapsed to the rail). Collapsing keeps the views, so opening again brings them back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RailState {
    pub mode: PanelMode,
    pub open: bool,
}

impl RailState {
    /// Is `v` on screen?
    pub fn is_shown(self, v: View) -> bool {
        self.open && self.mode.shows(v)
    }

    fn with(self, mode: PanelMode) -> RailState {
        RailState { mode, open: true }
    }

    fn collapsed(self) -> RailState {
        RailState {
            mode: self.mode,
            open: false,
        }
    }

    /// Take `v` off the screen: the other view stays alone; the only view collapses the panel.
    pub fn hide(self, v: View) -> RailState {
        if !self.is_shown(v) {
            return self;
        }
        match (self.mode.first(), self.mode.second()) {
            (f, Some(s)) if f == v => self.with(PanelMode::alone(s)),
            (f, Some(_)) => self.with(PanelMode::alone(f)),
            _ => self.collapsed(),
        }
    }
}

/// A plain click on the icon of `v`: it is shown alone and the panel opens if it was collapsed;
/// a click on the icon of the only shown view collapses the panel to the rail. On a collapsed
/// panel, the icon of a view that was in the panel opens it again as it was (the pair comes back).
pub fn click(s: RailState, v: View) -> RailState {
    if !s.open && s.mode.shows(v) {
        return s.with(s.mode);
    }
    if s.open && s.mode == PanelMode::alone(v) {
        return s.collapsed();
    }
    s.with(PanelMode::alone(v))
}

/// Is the Transfers view worth keeping alive (its store subscription and 250 ms refresh)? Only
/// while the panel is open, shows it, and the half it is in is not folded to a bar.
pub fn transfers_panel_needed(open: bool, mode: PanelMode, folded: bool) -> bool {
    open && mode.shows_transfers() && !folded
}

/// The Transfers shortcut: show the view, or hide it when it is on screen.
pub fn transfers_toggle(s: RailState) -> RailState {
    if s.is_shown(View::Transfers) {
        s.hide(View::Transfers)
    } else if !s.open && s.mode.shows(View::Transfers) {
        s.with(s.mode)
    } else {
        s.with(PanelMode::alone(View::Transfers))
    }
}

/// Ctrl+click: a view that is not shown joins the first shown one, stacked under it (with two
/// shown, it takes the second one's place: never more than two); a shown view in a pair is
/// hidden, alone it collapses the panel. With the panel collapsed it is a plain click.
pub fn ctrl_click(s: RailState, v: View) -> RailState {
    if !s.open {
        return click(s, v);
    }
    if s.mode.shows(v) {
        return s.hide(v);
    }
    s.with(PanelMode::pair(s.mode.first(), v))
}

/// The saved mode once the Quick Commands drawer is toggled off. `saved` is what the saved mode
/// is while the drawer is up (the drawer alone is stored as the mode), `restored` what the panel
/// shows now and `prev` the mode the drawer replaced. When only the drawer was saved, the saved
/// choice goes back to `prev`, not to a transient reveal (Files after a drop) that is showing.
pub fn quick_saved_after_toggle_off(
    saved: PanelMode,
    restored: PanelMode,
    prev: PanelMode,
) -> PanelMode {
    if saved == PanelMode::QUICK_COMMANDS {
        if prev.shows_quick_commands() {
            PanelMode::BOOKMARKS
        } else {
            prev
        }
    } else {
        restored
    }
}

/// The Quick commands shortcut. `prev` is the mode to go back to when the drawer is alone.
/// * Shown in a pair: it is hidden from the pair (the other view stays).
/// * Shown alone: back to `prev`.
/// * In the saved mode but the panel collapsed: the panel opens as it was (a pair comes back).
/// * Not in the mode: shown alone, and the user's saved mode (`saved`, not a
///   transient reveal such as Files after a drop) is remembered as `prev`.
///
/// Returns the new state and the new `prev`.
pub fn quick_toggle(s: RailState, saved: PanelMode, prev: PanelMode) -> (RailState, PanelMode) {
    let qc = View::QuickCommands;
    if s.is_shown(qc) {
        if s.mode == PanelMode::QUICK_COMMANDS {
            let back = if prev.shows_quick_commands() {
                PanelMode::BOOKMARKS
            } else {
                prev
            };
            (s.with(back), prev)
        } else {
            (s.hide(qc), prev)
        }
    } else if s.mode.shows_quick_commands() {
        (s.with(s.mode), prev)
    } else {
        // A saved mode that already holds the drawer (it was stored when the drawer went up and
        // a transient reveal hid it) is not the mode the drawer replaces: keep `prev`.
        let replaced = if saved.shows_quick_commands() {
            prev
        } else {
            saved
        };
        (s.with(PanelMode::QUICK_COMMANDS), replaced)
    }
}

/// The first view's share of a panel `height` high when two views that are not the Files view
/// are stacked and the divider is dragged to `pointer` (the divider's middle) in a stack that
/// starts at `top`: the view above gets what is above the divider, between its least height and
/// what leaves the other its least. The fraction is the one [`pair_sizes`] turns back into
/// exactly that height.
pub fn pair_split_at(pointer: f32, top: f32, height: f32) -> f32 {
    let room = sane(height) - metrics::GRIP;
    if room <= 1.0 || !pointer.is_finite() || !top.is_finite() {
        return 0.5;
    }
    let least = (metrics::BOOKMARKS_MIN / room).min(0.5);
    let f = (pointer - top - metrics::GRIP / 2.0) / room;
    clamp_split(f64::from(f.clamp(least, 1.0 - least)))
}

/// The pointer to give [`bookmarks_split_at`] when the Files view is above the other half: the
/// other half is measured from the bottom of the stack (`top` + `height`) instead of the top, to
/// the divider's top edge as in the other order.
pub fn mirrored_pointer(pointer: f32, top: f32, height: f32) -> f32 {
    2.0 * top + sane(height) - pointer - metrics::GRIP
}

/// An entry of the menu of a rail icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    ShowAlone,
    /// Show it as the second view, under this shown one.
    ShowBelow(View),
    Hide,
}

/// Bookmarks and Recent together are the one list with its Recent section, whichever is first.
fn draws_as_one(a: View, b: View) -> bool {
    matches!(
        (a, b),
        (View::Bookmarks, View::Recent) | (View::Recent, View::Bookmarks)
    )
}

/// The entries of the menu of the icon of `v`, in order. Transfers has one like the others.
pub fn menu_choices(s: RailState, v: View) -> Vec<Choice> {
    let mut out = Vec::new();
    if !(s.open && s.mode == PanelMode::alone(v)) {
        out.push(Choice::ShowAlone);
    }
    if s.open {
        for o in s.mode.views() {
            // Not offered when it would change nothing: `v` is already below `o`, or the two
            // draw the same (Bookmarks with Recent is the one list).
            if o != v && choose(s, v, Choice::ShowBelow(o)) != s && !draws_as_one(o, v) {
                out.push(Choice::ShowBelow(o));
            }
        }
    }
    if s.is_shown(v) {
        out.push(Choice::Hide);
    }
    out
}

/// What a choice from that menu does (a choice that no longer applies changes nothing).
pub fn choose(s: RailState, v: View, c: Choice) -> RailState {
    match c {
        Choice::ShowAlone => s.with(PanelMode::alone(v)),
        Choice::ShowBelow(o) if s.is_shown(o) && o != v => s.with(PanelMode::pair(o, v)),
        Choice::ShowBelow(_) => s,
        Choice::Hide => s.hide(v),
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
            mode: PanelMode::BOOKMARKS,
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
            mode: PanelMode::from_stored(
                get_str(keys::VIEWS).as_deref(),
                get_str(keys::MODE).as_deref(),
            )
            .unwrap_or(d.mode),
            split: get_f64(keys::SPLIT).map_or(d.split, |f| unit(f as f32)),
            side: get_str(keys::SIDE).map_or(d.side, |s| FilesSide::parse(&s)),
            files_split: get_f64(keys::FILES_SPLIT).map_or(d.files_split, clamp_split),
            sbs_split: get_f64(keys::SBS_SPLIT).map_or(d.sbs_split, clamp_split),
            arrange: get_str(keys::ARRANGE).map_or(d.arrange, |s| Arrange::parse(&s)),
        }
    }

    /// The values as the settings store them.
    pub fn to_settings(self) -> [(&'static str, serde_json::Value); 7] {
        [
            (keys::MODE, self.mode.as_str().into()),
            (keys::VIEWS, self.mode.to_list().into()),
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
        panel.mode = PanelMode::pair(panel.mode.first(), View::Files);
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
        assert_eq!(PanelMode::parse(""), PanelMode::BOOKMARKS);
        assert_eq!(PanelMode::parse("Files"), PanelMode::BOOKMARKS);
        assert_eq!(PanelMode::parse("rail"), PanelMode::BOOKMARKS);
        for s in FilesSide::ALL {
            assert_eq!(FilesSide::parse(s.as_str()), s);
        }
        assert_eq!(FilesSide::parse("x"), FilesSide::Remote);
    }

    #[test]
    fn what_each_mode_shows() {
        assert!(PanelMode::BOOKMARKS.shows_bookmarks() && !PanelMode::BOOKMARKS.shows_files());
        assert!(!PanelMode::FILES.shows_bookmarks() && PanelMode::FILES.shows_files());
        assert!(
            PanelMode::BOOKMARKS_FILES.shows_bookmarks()
                && PanelMode::BOOKMARKS_FILES.shows_files()
        );
        assert!(
            PanelMode::QUICK_COMMANDS.shows_quick_commands()
                && !PanelMode::QUICK_COMMANDS.shows_bookmarks()
                && !PanelMode::QUICK_COMMANDS.shows_files()
        );
        assert!(FilesSide::Local.shows_local() && !FilesSide::Local.shows_remote());
        assert!(!FilesSide::Remote.shows_local() && FilesSide::Remote.shows_remote());
        assert!(FilesSide::Both.shows_local() && FilesSide::Both.shows_remote());
    }

    #[test]
    fn every_rail_icon_has_a_distinct_name() {
        let mut seen = std::collections::HashSet::new();
        for v in View::RAIL {
            assert!(v.label().chars().all(|c| c.is_alphabetic() || c == ' '));
            assert!(seen.insert(v.label()));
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
            mode: PanelMode::BOOKMARKS_FILES,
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

    /// The panel in a window `h` logical px high (the tab bar is 30; the rail has no height of
    /// its own to take off: it stands beside the panel).
    fn panel_h(window_h: f32) -> f32 {
        window_h - 30.0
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
            for mode in [PanelMode::FILES, PanelMode::BOOKMARKS_FILES] {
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
            let p = plan(&input(win, PanelMode::BOOKMARKS_FILES, FilesSide::Both));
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
        let mut i = input(
            (1333.0, 853.0),
            PanelMode::BOOKMARKS_FILES,
            FilesSide::Remote,
        );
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
        let mut i = input((800.0, 360.0), PanelMode::BOOKMARKS_FILES, FilesSide::Both);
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
        let mut i = input((1333.0, 853.0), PanelMode::FILES, FilesSide::Both);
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
        let mut i = input((1333.0, 853.0), PanelMode::FILES, FilesSide::Both);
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
            let mut i = input((0.0, 0.0), PanelMode::BOOKMARKS_FILES, FilesSide::Both);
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
        assert_eq!(wild.mode, PanelMode::BOOKMARKS);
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
            mode: PanelMode::BOOKMARKS_FILES,
            ..PanelState::default()
        };
        let (first, saved_mode, saved_side) =
            on_reload(None, stored, 1, 0, 0).expect("the first read applies");
        assert_eq!(
            (first.mode, saved_mode, saved_side),
            (
                PanelMode::BOOKMARKS_FILES,
                PanelMode::BOOKMARKS_FILES,
                FilesSide::Remote
            )
        );
        let clicked = PanelState {
            mode: PanelMode::FILES,
            ..first
        };
        // The click was written when read 5 was the latest started: reads up to 5 are stale.
        assert_eq!(
            on_reload(
                Some((clicked, PanelMode::FILES, saved_side)),
                stored,
                5,
                5,
                0
            ),
            None
        );
        assert_eq!(
            on_reload(
                Some((clicked, PanelMode::FILES, saved_side)),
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
                Some((clicked, PanelMode::FILES, saved_side)),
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
            Some((clicked, PanelMode::FILES, FilesSide::Remote)),
            imported,
            6,
            5,
            0,
        )
        .expect("applies");
        assert_eq!(
            (s.mode, s.side, saved_mode, saved_side),
            (
                PanelMode::BOOKMARKS_FILES,
                FilesSide::Local,
                PanelMode::BOOKMARKS_FILES,
                FilesSide::Local
            )
        );
    }

    #[test]
    fn a_mode_or_side_shown_for_now_survives_a_reload_of_the_same_choice() {
        let stored = PanelState {
            mode: PanelMode::BOOKMARKS,
            side: FilesSide::Local,
            ..PanelState::default()
        };
        let (now, prefer_bookmarks, opened_sidebar) = reveal_dock_files_state(stored, false, false);
        assert_eq!(now.mode, PanelMode::BOOKMARKS_FILES);
        assert_eq!(now.side, FilesSide::Both);
        assert!(!prefer_bookmarks);
        assert!(opened_sidebar);

        // Reloading the same stored settings preserves the transient reveal without clobbering
        // saved mode or saved side.
        let (reloaded, saved_mode, saved_side) = on_reload(
            Some((now, PanelMode::BOOKMARKS, FilesSide::Local)),
            stored,
            9,
            1,
            0,
        )
        .expect("applies");
        assert_eq!(reloaded.mode, PanelMode::BOOKMARKS_FILES);
        assert_eq!(reloaded.side, FilesSide::Both);
        assert_eq!(saved_mode, PanelMode::BOOKMARKS);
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
        let mut i = input(
            (1366.0, 768.0),
            PanelMode::BOOKMARKS_FILES,
            FilesSide::Remote,
        );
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
                let mut i = input(win, PanelMode::BOOKMARKS_FILES, FilesSide::Both);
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

    // ------------------------------------------------------------ the rail

    use View::{Bookmarks, Files, QuickCommands, Recent, Transfers};

    fn rs(mode: PanelMode, open: bool) -> RailState {
        RailState { mode, open }
    }

    fn panel(p: RailState) -> RailState {
        p
    }

    #[test]
    fn the_rail_lists_the_five_icons_in_order_and_every_one_is_a_panel_view() {
        assert_eq!(
            View::RAIL,
            [Bookmarks, Files, Recent, Transfers, QuickCommands]
        );
        for v in View::RAIL {
            assert_eq!(View::parse_key(v.key()), Some(v));
        }
        // It is stored and shown like the others.
        assert_eq!(View::parse_key("transfers"), Some(Transfers));
        assert_eq!(PanelMode::alone(Transfers).first(), Transfers);
        assert_eq!(PanelMode::pair(Transfers, Files).second(), Some(Files));
        assert_eq!(PanelMode::alone(Transfers).slots(), vec![Slot::Transfers]);
        assert!(PanelMode::alone(Transfers).shows_other());
        assert_eq!(PanelMode::pair(Files, Files), PanelMode::FILES);
    }

    #[test]
    fn a_click_shows_the_view_alone_and_opens_a_collapsed_panel() {
        let s = rs(PanelMode::BOOKMARKS_FILES, true);
        assert_eq!(panel(click(s, Recent)), rs(PanelMode::alone(Recent), true));
        // Collapsed: a view that was in the panel brings the panel back as it was (the pair);
        // any other view opens alone.
        let c = rs(PanelMode::BOOKMARKS_FILES, false);
        assert_eq!(panel(click(c, Files)), rs(PanelMode::BOOKMARKS_FILES, true));
        assert_eq!(
            panel(click(c, Bookmarks)),
            rs(PanelMode::BOOKMARKS_FILES, true)
        );
        assert_eq!(panel(click(c, Recent)), rs(PanelMode::RECENT, true));
    }

    #[test]
    fn a_click_on_the_only_shown_view_collapses_and_keeps_it_for_next_time() {
        let s = rs(PanelMode::FILES, true);
        let c = panel(click(s, Files));
        assert_eq!(c, rs(PanelMode::FILES, false));
        // Click again: back, the same view.
        assert_eq!(panel(click(c, Files)), rs(PanelMode::FILES, true));
        // In a pair, a plain click on one shows it alone (not a collapse).
        let pair = rs(PanelMode::BOOKMARKS_FILES, true);
        assert_eq!(panel(click(pair, Files)), rs(PanelMode::FILES, true));
    }

    #[test]
    fn transfers_is_shown_clicked_stacked_and_hidden_like_any_other_view() {
        let s = rs(PanelMode::FILES, true);
        assert_eq!(click(s, Transfers), rs(PanelMode::alone(Transfers), true));
        assert_eq!(
            ctrl_click(s, Transfers),
            rs(PanelMode::pair(Files, Transfers), true)
        );
        // Clicked while it is the only view: the panel collapses; again, it is back.
        let only = rs(PanelMode::alone(Transfers), true);
        assert_eq!(
            click(only, Transfers),
            rs(PanelMode::alone(Transfers), false)
        );
        assert_eq!(
            click(rs(PanelMode::alone(Transfers), false), Transfers),
            only
        );
        assert_eq!(
            menu_choices(s, Transfers),
            vec![Choice::ShowAlone, Choice::ShowBelow(Files)]
        );
        assert_eq!(
            choose(s, Transfers, Choice::ShowAlone),
            rs(PanelMode::alone(Transfers), true)
        );
        let both = rs(PanelMode::pair(Files, Transfers), true);
        assert_eq!(
            choose(both, Transfers, Choice::Hide),
            rs(PanelMode::FILES, true)
        );
    }

    #[test]
    fn ctrl_click_stacks_a_second_view_under_the_first_and_never_a_third() {
        let one = rs(PanelMode::BOOKMARKS, true);
        let two = panel(ctrl_click(one, Files));
        assert_eq!(two, rs(PanelMode::BOOKMARKS_FILES, true));
        // A third replaces the second.
        let three = panel(ctrl_click(two, QuickCommands));
        assert_eq!(three, rs(PanelMode::pair(Bookmarks, QuickCommands), true));
        assert_eq!(three.mode.views().count(), 2);
        // A shown view in a pair is hidden; the other stays alone.
        assert_eq!(
            panel(ctrl_click(two, Files)),
            rs(PanelMode::BOOKMARKS, true)
        );
        assert_eq!(
            panel(ctrl_click(two, Bookmarks)),
            rs(PanelMode::FILES, true)
        );
        // Alone, it collapses like a plain click.
        assert_eq!(
            panel(ctrl_click(one, Bookmarks)),
            rs(PanelMode::BOOKMARKS, false)
        );
        // Collapsed: it opens that view alone.
        let c = rs(PanelMode::BOOKMARKS_FILES, false);
        assert_eq!(panel(ctrl_click(c, Recent)), rs(PanelMode::RECENT, true));
    }

    #[test]
    fn the_menu_offers_what_applies() {
        let files = rs(PanelMode::FILES, true);
        assert_eq!(
            menu_choices(files, Recent),
            vec![Choice::ShowAlone, Choice::ShowBelow(Files)]
        );
        assert_eq!(menu_choices(files, Files), vec![Choice::Hide]);
        let pair = rs(PanelMode::BOOKMARKS_FILES, true);
        // Files is below the bookmarks already: "Show below Bookmarks" would change nothing.
        assert_eq!(
            menu_choices(pair, Files),
            vec![Choice::ShowAlone, Choice::Hide]
        );
        // The bookmarks can go below Files (a reorder).
        assert_eq!(
            menu_choices(pair, Bookmarks),
            vec![Choice::ShowAlone, Choice::ShowBelow(Files), Choice::Hide]
        );
        // Recent below Bookmarks draws the same as Bookmarks alone: not offered.
        assert_eq!(
            menu_choices(pair, Recent),
            vec![Choice::ShowAlone, Choice::ShowBelow(Files)]
        );
        assert_eq!(
            menu_choices(rs(PanelMode::BOOKMARKS, true), Recent),
            vec![Choice::ShowAlone]
        );
        // Collapsed: nothing is below anything; hide has nothing to hide.
        let c = rs(PanelMode::FILES, false);
        assert_eq!(menu_choices(c, Files), vec![Choice::ShowAlone]);
    }

    #[test]
    fn the_quick_commands_shortcut_works_on_pairs_and_remembers_only_the_alone_case() {
        let qc = QuickCommands;
        let prev = PanelMode::BOOKMARKS;
        // From another mode: the drawer alone, and that mode is remembered.
        let (s, p) = quick_toggle(
            rs(PanelMode::BOOKMARKS_FILES, true),
            PanelMode::BOOKMARKS_FILES,
            prev,
        );
        assert_eq!(
            (s, p),
            (
                rs(PanelMode::QUICK_COMMANDS, true),
                PanelMode::BOOKMARKS_FILES
            )
        );
        // Alone: back to what it replaced.
        let (s2, _) = quick_toggle(s, PanelMode::BOOKMARKS_FILES, p);
        assert_eq!(s2, rs(PanelMode::BOOKMARKS_FILES, true));
        // Alone with a remembered mode that has it too: the bookmark list.
        let (s3, _) = quick_toggle(
            rs(PanelMode::QUICK_COMMANDS, true),
            PanelMode::QUICK_COMMANDS,
            PanelMode::QUICK_COMMANDS,
        );
        assert_eq!(s3.mode, PanelMode::BOOKMARKS);
        // In a pair: only the drawer goes; the other view stays; the remembered mode is kept.
        let pair = rs(PanelMode::pair(Files, qc), true);
        let (s4, p4) = quick_toggle(pair, pair.mode, PanelMode::RECENT);
        assert_eq!((s4, p4), (rs(PanelMode::FILES, true), PanelMode::RECENT));
        let pair2 = rs(PanelMode::pair(qc, Recent), true);
        assert_eq!(
            quick_toggle(pair2, pair2.mode, prev).0,
            rs(PanelMode::RECENT, true)
        );
        // Collapsed with the drawer in a pair: the panel opens as it was.
        let (s5, p5) = quick_toggle(
            rs(PanelMode::pair(Files, qc), false),
            PanelMode::pair(Files, qc),
            prev,
        );
        assert_eq!((s5, p5), (rs(PanelMode::pair(Files, qc), true), prev));
    }

    #[test]
    fn the_quick_commands_shortcut_remembers_the_saved_mode_not_a_transient_reveal() {
        // Saved: Bookmarks. A drop revealed Files for now, so the panel shows Bookmarks + Files.
        let shown = PanelMode::BOOKMARKS_FILES;
        let saved = PanelMode::BOOKMARKS;
        let (s, p) = quick_toggle(rs(shown, true), saved, PanelMode::BOOKMARKS);
        assert_eq!(s, rs(PanelMode::QUICK_COMMANDS, true));
        assert_eq!(p, saved, "the mode to come back to is the saved one");
        // Toggled off again: the saved choice is what is restored.
        let (s2, _) = quick_toggle(s, saved, p);
        assert_eq!(s2.mode, saved);
    }

    #[test]
    fn the_quick_commands_shortcut_keeps_the_pick_made_before_the_drawer() {
        // Saved: Recent. The drawer goes up (the drawer alone is stored as the mode).
        let (s, prev) = quick_toggle(
            rs(PanelMode::RECENT, true),
            PanelMode::RECENT,
            PanelMode::RECENT,
        );
        assert_eq!(
            (s.mode, prev),
            (PanelMode::QUICK_COMMANDS, PanelMode::RECENT)
        );
        let saved = PanelMode::QUICK_COMMANDS;
        // A transient reveal hides the drawer for now (Bookmarks shown, saved still the drawer).
        let shown = rs(PanelMode::BOOKMARKS, true);
        // Toggled on: the mode it replaces is still the pick made before, not the stored drawer.
        let (s, prev) = quick_toggle(shown, saved, prev);
        assert_eq!(
            (s.mode, prev),
            (PanelMode::QUICK_COMMANDS, PanelMode::RECENT)
        );
        // Toggled off: back to Recent, and that is what is saved.
        let (s, prev) = quick_toggle(s, saved, prev);
        assert_eq!(s.mode, PanelMode::RECENT);
        assert_eq!(
            quick_saved_after_toggle_off(saved, s.mode, prev),
            PanelMode::RECENT
        );
    }

    #[test]
    fn toggling_the_drawer_off_saves_the_pick_before_it_not_a_transient_reveal() {
        let qc = QuickCommands;
        let prev = PanelMode::RECENT;
        // The drawer alone was saved; Files was revealed beside it, then the drawer is hidden.
        assert_eq!(
            quick_saved_after_toggle_off(PanelMode::QUICK_COMMANDS, PanelMode::FILES, prev),
            prev
        );
        // A pair the user chose (Files + the drawer) keeps what is left of it.
        assert_eq!(
            quick_saved_after_toggle_off(PanelMode::pair(Files, qc), PanelMode::FILES, prev),
            PanelMode::FILES
        );
        // Drawer alone with a remembered mode that has the drawer too: the bookmark list.
        assert_eq!(
            quick_saved_after_toggle_off(
                PanelMode::QUICK_COMMANDS,
                PanelMode::BOOKMARKS,
                PanelMode::QUICK_COMMANDS
            ),
            PanelMode::BOOKMARKS
        );
    }

    #[test]
    fn dragging_a_divider_between_two_plain_views_gives_the_height_under_the_pointer() {
        let (top, height) = (60.0, 600.0);
        let room = height - metrics::GRIP;
        for above in [150.0, 240.0, 400.0] {
            // The divider's middle is `above` + half a grip from the top.
            let y = top + above + metrics::GRIP / 2.0;
            let f = pair_split_at(y, top, height);
            let (a, b) = pair_sizes(height, f);
            // Not exact where the 15% / 85% limits of a stored split cut it.
            if (above / room) > MIN_SPLIT && (above / room) < MAX_SPLIT {
                assert!((a - above).abs() < 0.01, "{above}: {a}");
            }
            assert!((a + b + metrics::GRIP - height).abs() < 0.01);
        }
        // Far past either end: each view keeps its least height, no dead zone beyond it.
        let (a, b) = pair_sizes(height, pair_split_at(top - 500.0, top, height));
        assert!(a >= metrics::BOOKMARKS_MIN - 0.01 && b >= metrics::BOOKMARKS_MIN);
        let (a, b) = pair_sizes(height, pair_split_at(top + 5000.0, top, height));
        assert!(b >= metrics::BOOKMARKS_MIN - 0.01 && a >= metrics::BOOKMARKS_MIN);
        // Nonsense is the middle.
        assert_eq!(pair_split_at(f32::NAN, 0.0, 600.0), 0.5);
        assert_eq!(pair_split_at(10.0, 0.0, 0.0), 0.5);
    }

    #[test]
    fn with_the_files_view_on_top_the_other_half_is_measured_from_the_bottom() {
        let mut i = input(
            (1280.0, 720.0),
            PanelMode::pair(Files, Recent),
            FilesSide::Remote,
        );
        i.bookmarks_content = 100_000.0;
        let top = 30.0;
        let h = i.height;
        // The other half is `b` high at the bottom; its divider's top edge is at
        // top + h - b - GRIP.
        for b in [150.0, 220.0] {
            let divider_top = top + h - b - metrics::GRIP;
            let f = bookmarks_split_at(mirrored_pointer(divider_top, top, h), top, &i);
            let drawn = plan(&DockInput {
                state: PanelState {
                    split: f,
                    ..i.state
                },
                bookmarks_content: 100_000.0,
                ..i
            })
            .bookmarks
            .size();
            assert!((drawn - b).abs() < 0.5, "{b}: {drawn}");
        }
    }

    #[test]
    fn a_collapsed_pair_comes_back_when_one_of_its_icons_is_clicked() {
        let c = rs(PanelMode::pair(Recent, Files), false);
        assert_eq!(
            panel(click(c, Recent)),
            rs(PanelMode::pair(Recent, Files), true)
        );
        assert_eq!(
            panel(ctrl_click(c, Files)),
            rs(PanelMode::pair(Recent, Files), true)
        );
        assert_eq!(
            panel(click(c, QuickCommands)),
            rs(PanelMode::QUICK_COMMANDS, true)
        );
    }

    #[test]
    fn menu_choices_change_the_stack() {
        let files = rs(PanelMode::FILES, true);
        assert_eq!(
            choose(files, Recent, Choice::ShowBelow(Files)),
            rs(PanelMode::pair(Files, Recent), true)
        );
        assert_eq!(
            choose(files, Recent, Choice::ShowAlone),
            rs(PanelMode::RECENT, true)
        );
        // Reorder inside a pair.
        let pair = rs(PanelMode::BOOKMARKS_FILES, true);
        assert_eq!(choose(pair, Files, Choice::ShowBelow(Bookmarks)), pair);
        assert_eq!(
            choose(pair, Bookmarks, Choice::ShowBelow(Files)),
            rs(PanelMode::pair(Files, Bookmarks), true)
        );
        assert_eq!(
            choose(pair, Files, Choice::Hide),
            rs(PanelMode::BOOKMARKS, true)
        );
        assert_eq!(
            choose(files, Files, Choice::Hide),
            rs(PanelMode::FILES, false)
        );
        // "Below X" where X is not shown (the panel changed while the menu was open): nothing.
        assert_eq!(choose(files, Recent, Choice::ShowBelow(Bookmarks)), files);
        // Hiding a view that is not shown changes nothing.
        assert_eq!(choose(files, Recent, Choice::Hide), files);
    }

    #[test]
    fn what_is_drawn_for_each_mode() {
        use SidebarPart as P;
        assert_eq!(
            PanelMode::BOOKMARKS.slots(),
            vec![Slot::Sidebar(P::Bookmarks)]
        );
        assert_eq!(PanelMode::RECENT.slots(), vec![Slot::Sidebar(P::Recent)]);
        assert_eq!(PanelMode::QUICK_COMMANDS.slots(), vec![Slot::Quick]);
        assert_eq!(
            PanelMode::BOOKMARKS_FILES.slots(),
            vec![Slot::Sidebar(P::Bookmarks), Slot::Files]
        );
        assert_eq!(
            PanelMode::pair(Files, Recent).slots(),
            vec![Slot::Files, Slot::Sidebar(P::Recent)]
        );
        // Bookmarks with Recent is the one list with its Recent section.
        assert_eq!(
            PanelMode::pair(Recent, Bookmarks).slots(),
            vec![Slot::Sidebar(P::Full)]
        );
        assert_eq!(
            PanelMode::pair(QuickCommands, Recent).slots(),
            vec![Slot::Quick, Slot::Sidebar(P::Recent)]
        );
    }

    #[test]
    fn the_panel_edge_drag_does_not_count_the_rail_in_the_width() {
        // The pointer on the edge of a 260 px panel: rail + 260.
        assert_eq!(
            panel_width_at(metrics::RAIL_W + 260.0, 1200.0, 180.0),
            260.0
        );
        // Never narrower than the minimum, never more than half of what is left of the window.
        assert_eq!(panel_width_at(0.0, 1200.0, 180.0), 180.0);
        assert_eq!(
            panel_width_at(5000.0, 1000.0, 180.0),
            (1000.0 - metrics::RAIL_W) * 0.5
        );
        // The content keeps its least width beside the rail and the panel.
        let w = panel_width_at(900.0, 400.0, 180.0);
        assert!(w + metrics::RAIL_W + crate::ui::split::MIN_CONTENT <= 400.0 + 1e-3 || w <= 180.0);
    }

    #[test]
    fn two_views_that_are_not_the_files_view_share_the_panel() {
        let (a, b) = pair_sizes(600.0, 0.4);
        assert!((a + b + metrics::GRIP - 600.0).abs() < 0.01);
        assert!(a >= metrics::BOOKMARKS_MIN && b >= metrics::BOOKMARKS_MIN);
        // A panel too short for two minimums still adds up and is never negative.
        let (a, b) = pair_sizes(120.0, 0.5);
        assert!(a >= 0.0 && b >= 0.0 && a + b <= 120.0);
        let (a, b) = pair_sizes(f32::NAN, f32::NAN);
        assert!(a >= 0.0 && b >= 0.0);
    }

    #[test]
    fn the_docked_plan_works_for_recent_or_the_drawer_above_or_below_the_files() {
        for other in [Bookmarks, Recent, QuickCommands] {
            let mut i = input(
                (1280.0, 720.0),
                PanelMode::pair(other, Files),
                FilesSide::Remote,
            );
            let p = plan(&i);
            assert!(p.bookmarks.is_shown() && p.files.is_shown(), "{other:?}");
            i.state.mode = PanelMode::alone(other);
            let p = plan(&i);
            assert!(
                p.bookmarks.is_shown() && p.files == Part::Hidden,
                "{other:?}"
            );
        }
    }

    #[test]
    fn the_stored_views_round_trip_and_old_settings_still_read() {
        for mode in [
            PanelMode::BOOKMARKS,
            PanelMode::FILES,
            PanelMode::RECENT,
            PanelMode::QUICK_COMMANDS,
            PanelMode::BOOKMARKS_FILES,
            PanelMode::pair(Recent, Files),
            PanelMode::pair(Files, QuickCommands),
        ] {
            assert_eq!(PanelMode::parse_list(&mode.to_list()), Some(mode));
            let s = PanelState {
                mode,
                ..PanelState::default()
            };
            let stored: std::collections::HashMap<&str, serde_json::Value> =
                s.to_settings().into_iter().collect();
            let back = PanelState::from_settings(
                |k| stored.get(k).and_then(|v| v.as_str()).map(str::to_string),
                |k| stored.get(k).and_then(|v| v.as_f64()),
            );
            assert_eq!(back.mode, mode);
        }
        // The old key is written too, as the nearest old value.
        let both = PanelState {
            mode: PanelMode::BOOKMARKS_FILES,
            ..PanelState::default()
        };
        assert!(
            both.to_settings()
                .iter()
                .any(|(k, v)| *k == keys::MODE && v == "both")
        );
        assert_eq!(PanelMode::pair(Recent, Files).as_str(), "files");
        assert_eq!(PanelMode::RECENT.as_str(), "bookmarks");
    }

    #[test]
    fn a_settings_file_with_only_the_old_value_keeps_its_layout() {
        for (old, want) in [
            ("bookmarks", PanelMode::BOOKMARKS),
            ("files", PanelMode::FILES),
            ("both", PanelMode::BOOKMARKS_FILES),
            ("quick_commands", PanelMode::QUICK_COMMANDS),
            // Unknown falls back to the bookmark list.
            ("rail", PanelMode::BOOKMARKS),
            ("", PanelMode::BOOKMARKS),
        ] {
            let st =
                PanelState::from_settings(|k| (k == keys::MODE).then(|| old.to_string()), |_| None);
            assert_eq!(st.mode, want, "old value {old:?}");
        }
        // Neither key: the default.
        assert_eq!(
            PanelState::from_settings(|_| None, |_| None).mode,
            PanelMode::BOOKMARKS
        );
    }

    #[test]
    fn the_new_list_wins_over_the_old_value_and_junk_in_it_is_skipped() {
        let read = |views: &str, old: Option<&str>| {
            PanelState::from_settings(
                |k| match k {
                    k if k == keys::VIEWS => Some(views.to_string()),
                    k if k == keys::MODE => old.map(str::to_string),
                    _ => None,
                },
                |_| None,
            )
            .mode
        };
        assert_eq!(
            read("recent,files", Some("files")),
            PanelMode::pair(Recent, Files)
        );
        // A list that does not match the old word (only the old key was changed since): the old
        // word is the later choice.
        assert_eq!(
            read("recent,files", Some("bookmarks")),
            PanelMode::BOOKMARKS
        );
        assert_eq!(read("bookmarks,files", Some("files")), PanelMode::FILES);
        assert_eq!(
            read("quick_commands", Some("both")),
            PanelMode::BOOKMARKS_FILES
        );
        // An unknown old word never overrides a good list.
        assert_eq!(
            read("recent,files", Some("rail")),
            PanelMode::pair(Recent, Files)
        );
        assert_eq!(
            read(" files , bogus , recent ", None),
            PanelMode::pair(Files, Recent)
        );
        // Three or repeats: the first two different ones.
        assert_eq!(
            read("files,files,recent,bookmarks", None),
            PanelMode::pair(Files, Recent)
        );
        // Transfers is storable.
        assert_eq!(
            read("transfers,files", None),
            PanelMode::pair(Transfers, Files)
        );
        assert_eq!(
            PanelMode::pair(Transfers, Files).to_list(),
            "transfers,files"
        );
        // Nothing usable in the list: the old value, then the bookmark list.
        assert_eq!(read("nonsense", Some("both")), PanelMode::BOOKMARKS_FILES);
        assert_eq!(read("", None), PanelMode::BOOKMARKS);
        assert_eq!(read("transfers", None), PanelMode::alone(Transfers));
        // The old key is written with it as the bookmark list: the list still wins.
        assert_eq!(
            PanelMode::from_stored(Some("transfers"), Some("bookmarks")),
            Some(PanelMode::alone(Transfers))
        );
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

    #[test]
    fn the_transfers_view_is_kept_only_while_it_is_on_screen() {
        use View::{Files, Transfers};
        let alone = PanelMode::alone(Transfers);
        let pair = PanelMode::pair(Files, Transfers);
        // Needed: the panel is open, shows it, and it is not folded to a bar.
        assert!(transfers_panel_needed(true, alone, false));
        assert!(transfers_panel_needed(true, pair, false));
        // Collapsed panel, folded half, or another view: not needed (its refresh stops).
        assert!(!transfers_panel_needed(false, alone, false));
        assert!(!transfers_panel_needed(true, pair, true));
        assert!(!transfers_panel_needed(true, PanelMode::FILES, false));
        assert!(!transfers_panel_needed(true, PanelMode::BOOKMARKS, false));
    }

    #[test]
    fn the_transfers_action_shows_and_hides_the_view() {
        use View::{Files, Transfers};
        let rs = |mode, open| RailState { mode, open };
        // Not shown: it is shown alone and the panel opens.
        let s = rs(PanelMode::FILES, true);
        assert_eq!(transfers_toggle(s), rs(PanelMode::alone(Transfers), true));
        assert_eq!(
            transfers_toggle(rs(PanelMode::FILES, false)),
            rs(PanelMode::alone(Transfers), true)
        );
        // Collapsed with it in the panel: the panel opens as it was.
        let kept = rs(PanelMode::pair(Files, Transfers), false);
        assert_eq!(
            transfers_toggle(kept),
            rs(PanelMode::pair(Files, Transfers), true)
        );
        // Shown: hidden (the other view of a pair stays; alone it collapses the panel).
        let both = rs(PanelMode::pair(Files, Transfers), true);
        assert_eq!(transfers_toggle(both), rs(PanelMode::FILES, true));
        let only = rs(PanelMode::alone(Transfers), true);
        assert_eq!(
            transfers_toggle(only),
            rs(PanelMode::alone(Transfers), false)
        );
    }
}
