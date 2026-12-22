//! The left panel's state and decisions, as plain data (the window side is `root/left.rs`).
//!
//! The panel under the tab bar shows up to two views, one above the other with a draggable
//! divider: the bookmark list, the Server view (the remote browser for the host of the active
//! SSH tab), the This computer view (the local browser), the Recent section, the History view
//! (the old Transfers view) and the Quick commands drawer (the icon rail picks them). With
//! Server and This computer shown together the two browsers share one files area, stacked or
//! side by side ([`Arrange`]), with one toolbar: the layout drag and drop between them needs.
//!
//! Each view can be docked on the left or the right side of the window ([`Side`], [`Sides`]):
//! each side shows nothing, one place or two (stacked or side by side, [`Arrange`]), and a view is
//! on one side at most. A place
//! holds one view, or several of one [`Family`] as tabs with one drawn ([`PanelMode`]). The rail
//! stays at the left edge; a click shows or hides a view where it was last, a drag of its icon
//! (or of its tab) places it ([`place`], [`Zone`]). The rail's Files icon ([`Icon::Files`])
//! stands for the three file views (This computer, Server, History) and shows, hides and moves
//! them as one place ([`files_click`], [`files_place`]). [`PanelState`] is the layout of one
//! side, what [`plan`] is made from; [`Docking`] is what both sides remember.
//!
//! Everything here is decided from facts the root gathers; nothing is remembered between calls
//! except what is written to the settings ([`Docking::to_settings`]).

use crate::files_toggle::HostKey;

/// Settings keys (all in the store's `extra`, next to the sidebar's width).
pub mod keys {
    /// The old single word ("bookmarks", "files", "both", "quick_commands"): still read, and
    /// still written (the nearest old value) so an older version keeps a sensible layout.
    pub const MODE: &str = "ui.left_panel";
    /// The views of the left side, top to bottom, as a comma list ("bookmarks,files"). Wins over
    /// `MODE`. An empty list with no `MODE`: the left side shows nothing (`MODE` is removed then).
    pub const VIEWS: &str = "ui.left_views";
    pub const SPLIT: &str = "ui.left_split";
    /// The views of the right side, in the same form (missing or empty: nothing there).
    pub const RIGHT_VIEWS: &str = "ui.right_views";
    /// The right side's divider: the upper view's share, as `SPLIT` is for the left.
    pub const RIGHT_SPLIT: &str = "ui.right_split";
    /// The right side's width (the left one's is `ui.sidebar_width`).
    pub const RIGHT_WIDTH: &str = "ui.right_width";
    /// The views each in a window of their own, as a comma list (missing or empty: none). A
    /// view listed here and on a side is docked (its window is not opened). Written with the
    /// sides, in one transaction, so a view is never saved in both places.
    pub const VIEW_WINDOWS: &str = "ui.view_windows";
    /// Where each view's own window was last ("files=x,y,w,h;transfers=..."). Written on its
    /// own when a window moves; only read when a window opens (`view_window::Remembered`).
    pub const VIEW_WINDOW_BOUNDS: &str = "ui.view_window_bounds";
    /// Retired: the old Remote / Local / Both switch of the single Files view. Only read, to
    /// move an old layout to the Server and This computer views ([`migrate_side`]); every save
    /// of the panel removes it, so the move happens once.
    pub const SIDE: &str = "ui.files_side";
    /// The upper browser's share of the height when Server and This computer are stacked.
    pub const FILES_SPLIT: &str = "ui.files_split";
    /// The left browser's share of the width when they are side by side.
    pub const SBS_SPLIT: &str = "ui.files_split_side_by_side";
    /// The browser pair's own arrangement ("stacked" or "side_by_side"; [`Docking::pair_arrange`]),
    /// the key the versions before per-side arrangements read for Server and This computer. Kept
    /// while the two are apart; read for the side that holds the two when that side's own key
    /// does not count ([`side_arrange`]).
    pub const ARRANGE: &str = "ui.files_arrange";
    /// How the left side's two places sit (any two places; the owner's design, step 4), with
    /// the side's list of places it was chosen for: "side_by_side:bookmarks,files". It counts
    /// only while the side holds those places ([`side_arrange`]; a bare "stacked" or
    /// "side_by_side", as typed by hand, counts for any). Otherwise see `ARRANGE`.
    pub const LEFT_ARRANGE: &str = "ui.left_arrange";
    pub const RIGHT_ARRANGE: &str = "ui.right_arrange";
    /// The left place's share of the width when two places that are not the browser pair sit
    /// side by side on the left side (the browser pair keeps `SBS_SPLIT`).
    pub const BESIDE_SPLIT: &str = "ui.left_beside_split";
    pub const RIGHT_BESIDE_SPLIT: &str = "ui.right_beside_split";
    /// The views of the bottom dock, left to right, in the form of `VIEWS` (missing or empty:
    /// nothing there; every layout saved before the bottom dock reads so). Its places always sit
    /// side by side, so it has no arrangement key.
    pub const BOTTOM_VIEWS: &str = "ui.bottom_views";
    /// The bottom dock's left place's share of the window width (its two places side by side;
    /// Server with This computer keep `SBS_SPLIT`).
    pub const BOTTOM_BESIDE_SPLIT: &str = "ui.bottom_beside_split";
    /// The bottom dock's divider when its two places are drawn one above the other (side by
    /// side refused in a narrow window): the upper one's share, as `SPLIT` is for the left.
    pub const BOTTOM_SPLIT: &str = "ui.bottom_split";
    /// The bottom dock's height in logical pixels ([`super::bottom_height`] fits it to the
    /// window). Written on its own when its grip is let go, as the sides' widths are.
    pub const BOTTOM_HEIGHT: &str = "ui.bottom_height";
    /// The docked remote browser follows the active SSH terminal's folder (a plain bool, off by
    /// default; kept apart from `PanelState` so a settings reload cannot disturb the panel).
    pub const FOLLOW: &str = "ui.files_follow_terminal";
    /// What the panel remembers besides the sides ([`super::PanelMemory`]): a compact versioned
    /// word, machine-local like the other panel keys. Written in the same update as the sides.
    pub const MEMORY: &str = "ui.panel_memory";
}

/// How the two places of a side are laid out (part of [`PanelMode`], so it always speaks of the
/// two places the side holds). With Server and This computer as the two places it is the files
/// area's arrangement, as it was before any two places could sit side by side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub enum Arrange {
    /// The first place above the second.
    #[default]
    Stacked,
    /// The first place left of the second (needs a side wide enough for two lists).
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
    /// On a line above the two browsers, when side by side is chosen but does not fit.
    pub const STACKED: (&str, &str) = (
        "stacked",
        "Side by side is chosen, but the panel is too narrow for two lists: drag its inner edge (toward the terminal) to widen it.",
    );
    /// The same line along the bottom: the dock is as wide as the window, which is what is
    /// too narrow there.
    pub const STACKED_BOTTOM: (&str, &str) = (
        "stacked",
        "Along the bottom the two lists sit side by side, but the window is too narrow for two lists: widen the window.",
    );
    /// After the This computer | Server switch, when only one list fits.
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
    /// The toolbar's width at its first place, the window's left edge with icons only (the code
    /// takes it from `rail_place`; the tests measure the old layout with it).
    #[cfg(test)]
    pub const RAIL_W: f32 = crate::rail_place::metrics::CELL;
    /// The one line that says side by side was refused (see [`super::notes::STACKED`]).
    pub const NOTE_BAR: f32 = 20.0;
    /// The one toolbar of the files area.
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
    /// The row of tabs above a place that holds two or more views (taken from the side's height
    /// before [`super::plan`] lays the rest out).
    pub const TAB_ROW: f32 = 24.0;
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
    /// What This computer draws besides its usual parts (its transfer strip), as last measured:
    /// its least height grows by this the same way.
    pub local_extra: f32,
}

/// Where everything in the panel goes. The other half and the files area are stacked (sizes
/// are heights); local and remote are stacked or, side by side, sized by width (both then get
/// `files_body`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockPlan {
    pub bookmarks: Part,
    pub files: Part,
    pub local: Part,
    pub remote: Part,
    /// With both browsers: the local one is the first (above, or left). The order of the two
    /// views in the panel decides it.
    pub local_first: bool,
    pub side_by_side: bool,
    /// Side by side was chosen but the panel is too narrow for two lists: stacked instead.
    pub side_by_side_refused: bool,
    /// The height under the toolbar (and the line of the refused note).
    pub files_body: f32,
    /// Two places that are not the browser pair drawn side by side: the widths of the first
    /// (left) and the second place's columns (the divider between them not counted). Each place
    /// then has the side's whole height (`bookmarks` and `files` are both that). None: stacked.
    pub columns: Option<(f32, f32)>,
    /// With `columns`: the height each column has for its view (the first, the second), the
    /// side's height less the column's own tab row, if it draws one ([`plan_with_tabs`]; [`plan`]
    /// alone gives each the whole height).
    pub column_heights: Option<(f32, f32)>,
}

/// Which browsers the files area shows: from the views shown (Server, This computer, or both).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Browsers {
    Local,
    Remote,
    /// Both; `local_first`: This computer is the first view (above, or left).
    Both {
        local_first: bool,
    },
}

/// A size that is a number and not below zero.
fn sane(v: f32) -> f32 {
    if v.is_finite() { v.max(0.0) } else { 0.0 }
}

/// The least height of the remote browser: the usual one plus what it draws besides.
fn remote_min(extra: f32) -> f32 {
    metrics::side_min() + sane(extra)
}

/// The least height of This computer, with room for what it draws besides its list.
fn local_min(extra: f32) -> f32 {
    metrics::side_min() + sane(extra)
}

/// The height of the line that says side by side was refused (none when it was not).
fn note_h(refused: bool) -> f32 {
    if refused { metrics::NOTE_BAR } else { 0.0 }
}

/// The least height the files area needs to show its browsers (each with its minimum).
fn files_min(b: Option<Browsers>, side_by_side: bool, refused: bool, i: &DockInput) -> f32 {
    let (local, remote) = (local_min(i.local_extra), remote_min(i.remote_extra));
    let browsers = match b {
        Some(Browsers::Local) => local,
        None | Some(Browsers::Remote) => remote,
        Some(Browsers::Both { .. }) if side_by_side => local.max(remote),
        Some(Browsers::Both { .. }) => local + remote + metrics::GRIP,
    };
    metrics::TOOLBAR + note_h(refused) + browsers
}

/// Two halves of `room` (the divider already taken off) at `fraction`, each with its minimum.
fn share(room: f32, fraction: f32, first_min: f32, second_min: f32) -> (f32, f32) {
    let first = (room * clamp_split(f64::from(fraction)))
        .min(room - second_min)
        .max(first_min);
    (first, room - first)
}

/// Is side by side chosen for the browser pair (both browsers shown and the side's arrangement
/// says so)?
fn side_by_side_chosen(i: &DockInput) -> bool {
    matches!(i.state.mode.browsers(), Some(Browsers::Both { .. }))
        && i.state.mode.arrange() == Arrange::SideBySide
}

/// Is side by side chosen for two places that are not the browser pair?
fn columns_chosen(i: &DockInput) -> bool {
    !matches!(i.state.mode.browsers(), Some(Browsers::Both { .. }))
        && i.state.mode.arrange() == Arrange::SideBySide
}

/// Is the side wide enough for two lists side by side?
fn fits_two(i: &DockInput) -> bool {
    sane(i.width) - metrics::GRIP >= 2.0 * metrics::MIN_LIST_W
}

/// Two places that are not the browser pair drawn side by side for this input?
fn columns_of(i: &DockInput) -> bool {
    columns_chosen(i) && fits_two(i)
}

/// Side by side chosen (for any two places) but the side is too narrow: stacked instead.
fn refused_of(i: &DockInput) -> bool {
    i.state.mode.arrange() == Arrange::SideBySide && !fits_two(i)
}

/// The side width that fits two lists side by side, with room for the side's own edge and grip
/// (the measured body is a little narrower than the stored width).
/// The line above two browsers drawn stacked though side by side is chosen, on `side` (along
/// the bottom only the window can be widened).
pub fn stacked_note(side: Side) -> (&'static str, &'static str) {
    match side {
        Side::Bottom => notes::STACKED_BOTTOM,
        Side::Left | Side::Right => notes::STACKED,
    }
}

/// What the arrangement action says along the bottom, where it changes nothing: the two lists
/// sit side by side there, or would in a wider window (`refused`: drawn stacked now).
pub fn bottom_arrange_toast(refused: bool) -> &'static str {
    if refused {
        "Along the bottom the two lists sit side by side once the window is wide enough for two lists. Until then they are stacked."
    } else {
        "Along the bottom the two lists always sit side by side."
    }
}

pub fn side_by_side_width() -> f32 {
    2.0 * metrics::MIN_LIST_W + metrics::GRIP + 12.0
}

/// Is side by side shown for the browser pair for this input?
fn side_by_side_of(i: &DockInput) -> bool {
    side_by_side_chosen(i) && fits_two(i)
}

/// The most the bookmark half may get: what it has to show, and what leaves the files area its
/// minimum.
fn bookmarks_cap(i: &DockInput, room: f32) -> f32 {
    let sbs = side_by_side_of(i);
    let refused = refused_of(i);
    let need = files_min(i.state.mode.browsers(), sbs, refused, i);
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
/// * A browser view with another view (bookmarks, Recent, Transfers, Quick commands): the other
///   half gets its share (at most what it has to show), the browser the rest. When both cannot
///   keep their minimum, one is shown and the other is a bar.
/// * Server and This computer together: the same between the two browsers, in the order of the
///   views; side by side when chosen and the panel is wide enough for two lists, else stacked
///   (and the refusal is reported).
/// * A list that is shown always has at least [`metrics::MIN_ROWS`] rows (each with room for
///   what it draws besides, `remote_extra` and `local_extra`).
pub fn plan(i: &DockInput) -> DockPlan {
    let h = sane(i.height);
    let w = sane(i.width);
    let s = i.state;
    let browsers = s.mode.browsers();
    let side_by_side = side_by_side_of(i);
    let refused = refused_of(i);
    let extra = sane(i.remote_extra);
    // Two places side by side (not the browser pair): each column has the whole height; the
    // first place's share of the width is the side's own `beside_split`.
    let columns = columns_of(i).then(|| {
        share(
            w - metrics::GRIP,
            s.beside_split,
            metrics::MIN_LIST_W,
            metrics::MIN_LIST_W,
        )
    });
    // `bookmarks` is the half that is not a browser: the bookmark list, the Recent list, the
    // Transfers view or the Quick commands drawer.
    let (bookmarks, files) = match (s.mode.shows_other(), s.mode.shows_files()) {
        (true, false) => (Part::Shown(h), Part::Hidden),
        (false, true) => (Part::Hidden, Part::Shown(h)),
        (false, false) => (Part::Hidden, Part::Hidden),
        (true, true) if columns.is_some() => (Part::Shown(h), Part::Shown(h)),
        (true, true) => {
            let room = h - metrics::GRIP;
            let need = files_min(browsers, side_by_side, refused, i);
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
        local_first: !matches!(browsers, Some(Browsers::Both { local_first: false })),
        side_by_side,
        side_by_side_refused: refused,
        files_body: 0.0,
        columns,
        column_heights: columns.map(|_| (h, h)),
    };
    let (Part::Shown(fh), Some(browsers)) = (files, browsers) else {
        return out;
    };
    let body = (fh - metrics::TOOLBAR - note_h(refused)).max(0.0);
    out.files_body = body;
    match browsers {
        Browsers::Local => out.local = Part::Shown(body),
        Browsers::Remote => out.remote = Part::Shown(body),
        Browsers::Both { local_first } if side_by_side => {
            // The split is the first (left) list's share of the width.
            let (a, b) = share(
                w - metrics::GRIP,
                s.sbs_split,
                metrics::MIN_LIST_W,
                metrics::MIN_LIST_W,
            );
            let (l, r) = if local_first { (a, b) } else { (b, a) };
            out.local = Part::Shown(l);
            out.remote = Part::Shown(r);
        }
        Browsers::Both { local_first } => {
            let (one, other) = (local_min(i.local_extra), remote_min(extra));
            let room = body - metrics::GRIP;
            if room >= one + other {
                // The split is the first (upper) list's share of the height.
                if local_first {
                    let (a, b) = share(room, s.files_split, one, other);
                    out.local = Part::Shown(a);
                    out.remote = Part::Shown(b);
                } else {
                    let (a, b) = share(room, s.files_split, other, one);
                    out.remote = Part::Shown(a);
                    out.local = Part::Shown(b);
                }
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

/// Is the place whose drawn view is `v` laid out by `p` for `mode`: not folded to a bar nor
/// hidden? Only a side with a browser folds (two views without one share the height).
pub fn drawn_in(p: &DockPlan, mode: PanelMode, v: View) -> bool {
    if !mode.shows(v) {
        return false;
    }
    if !mode.shows_files() {
        return true;
    }
    match v {
        View::LocalFiles => p.files.is_shown() && p.local.is_shown(),
        View::Files => p.files.is_shown() && p.remote.is_shown(),
        _ => p.bookmarks.is_shown(),
    }
}

/// The plan of a side whose places may draw tab rows. `i.height` is the side's whole height;
/// each row ([`metrics::TAB_ROW`]) comes off it before [`plan`] lays the views out. A row above a
/// place the plan folds to a bar or hides is not drawn (nothing of that place is), and its height
/// is given back, unless the extra room would change what is folded (then the plan made with
/// every row stands; the parts that take the rest absorb it). Returns the input and plan used and
/// the drawn views whose places draw a row.
pub fn plan_with_tabs(i: &DockInput) -> (DockInput, DockPlan, Vec<View>) {
    let mode = i.state.mode;
    let rows: Vec<View> = mode.views().filter(|v| mode.tabs(*v).len() > 1).collect();
    // Two places side by side: each column loses only its own row; a column without one keeps
    // the whole height. Both are drawn whatever the height, so every row is kept.
    if columns_of(i) {
        let own = |v: Option<View>| {
            let row = v.is_some_and(|v| rows.contains(&v));
            (i.height - if row { metrics::TAB_ROW } else { 0.0 }).max(0.0)
        };
        let (h1, h2) = (own(Some(mode.first())), own(mode.second()));
        // The plan is made with the Files view's column (it lays out the files area); the other
        // half gets its own column's height. Without the Files view: the first column's.
        let files_second = mode.slots().get(1) == Some(&Slot::Files);
        let (files_h, other_h) = if files_second { (h2, h1) } else { (h1, h2) };
        let input = DockInput {
            height: files_h,
            ..*i
        };
        let mut p = plan(&input);
        p.column_heights = Some((h1, h2));
        if p.bookmarks.is_shown() && p.files.is_shown() {
            p.bookmarks = Part::Shown(other_h);
        }
        return (input, p, rows);
    }
    let with = |n: usize| DockInput {
        height: (i.height - n as f32 * metrics::TAB_ROW).max(0.0),
        ..*i
    };
    let i1 = with(rows.len());
    let p1 = plan(&i1);
    let kept: Vec<View> = rows
        .iter()
        .copied()
        .filter(|v| drawn_in(&p1, mode, *v))
        .collect();
    if kept.len() == rows.len() {
        return (i1, p1, kept);
    }
    let i2 = with(kept.len());
    let p2 = plan(&i2);
    if mode
        .views()
        .all(|v| drawn_in(&p2, mode, v) == drawn_in(&p1, mode, v))
    {
        (i2, p2, kept)
    } else {
        (i1, p1, kept)
    }
}

/// One entry of the icon rail: a view the panel can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum View {
    Bookmarks,
    /// "Server": the remote browser of the active SSH tab's host. Stored as "files", the word
    /// the single Files view had, so saved layouts keep it.
    Files,
    /// "This computer": the local browser.
    LocalFiles,
    Recent,
    Transfers,
    QuickCommands,
}

impl View {
    /// Every view, in the order tabs are drawn in (and members are listed, stored and walked).
    /// It is no longer the toolbar's order: the toolbar has one Files icon for This computer,
    /// Server and History ([`Icon::RAIL`]), whose tabs read in that order.
    pub const RAIL: [View; 6] = [
        View::Bookmarks,
        View::LocalFiles,
        View::Files,
        View::Recent,
        View::Transfers,
        View::QuickCommands,
    ];

    /// The file views: the family the toolbar's Files icon stands for, in tab order.
    pub const FILES: [View; 3] = [View::LocalFiles, View::Files, View::Transfers];

    /// Its place in [`View::RAIL`].
    pub const fn index(self) -> usize {
        match self {
            View::Bookmarks => 0,
            View::LocalFiles => 1,
            View::Files => 2,
            View::Recent => 3,
            View::Transfers => 4,
            View::QuickCommands => 5,
        }
    }

    /// Its bit in a set of views (the members of a place on a side, the views in windows).
    const fn bit(self) -> u8 {
        1 << self.index()
    }

    /// The views it can share one place with as tabs (see [`Family`]).
    pub fn family(self) -> Family {
        match self {
            View::Files | View::LocalFiles | View::Transfers => Family::Files,
            View::Bookmarks | View::Recent => Family::Bookmarks,
            View::QuickCommands => Family::Quick,
        }
    }

    /// The word in the settings and in the stored list of shown views.
    pub fn key(self) -> &'static str {
        match self {
            View::Bookmarks => "bookmarks",
            View::Files => "files",
            View::LocalFiles => "local_files",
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
            View::Files => "Server",
            View::LocalFiles => "This computer",
            View::Recent => "Recent",
            // Stored as "transfers" (saved layouts keep it). Named for what it lists: "Transfer history"
            // alone read like Recent (the connections).
            View::Transfers => "Transfer history",
            View::QuickCommands => "Quick commands",
        }
    }
}

/// A button of the toolbar (the icon rail): one view, or the Files icon, which stands for the
/// whole file family (This computer, Server and History: [`View::FILES`]) as one place with tabs
/// (the owner's design, step 3a).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    One(View),
    Files,
}

impl Icon {
    /// The toolbar's buttons, top to bottom (left to right when it runs horizontally).
    pub const RAIL: [Icon; 4] = [
        Icon::One(View::Bookmarks),
        Icon::Files,
        Icon::One(View::Recent),
        Icon::One(View::QuickCommands),
    ];

    /// The word in its element names ("rail-files").
    pub fn key(self) -> &'static str {
        match self {
            Icon::One(v) => v.key(),
            Icon::Files => "files",
        }
    }

    /// The name on its tooltip, menu and accessible label.
    pub fn label(self) -> &'static str {
        match self {
            Icon::One(v) => v.label(),
            Icon::Files => "Files",
        }
    }
}

/// The views that can share one place on a side as tabs (the owner's design: a rail icon dropped
/// on the middle of a docked view of the same family joins it as a tab; of another family it
/// takes that place). Transfers is among the file views (it becomes a "Transfer history" tab of the files
/// later); Bookmarks and Recent are the one bookmark list; Quick commands is alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Files,
    Bookmarks,
    Quick,
}

/// The views in `bits`, in rail order.
fn views_in(bits: u8) -> impl Iterator<Item = View> {
    View::RAIL.into_iter().filter(move |v| bits & v.bit() != 0)
}

/// One place on a side (a "cell"): the views it holds as tabs and the one drawn (the active
/// tab). A cell with one member draws no tab row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Cell {
    active: View,
    /// The members, the active one included (bits over [`View::RAIL`]).
    members: u8,
}

impl Cell {
    const fn alone(v: View) -> Cell {
        Cell {
            active: v,
            members: v.bit(),
        }
    }

    fn holds(self, v: View) -> bool {
        self.members & v.bit() != 0
    }

    /// `v` taken out. When it was the active tab, the next member (in rail order, after it,
    /// wrapping round) becomes active: the tab to its right, else the first. None when `v` was
    /// the only member.
    fn without(self, v: View) -> Option<Cell> {
        if !self.holds(v) {
            return Some(self);
        }
        let members = self.members & !v.bit();
        if members == 0 {
            return None;
        }
        let active = if self.active == v {
            let rail = View::RAIL;
            (1..rail.len())
                .map(|k| rail[(v.index() + k) % rail.len()])
                .find(|w| members & w.bit() != 0)?
        } else {
            self.active
        };
        Some(Cell { active, members })
    }
}

/// What one side shows: one place, or two stacked (the first above the second) or side by side
/// (the first left of the second, [`PanelMode::arrange`]). Each place holds
/// one view, or several of one [`Family`] as tabs with one of them drawn (the active tab). Never
/// more than two places, never a view twice.
///
/// `first` and `second` are the ACTIVE views of the two places: what is drawn. So [`views`],
/// [`shows`], [`browsers`], [`slots`] and the layout ([`plan`]) speak of what is drawn, as before
/// tabs; [`members`] and [`holds`] speak of every view the side holds, drawn or not (where a view
/// IS: "never in two places" and "Bookmarks and Recent never on different sides" hold over them).
///
/// [`views`]: PanelMode::views
/// [`shows`]: PanelMode::shows
/// [`browsers`]: PanelMode::browsers
/// [`slots`]: PanelMode::slots
/// [`members`]: PanelMode::members
/// [`holds`]: PanelMode::holds
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PanelMode {
    first: View,
    second: Option<View>,
    /// The members of the first and of the second place (bits over [`View::RAIL`], the active
    /// view included; 0 when there is no second place). Never sharing a view.
    tabs: [u8; 2],
    /// The two places sit side by side (the first left of the second) instead of stacked. Only
    /// ever true with two places that are not the one bookmark list ([`PanelMode::arranged`] is
    /// the one writer), so a side with one place is never side by side, and the arrangement
    /// always speaks of the places the side holds now.
    beside: bool,
}

impl Default for PanelMode {
    fn default() -> Self {
        PanelMode::BOOKMARKS
    }
}

impl PanelMode {
    pub const BOOKMARKS: PanelMode = PanelMode::one(View::Bookmarks);
    /// The Server view alone.
    pub const FILES: PanelMode = PanelMode::one(View::Files);
    /// The This computer view alone.
    #[cfg(test)]
    pub const LOCAL_FILES: PanelMode = PanelMode::one(View::LocalFiles);
    /// What Files with Browse = Both was: This computer above Server.
    pub const BOTH_BROWSERS: PanelMode = PanelMode::two(View::LocalFiles, View::Files);
    #[cfg(test)]
    pub const RECENT: PanelMode = PanelMode::one(View::Recent);
    pub const QUICK_COMMANDS: PanelMode = PanelMode::one(View::QuickCommands);
    /// What "Both" was: the bookmarks above, the files below.
    pub const BOOKMARKS_FILES: PanelMode = PanelMode::two(View::Bookmarks, View::Files);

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
            tabs: [v.bit(), 0],
            beside: false,
        }
    }

    /// Two places with one view each (`a` above `b`, `a` != `b`).
    const fn two(a: View, b: View) -> PanelMode {
        PanelMode {
            first: a,
            second: Some(b),
            tabs: [a.bit(), b.bit()],
            beside: false,
        }
    }

    /// One view alone.
    pub fn alone(v: View) -> PanelMode {
        PanelMode::one(v)
    }

    /// `first` above `second`, each alone in its place; the same view twice is that view alone.
    #[cfg(test)]
    pub fn pair(first: View, second: View) -> PanelMode {
        if first == second {
            return PanelMode::one(first);
        }
        PanelMode::two(first, second)
    }

    /// The places, top to bottom.
    fn cells(self) -> impl Iterator<Item = Cell> {
        std::iter::once(Cell {
            active: self.first,
            members: self.tabs[0],
        })
        .chain(self.second.map(|b| Cell {
            active: b,
            members: self.tabs[1],
        }))
    }

    /// The mode of these places, top to bottom: empty places are skipped, a view already in an
    /// earlier place leaves a later one (never in two places), and only the first two count.
    /// None when no place is left.
    fn from_cells(cells: impl IntoIterator<Item = Cell>) -> Option<PanelMode> {
        let mut out: Vec<Cell> = Vec::new();
        let mut seen = 0u8;
        for c in cells {
            let c = Cell {
                members: c.members | c.active.bit(),
                ..c
            };
            let left = views_in(seen).try_fold(c, |c, v| c.without(v));
            if let Some(c) = left {
                seen |= c.members;
                out.push(c);
            }
            if out.len() == 2 {
                break;
            }
        }
        match out[..] {
            [] => None,
            [a] => Some(PanelMode {
                first: a.active,
                second: None,
                tabs: [a.members, 0],
                beside: false,
            }),
            [a, b, ..] => Some(PanelMode {
                first: a.active,
                second: Some(b.active),
                tabs: [a.members, b.members],
                beside: false,
            }),
        }
    }

    /// The place that holds `v`.
    fn cell_holding(self, v: View) -> Option<Cell> {
        self.cells().find(|c| c.holds(v))
    }

    /// The active view of the first place.
    pub fn first(self) -> View {
        self.first
    }

    /// The active view of the second place.
    pub fn second(self) -> Option<View> {
        self.second
    }

    /// How the two places sit. Always [`Arrange::Stacked`] with one place, and with Bookmarks
    /// and Recent as the two places (they are drawn as one list).
    pub fn arrange(self) -> Arrange {
        match self.second {
            Some(b) if self.beside && !draws_as_one(self.first, b) => Arrange::SideBySide,
            _ => Arrange::Stacked,
        }
    }

    /// The same places arranged as `a`; side by side only where there are two places that are
    /// not the one bookmark list (anything else stays stacked).
    pub fn arranged(self, a: Arrange) -> PanelMode {
        let two = self.second.is_some_and(|b| !draws_as_one(self.first, b));
        PanelMode {
            beside: a == Arrange::SideBySide && two,
            ..self
        }
    }

    /// `self` (made from `before`'s places) in `before`'s arrangement: an operation that keeps
    /// the side's two places keeps them side by side; one that leaves one place is stacked.
    fn keeping(self, before: PanelMode) -> PanelMode {
        self.arranged(before.arrange())
    }

    /// The drawn views (the active tab of each place), top to bottom.
    pub fn views(self) -> impl Iterator<Item = View> {
        std::iter::once(self.first).chain(self.second)
    }

    /// Is `v` drawn (the active tab of its place)? A tab that is not active is not shown.
    pub fn shows(self, v: View) -> bool {
        self.first == v || self.second == Some(v)
    }

    /// Every view the side holds, drawn or not: the first place's members, then the second's,
    /// each in rail order.
    pub fn members(self) -> impl Iterator<Item = View> {
        views_in(self.tabs[0]).chain(views_in(self.tabs[1]))
    }

    /// Does the side hold `v` (drawn, or a tab that is not active)?
    pub fn holds(self, v: View) -> bool {
        (self.tabs[0] | self.tabs[1]) & v.bit() != 0
    }

    /// The place (0: the first, 1: the second) that holds `v`.
    pub fn cell_of(self, v: View) -> Option<usize> {
        self.cells().position(|c| c.holds(v))
    }

    /// The tabs of the place whose drawn view is `active`, in rail order (the tab row draws them
    /// when there are two or more). Empty when `active` is not drawn.
    pub fn tabs(self, active: View) -> Vec<View> {
        self.cells()
            .find(|c| c.active == active)
            .map_or_else(Vec::new, |c| views_in(c.members).collect())
    }

    /// `v` made the active tab of its place (unchanged when the side does not hold it).
    pub fn activate(self, v: View) -> PanelMode {
        let cells = self.cells().map(|c| {
            if c.holds(v) {
                Cell { active: v, ..c }
            } else {
                c
            }
        });
        PanelMode::from_cells(cells).map_or(self, |m| m.keeping(self))
    }

    /// `v` joins the place of `at` as its active tab, leaving any other place it had here.
    /// Unchanged when `at` is not held; with `at` == `v` (or `v` already in that place) `v` is
    /// made active. The caller checks the family ([`View::family`]).
    pub fn with_tab(self, at: View, v: View) -> PanelMode {
        if self.cell_of(at).is_some() && self.cell_of(at) == self.cell_of(v) {
            return self.activate(v);
        }
        let Some(rest) = self.without(v) else {
            return self;
        };
        let cells = rest.cells().map(|c| {
            if c.holds(at) {
                Cell {
                    active: v,
                    members: c.members | v.bit(),
                }
            } else {
                c
            }
        });
        PanelMode::from_cells(cells).map_or(self, |m| m.keeping(self))
    }

    /// `v` alone in the place of `at`, in place of every view that place held (they are hidden:
    /// on no side, their icons bring them back). `v` leaves any other place it had here.
    /// Unchanged when `at` is not held.
    pub fn replacing_cell(self, at: View, v: View) -> PanelMode {
        if !self.holds(at) {
            return self;
        }
        let cells = self
            .cells()
            .filter_map(|c| {
                if c.holds(at) {
                    Some(Cell::alone(v))
                } else {
                    c.without(v)
                }
            })
            .collect::<Vec<_>>();
        PanelMode::from_cells(cells).map_or(self, |m| m.keeping(self))
    }

    /// `v` alone in a new place stacked above (or below) the place of `at`, with its tabs; the
    /// side's other place gives way (never more than two). With `v` a tab of that place it is
    /// taken out of it (the next tab becomes active there). Unchanged when `at` is not held, or
    /// when `v` is alone in that place (nothing to stack it beside).
    pub fn beside(self, at: View, v: View, above: bool) -> PanelMode {
        self.next_to(at, v, above, Arrange::Stacked)
    }

    /// [`PanelMode::beside`] in arrangement `a`: `v` alone in a new place before (above, or left
    /// of) the place of `at` when `before`, else after it, the two arranged as `a`. Unchanged
    /// when `at` is not held, or when `v` is alone in that place.
    pub fn next_to(self, at: View, v: View, before: bool, a: Arrange) -> PanelMode {
        let Some(cell) = self.cell_holding(at) else {
            return self;
        };
        let Some(rest) = cell.without(v) else {
            return self;
        };
        let new = Cell::alone(v);
        let cells = if before { [new, rest] } else { [rest, new] };
        PanelMode::from_cells(cells).map_or(self, |m| m.arranged(a))
    }

    /// `v` taken out of its place: when it was the active tab, the next tab becomes active; a
    /// place left with nothing goes (the other stays alone); None when nothing is left;
    /// unchanged when `v` is not held.
    pub fn without(self, v: View) -> Option<PanelMode> {
        if !self.holds(v) {
            return Some(self);
        }
        PanelMode::from_cells(
            self.cells()
                .filter_map(|c| c.without(v))
                .collect::<Vec<_>>(),
        )
        .map(|m| m.keeping(self))
    }

    /// `to` put in place of `from` where it is held (the same place, the same tab; active when
    /// `from` was); a mode that does not hold `from` is unchanged. `to` leaves any other place
    /// it had (with `to` alone there, that place goes: `to` stays alone).
    pub fn replacing(self, from: View, to: View) -> PanelMode {
        if !self.holds(from) || from == to {
            return self;
        }
        let cells = self
            .cells()
            .filter_map(|c| {
                if c.holds(from) {
                    Some(Cell {
                        active: if c.active == from { to } else { c.active },
                        members: (c.members & !from.bit()) | to.bit(),
                    })
                } else {
                    c.without(to)
                }
            })
            .collect::<Vec<_>>();
        PanelMode::from_cells(cells).map_or(self, |m| m.keeping(self))
    }

    /// The browsers the files area shows, None when neither browser view is shown.
    pub fn browsers(self) -> Option<Browsers> {
        match (self.shows_local_files(), self.shows_server()) {
            (true, true) => Some(Browsers::Both {
                local_first: self.first == View::LocalFiles,
            }),
            (true, false) => Some(Browsers::Local),
            (false, true) => Some(Browsers::Remote),
            (false, false) => None,
        }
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

    /// The stored list of the side's places, top to bottom, comma separated ("bookmarks,files").
    /// A place with tabs is its members joined by `+` in rail order, the active one marked with a
    /// trailing `*` when it is not the first ("files+local_files*,bookmarks"). A side without
    /// tabs is written exactly as before tabs.
    pub fn to_list(self) -> String {
        self.cells()
            .map(|c| {
                views_in(c.members)
                    .enumerate()
                    .map(|(i, v)| {
                        if i > 0 && v == c.active {
                            format!("{}*", v.key())
                        } else {
                            v.key().to_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("+")
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    /// A stored list (see [`PanelMode::to_list`]). Words that are not panel views are skipped,
    /// and so is a view read already (it stays in the first place read), or one of another
    /// [`Family`] than the first view of its place (a place's tabs are one family). The active
    /// tab is the first word marked `*`, else the first view of the place. Only the first two
    /// places count. A list without `+` (the form before tabs) reads exactly as before. None when
    /// no view is left (the caller falls back to the old setting).
    pub fn parse_list(s: &str) -> Option<PanelMode> {
        let mut seen = 0u8;
        let mut cells: Vec<Cell> = Vec::new();
        for part in s.split(',') {
            let mut members = 0u8;
            let mut first: Option<View> = None;
            let mut active: Option<View> = None;
            for w in part.split('+') {
                let w = w.trim();
                let (w, star) = match w.strip_suffix('*') {
                    Some(k) => (k.trim(), true),
                    None => (w, false),
                };
                let Some(v) = View::parse_key(w) else {
                    continue;
                };
                if (seen | members) & v.bit() != 0
                    || first.is_some_and(|f| f.family() != v.family())
                {
                    continue;
                }
                members |= v.bit();
                first.get_or_insert(v);
                if star && active.is_none() {
                    active = Some(v);
                }
            }
            if let Some(f) = first {
                seen |= members;
                cells.push(Cell {
                    active: active.unwrap_or(f),
                    members,
                });
            }
            if cells.len() == 2 {
                break;
            }
        }
        PanelMode::from_cells(cells)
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

    /// Does it show a file browser (Server, This computer or both): the files area?
    pub fn shows_files(self) -> bool {
        self.shows_server() || self.shows_local_files()
    }

    /// Is the Server view (the remote browser) shown?
    pub fn shows_server(self) -> bool {
        self.shows(View::Files)
    }

    /// Is the This computer view (the local browser) shown?
    pub fn shows_local_files(self) -> bool {
        self.shows(View::LocalFiles)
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

    /// Does it show something that sits above or below the files area (the "other half" of
    /// the docked plan): the bookmarks, the Recent list, Transfers or the Quick commands drawer?
    pub fn shows_other(self) -> bool {
        self.shows_bookmarks()
            || self.shows_recent()
            || self.shows_quick_commands()
            || self.shows_transfers()
    }

    /// The tab rows drawn at the top of `slot`, top to bottom: one for each place whose drawn
    /// view is in that slot and that holds two or more views, as (its active view, its tabs in
    /// rail order). Two places drawn as one slot (Server and This computer, Bookmarks and
    /// Recent) put their rows one under the other at the top of it.
    pub fn tab_rows(self, slot: Slot) -> Vec<(View, Vec<View>)> {
        let in_slot = |v: View| {
            matches!(
                (v, slot),
                (View::Files | View::LocalFiles, Slot::Files)
                    | (View::Bookmarks | View::Recent, Slot::Sidebar(_))
                    | (View::QuickCommands, Slot::Quick)
                    | (View::Transfers, Slot::Transfers)
            )
        };
        self.cells()
            .filter(|c| in_slot(c.active) && c.members.count_ones() > 1)
            .map(|c| (c.active, views_in(c.members).collect()))
            .collect()
    }

    /// What is on screen, as the window draws it (see [`Slot`]), top to bottom.
    pub fn slots(self) -> Vec<Slot> {
        let mut out: Vec<Slot> = Vec::new();
        for v in self.views() {
            match v {
                // Server and This computer together are the one files area (one toolbar, the
                // two browsers laid out by `plan`).
                View::Files | View::LocalFiles => {
                    if !out.contains(&Slot::Files) {
                        out.push(Slot::Files);
                    }
                }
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

/// The least width of a side, also for a width read from the settings.
pub const MIN_SIDE_WIDTH: f32 = 180.0;

/// A side's width as stored in the settings (`ui.sidebar_width`, `ui.right_width`): never less
/// than [`MIN_SIDE_WIDTH`] (a 0 would draw no side while its views count as shown); nonsense is
/// no value.
pub fn stored_side_width(v: f64) -> Option<f32> {
    let w = v as f32;
    w.is_finite().then(|| w.max(MIN_SIDE_WIDTH))
}

/// A drag of a side's inner edge to `pointer_x`: the remembered widths (`left`, `right`; None
/// for a side not drawn) it leaves. The other side keeps the width it is drawn at (so the
/// two fit and nothing is shrunk behind the pointer).
pub fn drag_side(
    side: Side,
    pointer_x: f32,
    start: f32,
    end: f32,
    left: Option<f32>,
    right: Option<f32>,
) -> (Option<f32>, Option<f32>) {
    let (l, r) = fit_sides(end - start, left, right);
    let other = match side {
        Side::Right => left.map(|_| l),
        // The bottom dock has no width: never dragged here.
        Side::Left | Side::Bottom => right.map(|_| r),
    };
    let w = side_width_at(
        side,
        pointer_x,
        start,
        end,
        other.unwrap_or(0.0),
        MIN_SIDE_WIDTH,
    );
    match side {
        Side::Right => (other, Some(w)),
        Side::Left | Side::Bottom => (Some(w), other),
    }
}

/// The width of a side when its inner edge is dragged to `pointer_x` (window coordinates). The
/// sides lie between `start` (the icon rail's edge: the rail is not part of a width) and `end`
/// (the window's right edge, less a drawer there); `other` is the width the other side takes now
/// (0 when it shows nothing). A side keeps at least `min` and at most half the room, and the
/// terminal between the two keeps its least width (`ui::split::MIN_CONTENT`); in a tiny window
/// that limit wins over `min`.
pub fn side_width_at(
    side: Side,
    pointer_x: f32,
    start: f32,
    end: f32,
    other: f32,
    min: f32,
) -> f32 {
    use crate::ui::split::{GRIP_WIDTH, MIN_CONTENT};
    let room = sane(end - start);
    let other = sane(other);
    let grips = if other > 0.0 {
        2.0 * GRIP_WIDTH
    } else {
        GRIP_WIDTH
    };
    let by_content = (room - other - MIN_CONTENT - grips).max(0.0);
    let max = (room * 0.5).min(by_content);
    let raw = match side {
        Side::Right => end - pointer_x,
        Side::Left | Side::Bottom => pointer_x - start,
    };
    if !raw.is_finite() {
        return min.min(max);
    }
    raw.min(max).max(min).min(by_content)
}

/// The widths the two sides are drawn at in `room` (the window less the rail and a drawer):
/// the remembered widths while they fit; when together they would leave the terminal less than
/// its least width, both give way in proportion. A remembered width is never changed by this, so
/// a wider window brings it back. None: the side is not drawn (0).
pub fn fit_sides(room: f32, left: Option<f32>, right: Option<f32>) -> (f32, f32) {
    use crate::ui::split::{GRIP_WIDTH, MIN_CONTENT};
    let l = left.map_or(0.0, sane);
    let r = right.map_or(0.0, sane);
    let grips = GRIP_WIDTH * f32::from(u8::from(left.is_some()) + u8::from(right.is_some()));
    let avail = (sane(room) - MIN_CONTENT - grips).max(0.0);
    let total = l + r;
    if total <= avail || total <= 0.0 {
        return (l, r);
    }
    let k = avail / total;
    (l * k, r * k)
}

/// What each of two stacked views that are not the Files view gets in a panel of `height`
/// (the divider taken off), with `split` the first one's share.
pub fn pair_sizes(height: f32, split: f32) -> (f32, f32) {
    let room = (sane(height) - metrics::GRIP).max(0.0);
    let (a, b) = share(room, split, metrics::BOOKMARKS_MIN, metrics::BOOKMARKS_MIN);
    (a.min(room), b.max(0.0))
}

// ---------------------------------------------------------------- the rail

/// A side of the window a view can be docked on (the rail stays at the left edge): the left or
/// the right side, or the bottom dock, which runs across the whole window width under the
/// terminal area and both sides (the owner's design, step 5). The bottom holds up to two places
/// like a side, always side by side (left to right), and has a height instead of a width.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub enum Side {
    #[default]
    Left,
    Right,
    Bottom,
}

impl Side {
    /// The two sides with a width (the bottom dock has a height instead).
    pub const BOTH: [Side; 2] = [Side::Left, Side::Right];
    /// Every place a view can be docked, in the order a view is looked for (the left first).
    pub const ALL: [Side; 3] = [Side::Left, Side::Right, Side::Bottom];

    /// Its index in arrays kept per side ([`Side::ALL`] order).
    pub const fn index(self) -> usize {
        match self {
            Side::Left => 0,
            Side::Right => 1,
            Side::Bottom => 2,
        }
    }
}

/// Would `a` and `b` on the two sides need one thing drawn twice? Bookmarks and Recent are the
/// one bookmark list (its Recent section), so they never sit on different sides.
fn clash(a: View, b: View) -> bool {
    a == b || draws_as_one(a, b)
}

/// `mode` less every view that clashes with one of `other` (None: nothing is left). Over the
/// members, drawn or not: a tab that is not active is still in its place, so it is never on the
/// other side too.
fn keep_off(mode: PanelMode, other: Option<PanelMode>) -> Option<PanelMode> {
    let Some(o) = other else {
        return Some(mode);
    };
    let mut out = Some(mode);
    for v in mode.members() {
        if o.members().any(|w| clash(v, w)) {
            out = out.and_then(|m| m.without(v));
        }
    }
    out
}

/// `mode` less every view that clashes with one on a side of `sides` other than `side`.
fn keep_off_others(mode: PanelMode, sides: Sides, side: Side) -> Option<PanelMode> {
    Side::ALL
        .into_iter()
        .filter(|s| *s != side)
        .try_fold(mode, |m, s| keep_off(m, sides.get(s)))
}

/// How the places of the bottom dock sit: always side by side, left to right (a single place,
/// or Bookmarks with Recent, the one list, stays as [`PanelMode::arranged`] keeps it).
fn bottom_mode(mode: PanelMode) -> PanelMode {
    mode.arranged(Arrange::SideBySide)
}

/// What each side shows: nothing, one view, or two stacked (the first above the second) or side
/// by side; the bottom dock the same, always side by side. A view is on one side at most, and
/// Bookmarks and Recent are never on different sides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Sides {
    pub left: Option<PanelMode>,
    pub right: Option<PanelMode>,
    /// The bottom dock ([`Side::Bottom`]); None in every layout saved before it existed.
    pub bottom: Option<PanelMode>,
}

impl Default for Sides {
    fn default() -> Self {
        Sides::left_only(PanelMode::BOOKMARKS)
    }
}

impl Sides {
    /// Nothing anywhere.
    pub const EMPTY: Sides = Sides {
        left: None,
        right: None,
        bottom: None,
    };

    /// `mode` on the left, nothing on the right (the layout before there was a right side).
    pub fn left_only(mode: PanelMode) -> Sides {
        Sides {
            left: Some(mode),
            ..Sides::EMPTY
        }
    }

    pub fn get(self, side: Side) -> Option<PanelMode> {
        match side {
            Side::Left => self.left,
            Side::Right => self.right,
            Side::Bottom => self.bottom,
        }
    }

    /// `mode` on `side` as it is (the bottom dock's places side by side, [`bottom_mode`]).
    fn with(mut self, side: Side, mode: Option<PanelMode>) -> Sides {
        match side {
            Side::Left => self.left = mode,
            Side::Right => self.right = mode,
            Side::Bottom => self.bottom = mode.map(bottom_mode),
        }
        self
    }

    /// The side that holds `v`, drawn or as a tab that is not active (the left one first, the
    /// bottom last): where it IS.
    pub fn side_of(self, v: View) -> Option<Side> {
        Side::ALL
            .into_iter()
            .find(|s| self.get(*s).is_some_and(|m| m.holds(v)))
    }

    /// Is `v` drawn on a side (the active tab of its place)? Whether the sides are open is the
    /// caller's ([`RailState::is_shown`]).
    pub fn shows(self, v: View) -> bool {
        Side::ALL
            .into_iter()
            .any(|s| self.get(s).is_some_and(|m| m.shows(v)))
    }

    /// Is `v` on a side, drawn or as a tab that is not active?
    pub fn holds(self, v: View) -> bool {
        self.side_of(v).is_some()
    }

    pub fn is_empty(self) -> bool {
        Side::ALL.into_iter().all(|s| self.get(s).is_none())
    }

    /// Every drawn view on every side, the left one's first, the bottom's last.
    pub fn views(self) -> impl Iterator<Item = View> {
        Side::ALL
            .into_iter()
            .filter_map(move |s| self.get(s))
            .flat_map(PanelMode::views)
    }

    /// Every view on every side, drawn or not, the left one's first, the bottom's last.
    pub fn members(self) -> impl Iterator<Item = View> {
        Side::ALL
            .into_iter()
            .filter_map(move |s| self.get(s))
            .flat_map(PanelMode::members)
    }

    /// `v` made the active tab of its place, on whichever side holds it (unchanged when none).
    pub fn activate(self, v: View) -> Sides {
        Sides {
            left: self.left.map(|m| m.activate(v)),
            right: self.right.map(|m| m.activate(v)),
            bottom: self.bottom.map(|m| m.activate(v)),
        }
    }

    /// `v` taken off its side, out of its place (the next tab becomes active there; a side left
    /// with nothing shows nothing).
    pub fn without(self, v: View) -> Sides {
        Sides {
            left: self.left.and_then(|m| m.without(v)),
            right: self.right.and_then(|m| m.without(v)),
            bottom: self.bottom.and_then(|m| m.without(v)),
        }
    }

    /// `mode` on `side`, in place of what it showed: its views, tabs included (and a view drawn
    /// as one with one of them), leave every other side.
    pub fn put(self, side: Side, mode: PanelMode) -> Sides {
        let mut out = self;
        for other in Side::ALL.into_iter().filter(|s| *s != side) {
            let kept = self.get(other).and_then(|o| keep_off(o, Some(mode)));
            out = out.with(other, kept);
        }
        out.with(side, Some(mode))
    }

    /// A layout read from the settings made whole: a view listed on two sides (or drawn as one
    /// with a view on an earlier side), as a tab or not, stays on the first of them (the left,
    /// then the right, then the bottom). The bottom's places sit side by side. (Each side's own
    /// list already keeps a view in the first place read, [`PanelMode::parse_list`].)
    pub fn normalized(self) -> Sides {
        let right = self.right.and_then(|r| keep_off(r, self.left));
        let bottom = self
            .bottom
            .and_then(|b| keep_off(b, self.left))
            .and_then(|b| keep_off(b, right))
            .map(bottom_mode);
        Sides {
            left: self.left,
            right,
            bottom,
        }
    }

    /// The side whose two views are Server and This computer (the pair the arrangement is for).
    pub fn browsers_side(self) -> Option<Side> {
        Side::ALL.into_iter().find(|s| {
            matches!(
                self.get(*s).and_then(PanelMode::browsers),
                Some(Browsers::Both { .. })
            )
        })
    }
}

/// Where each view was docked last: a hidden view comes back there (first time: the left). Saved
/// with the panel ([`PanelMemory`], `ui.panel_memory`).
///
/// It also keeps where file views were when they were taken off the sides ([`FilesBack`]): the
/// places that held them and how they sat, so the Files icon (and the History shortcut) brings
/// them back as they were, whatever hid them (the Files icon, the History shortcut, a tab's x,
/// another view's icon taking their side, an icon opening collapsed sides afresh).
/// And the file views the user closed (a tab's x, a view's own window closed: "its icon
/// brings it back"), on no side and in no window since: the Files icon brings them back as tabs,
/// until a file view is placed on purpose (then what is on screen is the truth).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub struct LastSides {
    sides: [Side; 6],
    files: FilesBack,
    closed: u8,
}

impl LastSides {
    pub fn get(self, v: View) -> Side {
        self.sides[v.index()]
    }

    /// The value after the settings were read again: `old` and `new` are the saved sides before
    /// and after, `stored` the memory the settings hold (None: none that reads). The panel's own
    /// write read back keeps what it knows; another layout (another window's choice, an import,
    /// an edit of the settings file) takes the memory saved with it, or forgets where the file
    /// views were hidden from when there is none (as [`QuickBack::after_load`]); a memory that
    /// does not fit the layout is dropped by [`LastSides::record`]. Compared as data.
    pub fn after_load(self, old: Sides, new: Sides, stored: Option<LastSides>) -> LastSides {
        if old == new {
            self
        } else if let Some(stored) = stored {
            stored
        } else {
            LastSides {
                files: FilesBack::default(),
                ..self
            }
        }
    }

    /// The sides changed from `before` to `after` (`floats`: the views in their own windows
    /// after it): the file views `before` held that are on no side now and in no window were
    /// hidden, so their places are remembered ([`FilesBack::hiding`]); then [`LastSides::record`].
    /// The changes that can hide a view go through here ([`RailState::with`],
    /// `Root::show_sides`, the bookmark shortcuts' reveal), so however a file view leaves the
    /// sides, the Files icon brings it back to its place (the owner's report: a pair side by
    /// side came back as one place of tabs after the side was taken by another icon).
    pub fn moved(self, before: Sides, after: Sides, floats: Floats) -> LastSides {
        let gone = View::FILES
            .into_iter()
            .filter(|v| before.holds(*v) && !after.holds(*v) && !floats.holds(*v))
            .fold(0, |b, v| b | v.bit());
        LastSides {
            files: self.files.hiding(before, gone),
            ..self
        }
        .record(after)
    }

    /// A file view was placed on purpose ("Show local files", a drag of its icon or tab, its
    /// menu's Dock or Own window, the Files icon's menu or drag), changing the sides from
    /// `before` to `after`: what is on screen is the truth from now on (the owner's decision:
    /// the Files icon brings back exactly what was on screen at its hide), so file views hidden
    /// before it, or by it, are no longer remembered, nor the ones the user closed before it. When
    /// it changed no file place, as
    /// [`LastSides::moved`]. The app records it once (`Root::apply_rail`).
    pub fn placed(self, before: Sides, after: Sides, floats: Floats) -> LastSides {
        let places = |s: Sides| {
            let b = FilesBack::of(s, 0);
            (b.cells.map(|c| c.map(|c| c.map(|c| c.members))), b.arrange)
        };
        if places(before) == places(after) {
            return self.moved(before, after, floats);
        }
        LastSides {
            files: FilesBack::default(),
            closed: 0,
            ..self
        }
        .record(after)
    }

    /// Every view `sides` holds (a tab that is not active too: that is where it is) is
    /// remembered on its side, and where the file views were hidden from follows `sides`
    /// ([`FilesBack::seen`]): a hidden one on a side again is no longer hidden, and it is
    /// forgotten once it is no longer true. Collapsed sides keep their views, so they never make
    /// it stale (a settings reload records them).
    pub fn record(mut self, sides: Sides) -> LastSides {
        for side in Side::ALL {
            for v in sides.get(side).into_iter().flat_map(PanelMode::members) {
                self.sides[v.index()] = side;
            }
        }
        self.files = self.files.seen(sides);
        self.closed &= !file_views_in(sides);
        self
    }

    /// File view `v` closed by the user (its tab's x, its own window closed): on no side, in no
    /// window, and the Files icon brings it back.
    pub fn closed(self, v: View) -> LastSides {
        if v.family() != Family::Files {
            return self;
        }
        LastSides {
            closed: self.closed | v.bit(),
            ..self
        }
    }
}

/// The places that held file views (This computer, Server, History), per side and position
/// (0: the first place, 1: the second; the bottom dock is the third side), as they were when
/// some of them (`hidden`, none: nothing remembered) were taken off the sides: what the Files
/// icon's next click brings back, and how each side's two places sat (stacked or side by side,
/// the side's own arrangement: a side too narrow draws a pair stacked for now without
/// changing it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub struct FilesBack {
    cells: [[Option<Cell>; 2]; 3],
    arrange: [Arrange; 3],
    hidden: u8,
}

/// The file views `sides` holds.
fn file_views_in(sides: Sides) -> u8 {
    View::FILES
        .into_iter()
        .filter(|v| sides.holds(*v))
        .fold(0, |b, v| b | v.bit())
}

impl FilesBack {
    fn of(sides: Sides, hidden: u8) -> FilesBack {
        let mut out = FilesBack {
            hidden,
            ..FilesBack::default()
        };
        for (i, side) in Side::ALL.into_iter().enumerate() {
            if let Some(m) = sides.get(side) {
                for (k, c) in m.cells().enumerate() {
                    if c.active.family() == Family::Files {
                        out.cells[i][k] = Some(c);
                    }
                }
                if out.cells[i].iter().any(Option::is_some) {
                    out.arrange[i] = m.arrange();
                }
            }
        }
        out
    }

    /// Is anything remembered?
    fn is_set(self) -> bool {
        self.hidden != 0
    }

    /// The file views of `gone` were just taken off `before`. When something is remembered and
    /// true of `before` (`gone` left out: they are where it says, or this very change was
    /// recorded already, as the app records a change twice), it holds their places: they join
    /// the hidden ones. Else `before`'s file places are what is remembered.
    fn hiding(self, before: Sides, gone: u8) -> FilesBack {
        if gone == 0 {
            return self;
        }
        let rest = FilesBack {
            hidden: self.hidden & !gone,
            ..self
        };
        if self.is_set() && rest.true_of(before, gone) {
            self.refreshed(before, self.hidden | gone, false)
        } else {
            FilesBack::of(before, gone)
        }
    }

    /// What is remembered, true of `before`, with the places of the views `before` holds as
    /// they are on screen there (their drawn tab, how the side's two places sit: flipped since,
    /// say), the views hidden before keeping their places; `hidden` hidden. A place of views it
    /// does not know (put on a side by another way since: Server revealed for a file drop) takes
    /// a free place, at its own position when that is free. With none free: when `screen_wins`
    /// (`before` is what was on screen at a hide of the Files icon) the side is taken as on
    /// screen and places of views hidden before give way; else it is not remembered (the places
    /// on screen at the last hide win). What was on screen at a hide is what comes back.
    fn refreshed(self, before: Sides, hidden: u8, screen_wins: bool) -> FilesBack {
        let docked = file_views_in(before);
        let earlier = self.hidden & !docked;
        let now = FilesBack::of(before, 0);
        let known = self
            .cells
            .iter()
            .flatten()
            .flatten()
            .fold(0, |b, c| b | c.members);
        let mut out = FilesBack {
            hidden,
            ..FilesBack::default()
        };
        for i in 0..3 {
            let was = self.cells[i];
            let mut fresh = now.cells[i]
                .into_iter()
                .flatten()
                .filter(|n| n.members & known != 0);
            for (k, w) in was.into_iter().enumerate() {
                out.cells[i][k] = match w {
                    Some(c) if c.members & docked != 0 => {
                        // In step with `true_of`; else what is on screen alone.
                        let Some(n) = fresh.next() else {
                            return FilesBack::of(before, hidden);
                        };
                        // The drawn tab at the last hide, hidden since, stays the drawn tab, but
                        // for what is on screen at a hide.
                        let active = if !screen_wins && c.active.bit() & earlier != 0 {
                            c.active
                        } else {
                            n.active
                        };
                        Some(Cell {
                            members: n.members | (c.members & earlier),
                            active,
                        })
                    }
                    other => other,
                };
            }
            if fresh.next().is_some() {
                return FilesBack::of(before, hidden);
            }
            let strange: Vec<(usize, Cell)> = (0..2)
                .filter_map(|k| now.cells[i][k].map(|n| (k, n)))
                .filter(|(_, n)| n.members & known == 0)
                .collect();
            let on_side = now.cells[i].iter().flatten().count();
            if !strange.is_empty() && screen_wins && on_side == 2 {
                // The side as on screen (its order too); a place of views hidden before gives
                // way.
                out.cells[i] = now.cells[i].map(|n| {
                    n.map(|n| {
                        let with = was
                            .iter()
                            .flatten()
                            .filter(|c| c.members & n.members != 0)
                            .fold(0, |b, c| b | (c.members & earlier));
                        Cell {
                            members: n.members | with,
                            ..n
                        }
                    })
                });
            } else {
                for (k, n) in strange {
                    let free = if out.cells[i][k].is_none() {
                        Some(k)
                    } else {
                        out.cells[i].iter().position(Option::is_none)
                    };
                    let taken = free.or_else(|| {
                        // A place of views hidden before gives way to it.
                        screen_wins
                            .then(|| {
                                out.cells[i]
                                    .iter()
                                    .position(|c| c.is_some_and(|c| c.members & docked == 0))
                            })
                            .flatten()
                    });
                    match taken {
                        Some(k) => out.cells[i][k] = Some(n),
                        None => out.hidden &= !n.members,
                    }
                }
            }
            let two_now = Side::ALL
                .get(i)
                .and_then(|side| before.get(*side))
                .is_some_and(|m| m.cells().count() == 2);
            // How the side sits: as on screen when its two places there are file places; a pair
            // remembered keeps its own (a file place beside another view's place, as when Recent
            // took the other place, is not how the pair sat: review finding); one file place sits
            // with the side's other place as on screen.
            let remembered = was.iter().any(Option::is_some);
            let files_now = now.cells[i].iter().flatten().count();
            out.arrange[i] = if two_now && files_now == 2 {
                now.arrange[i]
            } else if was.iter().all(Option::is_some) {
                self.arrange[i]
            } else if two_now && files_now == 1 || !remembered {
                now.arrange[i]
            } else {
                self.arrange[i]
            };
        }
        // A view whose place gave way is no longer remembered.
        let placed = out
            .cells
            .iter()
            .flatten()
            .flatten()
            .fold(0, |b, c| b | c.members);
        out.hidden &= placed;
        out
    }

    /// What is remembered, refreshed from `sides` on screen when it is true of them (the Files
    /// icon's hide, the sides it opens again: what was on screen wins).
    fn on_screen(self, sides: Sides) -> FilesBack {
        if self.is_set() && self.true_of(sides, 0) {
            self.refreshed(sides, self.hidden, true)
        } else {
            self
        }
    }

    /// What is remembered after `sides` were recorded: hidden views on a side again are no
    /// longer hidden, and the docked ones are remembered as they stand now
    /// ([`FilesBack::refreshed`]); with none left hidden, or no longer true of `sides` (one of
    /// them, come back or never hidden, is not where it remembers it: moved on purpose),
    /// nothing.
    fn seen(self, sides: Sides) -> FilesBack {
        if !self.is_set() {
            return self;
        }
        let next = FilesBack {
            hidden: self.hidden & !file_views_in(sides),
            ..self
        };
        if next.is_set() && next.true_of(sides, 0) {
            let next = next.refreshed(sides, next.hidden, false);
            if next.is_set() {
                return next;
            }
        }
        FilesBack::default()
    }

    /// Is it true of `sides`: no hidden view is on a side, and the docked file views (but those
    /// of `skip`) stand where it remembers them (the same side, in places with the same file
    /// views)?
    fn true_of(self, sides: Sides, skip: u8) -> bool {
        let docked = file_views_in(sides);
        if self.hidden & docked != 0 {
            return false;
        }
        // A view it does not know has no place to be out of (it came by another way since).
        let known = self
            .cells
            .iter()
            .flatten()
            .flatten()
            .fold(0, |b, c| b | c.members);
        let checked = docked & known & !skip;
        let now = FilesBack::of(sides, 0);
        (0..3).all(|i| {
            let places = |cells: [Option<Cell>; 2]| {
                cells
                    .into_iter()
                    .flatten()
                    .map(|c| c.members & checked)
                    .filter(|m| *m != 0)
                    .collect::<Vec<u8>>()
            };
            places(now.cells[i]) == places(self.cells[i])
        })
    }

    /// The side of the first place remembered (left first), even when every view of it is now
    /// in a window of its own.
    fn side(self) -> Option<Side> {
        Side::ALL
            .into_iter()
            .zip(self.cells)
            .find(|(_, cells)| cells.iter().any(Option::is_some))
            .map(|(s, _)| s)
    }

    /// The active view of the first place remembered.
    fn active(self) -> Option<View> {
        self.cells
            .iter()
            .flatten()
            .flatten()
            .map(|c| c.active)
            .next()
    }
}

/// The views that are each in a window of their own (step 3 of the movable views). A view is in
/// one place at a time: on a side or in its window, never both ([`Floats::off`] closes the window
/// of a view that is docked). Bookmarks and Recent are the one bookmark list, so one window holds
/// both: the window is named after the view that was put there, and the other one counts as in
/// it too ([`Floats::holds`]). Shared by every terminal window (one window per view in the whole
/// app) and saved as `ui.view_windows`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub struct Floats(u8);

impl Floats {
    pub const NONE: Floats = Floats(0);

    fn bit(v: View) -> u8 {
        1 << v.index()
    }

    fn has_own(self, v: View) -> bool {
        self.0 & Self::bit(v) != 0
    }

    /// The window that shows `v`: its own, or the one of the view it is drawn as one with.
    pub fn window_of(self, v: View) -> Option<View> {
        View::RAIL
            .into_iter()
            .find(|w| self.has_own(*w) && (*w == v || draws_as_one(*w, v)))
    }

    /// Is `v` in a window (its own, or Bookmarks / Recent in the list's window)?
    pub fn holds(self, v: View) -> bool {
        self.window_of(v).is_some()
    }

    /// The views that have a window, in rail order.
    pub fn views(self) -> impl Iterator<Item = View> {
        View::RAIL.into_iter().filter(move |v| self.has_own(*v))
    }

    #[cfg(test)]
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// `v` in a window of its own (unchanged when it is in one already).
    pub fn with(self, v: View) -> Floats {
        if self.holds(v) {
            self
        } else {
            Floats(self.0 | Self::bit(v))
        }
    }

    /// The window that shows `v` closed.
    pub fn without(self, v: View) -> Floats {
        match self.window_of(v) {
            Some(w) => Floats(self.0 & !Self::bit(w)),
            None => self,
        }
    }

    /// Every window that shows a view docked in `sides` (drawn or as a tab that is not active)
    /// closes: docking a view takes it out of its window, so it is never in both places.
    pub fn off(self, sides: Sides) -> Floats {
        sides.members().fold(self, Floats::without)
    }

    /// `sides` less every view these windows hold.
    pub fn strip(self, sides: Sides) -> Sides {
        View::RAIL
            .into_iter()
            .filter(|v| self.holds(*v))
            .fold(sides, Sides::without)
    }

    /// The change from `before` to `after` (made from a copy that may lag behind) applied to
    /// these windows: the windows `after` closed close, the ones it opened open, and windows the
    /// copy did not know about stay.
    pub fn rebase(self, before: Floats, after: Floats) -> Floats {
        let closed = before.views().filter(|v| !after.holds(*v));
        let after_closed = closed.fold(self, Floats::without);
        after
            .views()
            .filter(|v| !before.holds(*v))
            .fold(after_closed, Floats::with)
    }

    /// The stored form: the views as a comma list ("files,transfers"); empty for none.
    pub fn to_list(self) -> String {
        self.views().map(View::key).collect::<Vec<_>>().join(",")
    }

    /// A stored list read back. Unknown words are skipped; a second view of the bookmark list
    /// (Recent after Bookmarks) is already in the first one's window.
    pub fn parse_list(s: &str) -> Floats {
        s.split(',')
            .filter_map(|w| View::parse_key(w.trim()))
            .fold(Floats::NONE, Floats::with)
    }
}

/// What the rail's clicks, drags and menu work on: what each side shows, whether the sides are
/// open (not collapsed to the rail by the toggle or a narrow window: collapsing keeps the views,
/// so opening again brings them back), where each view was last, and which views are in a window
/// of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RailState {
    pub sides: Sides,
    pub open: bool,
    pub last: LastSides,
    pub floats: Floats,
}

impl RailState {
    /// Is `v` on screen (drawn: the active tab of its place, the sides open)?
    pub fn is_shown(self, v: View) -> bool {
        self.open && self.sides.shows(v)
    }

    /// Is `v` anywhere: on a side (the sides open or collapsed, drawn or as a tab that is not
    /// active) or in a window of its own?
    pub fn present(self, v: View) -> bool {
        self.sides.holds(v) || self.floats.holds(v)
    }

    /// Where `v` is, else where it was last.
    pub fn home(self, v: View) -> Side {
        self.sides.side_of(v).unwrap_or(self.last.get(v))
    }

    /// `sides` on screen; a window that showed one of their views closes ([`Floats::off`]). File
    /// views it takes off the sides are remembered where they were ([`LastSides::moved`]): from
    /// collapsed sides too, whose views an icon that opens them afresh drops.
    fn with(self, sides: Sides) -> RailState {
        let floats = self.floats.off(sides);
        RailState {
            sides,
            open: true,
            last: self.last.moved(self.sides, sides, floats),
            floats,
        }
    }

    /// `next`, decided from these by a file view placed on purpose: recorded as
    /// [`LastSides::placed`] (what is on screen is what the Files icon brings back).
    fn placed(self, next: RailState) -> RailState {
        RailState {
            last: self.last.placed(self.sides, next.sides, next.floats),
            ..next
        }
    }

    fn collapsed(self) -> RailState {
        RailState {
            open: false,
            ..self
        }
    }

    /// `mode` on `side` (see [`Sides::put`]), the sides open. On collapsed sides that hold none
    /// of its views, `mode` is all that opens: what the collapsed sides kept (a view hidden by its
    /// own icon, or the layout the toggle folded away) does not come back with it.
    fn show(self, side: Side, mode: PanelMode) -> RailState {
        if self.open || mode.members().any(|v| self.sides.holds(v)) {
            return self.with(self.sides.put(side, mode));
        }
        // The collapsed sides were what was on screen last: their file views are remembered as
        // they stood there (what was on screen wins), then dropped.
        let s = RailState {
            last: LastSides {
                files: self.last.files.on_screen(self.sides),
                ..self.last
            },
            ..self
        };
        let none = Sides {
            left: None,
            right: None,
            bottom: None,
        };
        s.with(none.put(side, mode))
    }

    /// Take `v` off the screen: out of its place (as a tab, active or not: the next tab becomes
    /// active, and a place left with one view draws no tab row), else the other view of its side
    /// stays alone; a side left with nothing shows nothing. When `v` was the only view on its
    /// sides the sides collapse instead and keep it, so opening them again brings it back. Only
    /// with the sides open (collapsed sides show nothing to hide).
    pub fn hide(self, v: View) -> RailState {
        if !(self.open && self.sides.holds(v)) {
            return self;
        }
        let rest = self.sides.without(v);
        if rest.is_empty() {
            self.collapsed()
        } else {
            self.with(rest)
        }
    }

    /// The same sides, open state and windows (where hidden views were last aside).
    fn same(self, o: RailState) -> bool {
        self.sides == o.sides && self.open == o.open && self.floats == o.floats
    }

    /// `v` in a window of its own: it leaves its side (with Bookmarks or Recent the whole list
    /// leaves, the window draws it); a side left with nothing shows nothing, and when nothing is
    /// left on either side they collapse to the rail. Where it was docked last is kept, so after
    /// its window is closed a click docks it there again. Unchanged when it is in a window.
    pub fn own_window(self, v: View) -> RailState {
        if self.floats.holds(v) {
            return self;
        }
        let floats = self.floats.with(v);
        let sides = floats.strip(self.sides);
        RailState {
            sides,
            open: self.open && !sides.is_empty(),
            last: self.last,
            floats,
        }
    }

    /// The window that shows `v` closed: the view goes back to the rail, hidden; a click shows it
    /// on the side it was docked on before the window (the left when it never was), and a file
    /// view comes back with the Files icon (closed by the user, [`LastSides::closed`]). Nothing on
    /// the sides changes.
    pub fn close_window(self, v: View) -> RailState {
        if !self.floats.holds(v) {
            return self;
        }
        RailState {
            floats: self.floats.without(v),
            last: self.last.closed(v),
            ..self
        }
    }
}

/// A plain click on the icon of `v`: it is shown alone on its side (where it is, else where it
/// was last) and the sides open if they were collapsed; a click on a view alone on its side hides
/// it (the only view on screen collapses the sides). With the sides collapsed, the icon of a view
/// that is on a side opens them again as they were (a pair comes back). A view in its own window
/// changes nothing here: the click brings that window up (the root does that).
///
/// Tabs: the icon of a tab that is not active makes it the active one (and opens collapsed sides
/// as they were); the icon of the active tab of a place with other tabs hides that view (the next
/// tab becomes active, [`RailState::hide`]).
pub fn click(s: RailState, v: View) -> RailState {
    if s.floats.holds(v) {
        return s;
    }
    if s.sides.holds(v) && !(s.open && s.sides.shows(v)) {
        return s.with(s.sides.activate(v));
    }
    let side = s.home(v);
    let here = s.sides.get(side);
    if s.open && (here == Some(PanelMode::alone(v)) || here.is_some_and(|m| m.tabs(v).len() > 1)) {
        return s.hide(v);
    }
    s.show(side, PanelMode::alone(v))
}

/// A click on the tab of `v` in a tab row: it becomes the active tab of its place (the sides
/// stay as they are otherwise). Unchanged when no side holds it.
pub fn select_tab(s: RailState, v: View) -> RailState {
    if !s.sides.holds(v) || s.floats.holds(v) {
        return s;
    }
    s.with(s.sides.activate(v))
}

/// The small x on the tab of `v`: the view leaves its place, hidden (on no side; its icon
/// brings it back). The next tab becomes active ([`RailState::hide`]).
pub fn close_tab(s: RailState, v: View) -> RailState {
    let next = s.hide(v);
    // Closed by the user: the Files icon brings a file view back ([`LastSides::closed`]); the
    // only view on the sides is kept by them as they collapse. A view not drawn has no tab to
    // close.
    if next.sides.holds(v) || !(s.open && s.sides.holds(v)) {
        next
    } else {
        RailState {
            last: next.last.closed(v),
            ..next
        }
    }
}

/// "Show local files" on the Server view of a tab that is not SSH: This computer takes the
/// Server view's place, on its side or in its window (This computer leaves where it was, so it
/// is in one place). Unchanged when the Server view is nowhere.
pub fn local_instead(s: RailState) -> RailState {
    let (f, l) = (View::Files, View::LocalFiles);
    if s.floats.holds(f) {
        let floats = s.floats.without(f).with(l);
        let sides = s.sides.without(l);
        return s.placed(RailState {
            sides,
            open: s.open && !sides.is_empty(),
            floats,
            ..s
        });
    }
    match s
        .sides
        .side_of(f)
        .and_then(|side| Some((side, s.sides.get(side)?)))
    {
        // Docking it closes its window, if it had one (`RailState::with`).
        Some((side, mode)) => s.placed(s.with(s.sides.put(side, mode.replacing(f, l)))),
        None => s,
    }
}

/// The browser a key for the files acts on: the only one present (on a side or in its own
/// window), else the one used last.
pub fn acting_browser(local: bool, remote: bool, last: Which) -> Which {
    match (local, remote) {
        (true, false) => Which::Local,
        (false, true) => Which::Remote,
        _ => last,
    }
}

/// Is the Transfers view worth keeping alive (its store subscription and 250 ms refresh)? Only
/// while the sides are open, one shows it, and the half it is in is not folded to a bar.
pub fn transfers_panel_needed(open: bool, sides: Sides, folded: bool) -> bool {
    open && sides.shows(View::Transfers) && !folded
}

/// The History shortcut (the old Transfers one): History comes up ([`history_show`]), or, when
/// it is the drawn tab already, the file views of its place are hidden as by the Files icon
/// (the icon brings them back; file views in another place stay). In its own window it stays
/// there (the root brings the window up).
pub fn history_toggle(s: RailState) -> RailState {
    let t = View::Transfers;
    if s.floats.holds(t) || !s.is_shown(t) {
        return history_show(s);
    }
    let place = s
        .sides
        .side_of(t)
        .and_then(|side| s.sides.get(side))
        .and_then(|m| m.cell_holding(t))
        .map_or(t.bit(), |c| c.members & files_free(s));
    files_hide_some(s, place)
}

/// The Transfer history shortcut when it is not drawn: the file views come up as the Files icon
/// brings them ([`files_show`]: collapsed sides open as they were, the places remembered come
/// back), History the drawn tab (in its place, else joining the first file place). Never hides. In its own window it stays there (the root
/// brings the window up).
pub fn history_show(s: RailState) -> RailState {
    file_view_show(s, View::Transfers)
}

/// File view `v` (This computer, Server or History) comes up as the drawn tab of its place, the
/// file views brought as by the Files icon ([`files_show`]); one shown already, or in its own
/// window, stays as it is. The status bar's running count brings up the list whose strip shows
/// a running transfer this way (`transfer_strip::count_list`).
pub fn file_view_show(s: RailState, v: View) -> RailState {
    if s.floats.holds(v) || s.is_shown(v) {
        return s;
    }
    let next = files_show(s, Some(v));
    if next.is_shown(v) {
        next
    } else {
        s.show(s.home(v), PanelMode::alone(v))
    }
}

/// The file views (This computer, Server, History) that are not in a window of their own: what
/// the Files icon opens, hides and moves.
fn files_free(s: RailState) -> u8 {
    View::FILES
        .into_iter()
        .filter(|v| !s.floats.holds(*v))
        .fold(0, |b, v| b | v.bit())
}

/// Is a file view docked on screen (the sides open)? The Files icon is drawn shown then, and a
/// click on it hides them.
pub fn files_docked(s: RailState) -> bool {
    s.open && View::FILES.into_iter().any(|v| s.sides.holds(v))
}

/// `sides` with every view of `bits` taken out (each place keeps its other tabs).
fn sides_without(sides: Sides, bits: u8) -> Sides {
    views_in(bits).fold(sides, Sides::without)
}

/// The Files icon hides the docked file views: each leaves its place (the places' other views
/// stay) and where they were is remembered ([`FilesBack`]), so the next click brings them back
/// the same way. When they were all the sides showed, the sides collapse instead and keep them
/// (as a click on the only view on screen does). Views in their own windows are not touched.
pub fn files_hide(s: RailState) -> RailState {
    files_hide_some(s, files_free(s))
}

/// [`files_hide`] for the file views of `bits` only (the History shortcut hides the views of
/// History's place). Where the file views were is remembered ([`LastSides::moved`]), also
/// while others stay docked (the next click of the icon hides those, the one after brings
/// them all back as they were). Collapsed sides keep the views, so nothing is remembered then.
fn files_hide_some(s: RailState, bits: u8) -> RailState {
    if !files_docked(s) {
        return s;
    }
    // What is on screen now is what the next show brings back: remembered as it stands.
    let s = RailState {
        last: LastSides {
            files: s.last.files.on_screen(s.sides),
            ..s.last
        },
        ..s
    };
    let rest = sides_without(s.sides, bits);
    if rest.is_empty() {
        s.collapsed()
    } else {
        s.with(rest)
    }
}

/// The Files icon brings the file views up: collapsed sides that hold some open as they were;
/// the places they were last hidden from come back ([`FilesBack`]: the same sides, places,
/// tabs, active tab and arrangement; the side's other views fill the other place, a third gives
/// way; also when some file views stayed docked); with none remembered and none docked,
/// one place holding This computer, Server and History as tabs, This computer drawn, on the side
/// Server was on last (the left at first), in place of what that side showed (as a click on one
/// view's icon shows it alone).
/// Exactly what was on screen at the hide comes back (the owner's decision; with the views hidden
/// by side effects since, [`LastSides::moved`]): a file view in none of those places stays hidden,
/// but for `active` and the views the user closed ([`LastSides::closed`]: a tab's x, a window
/// closed), which join the first one as tabs. Views in their own windows stay there.
/// `active`: the tab to draw (the History shortcut), else the one remembered.
pub fn files_show(s: RailState, active: Option<View>) -> RailState {
    let free = files_free(s);
    if free == 0 {
        return s;
    }
    let held = View::FILES.into_iter().any(|v| s.sides.holds(v));
    let mut sides = if s.open || held {
        s.sides
    } else {
        Sides {
            left: None,
            right: None,
            bottom: None,
        }
    };
    // Where file views were hidden from (by anything, `LastSides::moved`): their places come
    // back. Still true of these sides ([`LastSides::record`]), so the file views docked now
    // stand where it remembers them.
    // The views still on the sides (collapsed sides that kept them) stand as they are now:
    // their drawn tab, how their side sits.
    let back = s.last.files.on_screen(sides);
    if back.is_set() {
        for (i, side) in Side::ALL.into_iter().enumerate() {
            let remembered = back.cells[i].map(|c| {
                c.and_then(|c| views_in(c.members & !free).try_fold(c, |c, v| c.without(v)))
            });
            if remembered.iter().all(Option::is_none) {
                continue;
            }
            let mut others = sides.get(side).into_iter().flat_map(PanelMode::cells);
            let cells: Vec<Cell> = remembered
                .into_iter()
                .filter_map(|r| r.or_else(|| others.next()))
                .collect();
            // Two places again: as they sat (side by side comes back side by side).
            if let Some(m) = PanelMode::from_cells(cells) {
                sides = sides.put(side, m.arranged(back.arrange[i]));
            }
        }
    }
    // Exactly what was on screen comes back (the owner's decision): with some brought back
    // (remembered, or kept by collapsed sides), a file view in none of their places stays
    // hidden, but for the one asked for (`active`: the History shortcut) and the ones the user
    // closed (`LastSides::closed`: "its icon brings it back"). With none, the first
    // time, all of them. Those joining go to the first file place (its drawn tab stays drawn);
    // with none, they make one place on the side they were on last, This computer drawn.
    let some_back = views_in(free).any(|v| sides.holds(v));
    let missing = views_in(free)
        .filter(|v| {
            !sides.holds(*v) && (!some_back || active == Some(*v) || s.last.closed & v.bit() != 0)
        })
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        let anchor = Side::ALL.into_iter().find_map(|side| {
            let m = sides.get(side)?;
            let c = m.cells().find(|c| c.active.family() == Family::Files)?;
            Some((side, m, c.active))
        });
        sides = match anchor {
            Some((side, m, at)) => {
                let m = missing
                    .iter()
                    .fold(m, |m, v| m.with_tab(at, *v))
                    .activate(at);
                sides.put(side, m)
            }
            None => {
                let members = missing.iter().fold(0, |b, v| b | v.bit());
                let first = missing.first().copied().unwrap_or(View::LocalFiles);
                let active = s
                    .last
                    .files
                    .active()
                    .filter(|v| members & v.bit() != 0)
                    .unwrap_or(first);
                let side = s.last.files.side().unwrap_or(s.last.get(View::Files));
                let one = PanelMode::from_cells([Cell { active, members }]);
                match one {
                    Some(m) => sides.put(side, m),
                    None => sides,
                }
            }
        };
    }
    let sides = match active {
        Some(v) => sides.activate(v),
        None => sides,
    };
    s.with(sides)
}

/// A plain click on the Files icon: hide the docked file views ([`files_hide`]), else bring
/// them up ([`files_show`]).
pub fn files_click(s: RailState) -> RailState {
    if files_docked(s) {
        files_hide(s)
    } else {
        files_show(s, None)
    }
}

/// [`files_click`] with the active tab known: over an SSH tab the file views come up the first
/// time with Server drawn (the server's files are what the click is for), not This computer.
/// Views remembered or kept by collapsed sides come back exactly as they were.
pub fn files_click_on(s: RailState, active_is_ssh: bool) -> RailState {
    let first = !files_docked(s)
        && !s.last.files.on_screen(s.sides).is_set()
        && !View::FILES.into_iter().any(|v| s.sides.holds(v));
    if first && active_is_ssh && !s.floats.holds(View::Files) {
        files_show(s, Some(View::Files))
    } else {
        files_click(s)
    }
}

/// What a drag of the Files icon carries: every file view not in its own window, as one place
/// (the docked ones leave their places, the hidden ones come along), its drawn tab the drawn tab
/// of the first file place on the sides, else the one remembered, else This computer. None when
/// every file view is in its own window.
fn files_group(s: RailState) -> Option<Cell> {
    let members = files_free(s);
    if members == 0 {
        return None;
    }
    let docked = Side::ALL.into_iter().find_map(|side| {
        s.sides
            .get(side)?
            .cells()
            .find(|c| c.active.family() == Family::Files)
            .map(|c| c.active)
    });
    let active = docked
        .or(s.last.files.active())
        .filter(|v| members & v.bit() != 0)
        .or_else(|| views_in(members).next())?;
    Some(Cell { active, members })
}

/// The Files icon dropped on a zone: the file views move there as one place with their tabs
/// (the owner's design: the same zones as any icon). The edge strip of an open side adds the
/// place there as the outer one (the side's other place gives way); of an empty or collapsed
/// side, alone. A docked view's upper or lower quarter stacks the place above or below that
/// view's place; its middle takes that place (its views are hidden). A file view's own middle
/// gathers every file view in its place as tabs; its upper or lower quarter gathers them as one
/// place above or below the side's other place ([`files_stack_partner`]), alone on the side
/// when there is none. A left or right quarter does the same side by side (the owner's design,
/// step 4): the place beside that view's place, on that side of it; on a file view, beside the
/// side's other place, alone when there is none. A middle drop that leaves two places keeps how
/// they sat. Let go outside every zone nothing happens: "Own windows" is in the
/// icon's menu ([`files_choose`]), so a slip of the mouse never opens three windows.
pub fn files_place(s: RailState, z: Zone) -> RailState {
    s.placed(files_place_any(s, z))
}

fn files_place_any(s: RailState, z: Zone) -> RailState {
    let Some(group) = files_group(s) else {
        return s;
    };
    let rest = sides_without(s.sides, group.members);
    match z {
        Zone::OwnWindow => s,
        Zone::Edge(side) => {
            let mode = match rest.get(side) {
                Some(m) if s.open => {
                    let partner = m.cells().next();
                    let cells = match side {
                        Side::Left => [Some(group), partner],
                        Side::Right => [partner, Some(group)],
                        // Along the bottom: added at its right end.
                        Side::Bottom => [partner, Some(group)],
                    };
                    PanelMode::from_cells(cells.into_iter().flatten())
                }
                _ => PanelMode::from_cells([group]),
            };
            let Some(mode) = mode else {
                return s;
            };
            let held = views_in(group.members).any(|v| s.sides.holds(v));
            let base = if s.open || held {
                rest
            } else {
                Sides {
                    left: None,
                    right: None,
                    bottom: None,
                }
            };
            s.with(base.put(side, mode))
        }
        Zone::Above(o) | Zone::Below(o) | Zone::Middle(o) | Zone::Left(o) | Zone::Right(o) => {
            // The place first (above, or left) or second.
            let first = matches!(z, Zone::Above(_) | Zone::Left(_));
            let beside = matches!(z, Zone::Left(_) | Zone::Right(_));
            let Some((side, mode)) = s
                .sides
                .side_of(o)
                .filter(|_| s.open)
                .and_then(|side| Some((side, s.sides.get(side)?)))
            else {
                return s;
            };
            let carried = group.members & o.bit() != 0;
            let cells: Vec<Cell> = match z {
                // In that place: a file view's place gathers them all as its tabs, another
                // family's place is taken (its views hidden). The other place loses its file
                // views (they are in the group).
                Zone::Middle(_) => mode
                    .cells()
                    .filter_map(|c| {
                        if c.holds(o) {
                            Some(group)
                        } else {
                            views_in(group.members).try_fold(c, |c, v| c.without(v))
                        }
                    })
                    .collect(),
                // A quarter of a file view: the side's other place (less the file views) is
                // what they stack against; with none they are alone on the side.
                _ if carried => {
                    let other = stack_partner_cell(mode, group.members);
                    match other {
                        Some(c) if first => vec![group, c],
                        Some(c) => vec![c, group],
                        None => vec![group],
                    }
                }
                // Stacked above or below that place; the side's other place gives way (two at
                // most), as for one view.
                _ => match mode.cell_holding(o) {
                    Some(c) if first => vec![group, c],
                    Some(c) => vec![c, group],
                    None => return s,
                },
            };
            let arrange = match z {
                Zone::Middle(_) => mode.arrange(),
                _ if beside => Arrange::SideBySide,
                _ => Arrange::Stacked,
            };
            match PanelMode::from_cells(cells) {
                Some(next) => s.with(rest.put(side, next.arranged(arrange))),
                None => s,
            }
        }
    }
}

/// The first place of `mode` that is left when the file views of `members` are taken out.
fn stack_partner_cell(mode: PanelMode, members: u8) -> Option<Cell> {
    mode.cells()
        .find_map(|c| views_in(members).try_fold(c, |c, v| c.without(v)))
}

/// What a Files icon drag over a quarter of the file view `o` stacks the file views against:
/// the drawn view of the other place on `o`'s side (its band names it). None when they would be
/// alone on the side, or `o` is not a docked file view the drag carries.
pub fn files_stack_partner(s: RailState, o: View) -> Option<View> {
    let group = files_group(s)?;
    if group.members & o.bit() == 0 || !s.open {
        return None;
    }
    let mode = s.sides.get(s.sides.side_of(o)?)?;
    stack_partner_cell(mode, group.members).map(|c| c.active)
}

/// Would the Files icon let go on `side`'s edge strip add its place to what the side shows (its
/// band says so)? Not when the side is empty or collapsed, or holds only file views.
pub fn files_edge_adds(s: RailState, side: Side) -> bool {
    s.open && sides_without(s.sides, files_free(s)).get(side).is_some()
}

/// The entries of the Files icon's menu: Dock left, Dock right and Dock bottom (the file views
/// as one place alone there), Own windows (each docked one in a window of its own) and Hide (when
/// some are docked). Only choices that change something.
pub fn files_menu_choices(s: RailState) -> Vec<Choice> {
    let mut out = Vec::new();
    for c in [
        Choice::Dock(Side::Left),
        Choice::Dock(Side::Right),
        Choice::Dock(Side::Bottom),
        Choice::OwnWindow,
        Choice::Hide,
    ] {
        if !files_choose(s, c).same(s) {
            out.push(c);
        }
    }
    out
}

/// What a choice from the Files icon's menu does.
pub fn files_choose(s: RailState, c: Choice) -> RailState {
    match c {
        Choice::Dock(side) => match files_group(s) {
            Some(group) => s.placed({
                let rest = sides_without(s.sides, group.members);
                let held = views_in(group.members).any(|v| s.sides.holds(v));
                let base = if s.open || held {
                    rest
                } else {
                    Sides {
                        left: None,
                        right: None,
                        bottom: None,
                    }
                };
                match PanelMode::from_cells([group]) {
                    Some(m) => s.with(base.put(side, m)),
                    None => s,
                }
            }),
            None => s,
        },
        // The docked ones only: a hidden file view stays hidden.
        Choice::OwnWindow => s.placed(
            View::FILES
                .into_iter()
                .filter(|v| s.open && s.sides.holds(*v))
                .fold(s, RailState::own_window),
        ),
        Choice::Hide => files_hide(s),
        Choice::StackWith(o) => files_place(s, Zone::Below(o)),
    }
}

/// Where a dragged rail icon (or a dragged tab: the same payload) can be dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    /// The strip at that edge of the window: the view alone on that side.
    Edge(Side),
    /// The upper quarter of a docked view: stacked above its place (on its side).
    Above(View),
    /// The middle half of a docked view: a tab of its place when the two are one [`Family`],
    /// else in that place instead of what it held ([`middle_joins`]).
    Middle(View),
    /// The lower quarter of a docked view: stacked below its place.
    Below(View),
    /// The left quarter of a docked view: in a place of its own beside that view's place, on its
    /// left (the two side by side; the side's other place gives way).
    Left(View),
    /// The right quarter of a docked view: beside its place, on its right.
    Right(View),
    /// Anywhere outside the zones above (over the terminal, or outside the window): the view in
    /// a window of its own. Over the rail itself a drop cancels instead.
    OwnWindow,
}

/// Does `v` dropped on the middle of `o` join it as a tab (true), or take its place (false)?
/// The same [`Family`] joins: the file views, the bookmark list's two views.
pub fn middle_joins(v: View, o: View) -> bool {
    v.family() == o.family()
}

/// A rail icon dropped on a zone: the view moves there and leaves where it was. On a docked
/// view's upper or lower quarter it is stacked with that view's place (the place keeps its tabs);
/// on its left or right quarter it is put beside that place, side by side, on that side of it;
/// either way the side's other place gives way (never more than two places, also when the two
/// were side by side: a drop on the lower quarter of one of them stacks below that one). On its middle half it joins that
/// place as the active tab ([`middle_joins`]), or takes the place, whose views are hidden (the
/// view drawn as one with it, Bookmarks with Recent, comes along as a tab of that place). A zone
/// that no longer applies (the view under it is gone) changes nothing. The dragged view itself:
/// its middle (or the middle of a place it is a tab of) makes it the active tab; its upper or
/// lower quarter takes it out of its place, stacked above or below the rest of it, when that
/// place has other tabs, and changes nothing when it has none. Docking a view that is in its own
/// window closes that window.
pub fn place(s: RailState, v: View, z: Zone) -> RailState {
    on_purpose(s, v, place_any(s, v, z))
}

/// `next`, decided from `s` by placing `v` (a drag, a menu choice): a file view placed on
/// purpose is recorded as such ([`LastSides::placed`]); any other view taking the file
/// views' place hides them as a side effect ([`LastSides::moved`]).
fn on_purpose(s: RailState, v: View, next: RailState) -> RailState {
    if v.family() == Family::Files {
        s.placed(next)
    } else {
        next
    }
}

fn place_any(s: RailState, v: View, z: Zone) -> RailState {
    match z {
        Zone::OwnWindow => s.own_window(v),
        Zone::Edge(side) => s.show(side, edge_mode(s, side, v)),
        Zone::Above(o) | Zone::Below(o) | Zone::Middle(o) | Zone::Left(o) | Zone::Right(o) => {
            let Some((side, mode)) = s
                .sides
                .side_of(o)
                .filter(|_| s.open)
                .and_then(|side| Some((side, s.sides.get(side)?)))
            else {
                return s;
            };
            let next = match z {
                Zone::Middle(_) if mode.cell_of(o) == mode.cell_of(v) => mode.activate(v),
                Zone::Middle(_) if middle_joins(v, o) => mode.with_tab(o, v),
                // In that place instead. The view drawn as one with it (Bookmarks with Recent)
                // comes along as a tab of the new place, wherever it was on the sides: the two
                // are never on different sides, and moving one never hides the other.
                Zone::Middle(_) => {
                    let m = mode.replacing_cell(o, v);
                    match View::RAIL
                        .into_iter()
                        .find(|p| draws_as_one(v, *p) && s.sides.holds(*p))
                    {
                        Some(p) => m.with_tab(v, p).activate(v),
                        None => m,
                    }
                }
                // Beside its place, left or right: side by side (Bookmarks and Recent, drawn as
                // one list, are stacked: `PanelMode::arranged`).
                Zone::Left(_) | Zone::Right(_) => {
                    mode.next_to(o, v, matches!(z, Zone::Left(_)), Arrange::SideBySide)
                }
                _ => mode.beside(o, v, matches!(z, Zone::Above(_))),
            };
            if next == mode && o == v {
                return s;
            }
            s.show(side, next)
        }
    }
}

/// What a side shows after `v` is dropped on its edge strip: `v` added below the view there (the
/// owner's report: the strip overlaps the open side, and a drop there that replaced the view
/// looked like a failed stack). A second place there gives way to it (never more than two); the
/// place it is added beside keeps its tabs. An empty or collapsed side shows `v` alone; one that
/// already holds `v` stays as it is, with `v` the active tab of its place.
pub fn edge_mode(s: RailState, side: Side, v: View) -> PanelMode {
    // The view whose place stays with it: one drawn as one with it (Bookmarks with Recent, never
    // parted), else the first place.
    let partner = |m: PanelMode| {
        m.members()
            .find(|w| draws_as_one(v, *w))
            .unwrap_or(m.first())
    };
    match s.sides.get(side) {
        Some(m) if s.open && m.holds(v) => m.activate(v),
        // On the outer edge: the dragged view is the outer one (on the left first, on the right
        // second). Server and This computer added that way sit side by side (the owner wants
        // the other browser alongside); anything else is stacked.
        Some(m) if s.open => {
            let next = m.beside(partner(m), v, side == Side::Left);
            if matches!(v, View::Files | View::LocalFiles)
                && matches!(next.browsers(), Some(Browsers::Both { .. }))
            {
                next.arranged(Arrange::SideBySide)
            } else {
                next
            }
        }
        _ => PanelMode::alone(v),
    }
}

/// Does a drop of `v` on `side`'s edge strip add it to what the side shows (its band says so)?
/// Not when the side is empty or collapsed (alone there), nor when `v` is there already (drawn
/// or as a tab).
pub fn edge_adds(s: RailState, side: Side, v: View) -> bool {
    s.open && s.sides.get(side).is_some_and(|m| !m.holds(v))
}

/// The zones a side offers while an icon is dragged, top to bottom, each with its share of the
/// side's height: for each drawn view the upper quarter of its height (stack above), the middle
/// half (a tab of its place, or in its place: [`Zone::Middle`]) and the lower quarter (stack
/// below). None: the side is empty and only its edge strip takes a drop. `first_share` is the
/// first view's share of the height as drawn (its tab row included).
pub fn side_zones(mode: Option<PanelMode>, first_share: f32) -> Vec<(Zone, f32)> {
    let Some(m) = mode else {
        return Vec::new();
    };
    let first = match m.second() {
        Some(_) => unit(first_share),
        None => 1.0,
    };
    let mut out = Vec::with_capacity(6);
    for (v, share) in
        std::iter::once((m.first(), first)).chain(m.second().map(|b| (b, 1.0 - first)))
    {
        out.push((Zone::Above(v), share / 4.0));
        out.push((Zone::Middle(v), share / 2.0));
        out.push((Zone::Below(v), share / 4.0));
    }
    out
}

/// The width of the strip at each edge of the window's body (inside an attached toolbar) that
/// takes a dragged icon: the view alone on that side.
pub const EDGE_STRIP: f32 = 56.0;

/// The edge strip under `x`, for a body row from `start` to `end` (window coordinates, the
/// toolbar left out): None between the strips.
pub fn edge_at(x: f32, start: f32, end: f32) -> Option<Side> {
    if !x.is_finite() || x < start || x >= end {
        None
    } else if x < start + EDGE_STRIP {
        Some(Side::Left)
    } else if x >= end - EDGE_STRIP {
        Some(Side::Right)
    } else {
        None
    }
}

// ------------------------------------------------------------ the bottom dock (step 5)

/// The bottom dock's height the first time (logical pixels): a browser with a tab row and a
/// few rows.
pub const BOTTOM_DEFAULT_H: f32 = 240.0;
/// The least height the bottom dock is given (a browser's path, header and a couple of rows);
/// a window too short for it and [`BOTTOM_KEEP_ABOVE`] gets less (see [`bottom_height`]).
pub const BOTTOM_MIN_H: f32 = 120.0;
/// What the bottom dock always leaves above it for the terminal area and the sides. A toolbar
/// attached left or right is not above the dock (it runs the body's whole height beside it:
/// [`bottom_span`]), so it asks for nothing more.
pub const BOTTOM_KEEP_ABOVE: f32 = 160.0;

/// Where the bottom dock runs across a window `win_w` wide (window x, from and to): between a
/// toolbar attached at the left or right edge and the other edge (that toolbar runs the body's
/// whole height, from under the tab bar down to the status bar, beside the sides and the dock);
/// across the whole width with the toolbar at the top or the bottom, or floating. `left` and
/// `right` are what the attached toolbar takes at each edge (`rail_place::insets`).
pub fn bottom_span(win_w: f32, left: f32, right: f32) -> (f32, f32) {
    let w = sane(win_w);
    let l = sane(left).min(w);
    let r = sane(right).min(w - l);
    (l, w - r)
}

/// The height a left or right side is planned at before it is first drawn: the window's body
/// (`body_h`: below the tab bar and the global toolbar, above the status bar) less a toolbar
/// attached at the top or the bottom (`toolbar`) and what the bottom dock takes with its grip
/// (`dock`); never below 0. A toolbar attached left or right takes no height.
pub fn side_height(body_h: f32, toolbar: f32, dock: f32) -> f32 {
    (sane(body_h) - sane(toolbar) - sane(dock)).max(0.0)
}

/// A height read from the settings (`keys::BOTTOM_HEIGHT`): a number, never below the least
/// height. None for anything else (the default is kept).
pub fn stored_bottom_height(v: f64) -> Option<f32> {
    (v.is_finite() && v > 0.0).then(|| (v as f32).clamp(BOTTOM_MIN_H, 100_000.0))
}

/// The height the bottom dock is drawn at: the user's `stored` height, fitted to a body `room`
/// high (the terminal area, the sides and the dock together): at most what leaves
/// [`BOTTOM_KEEP_ABOVE`] above it, at least [`BOTTOM_MIN_H`] while the window has room for that,
/// else what is left (0 in a window shorter than what it keeps above). The stored height is not
/// changed by a short window: it comes back when the window grows.
pub fn bottom_height(stored: f32, room: f32) -> f32 {
    let room = sane(room);
    let most = (room - BOTTOM_KEEP_ABOVE).max(0.0);
    let want = if stored.is_finite() {
        stored.max(BOTTOM_MIN_H)
    } else {
        BOTTOM_DEFAULT_H
    };
    want.min(most)
}

/// The height the bottom dock's grip asks for when dragged to `pointer` (window y) in a body
/// that ends at `bottom` and is `room` high: what is below the pointer, kept between the least
/// height and what leaves [`BOTTOM_KEEP_ABOVE`] (the least height when the window is too short
/// for both: that is stored, and drawn as [`bottom_height`] fits it).
pub fn bottom_height_at(pointer: f32, bottom: f32, room: f32) -> f32 {
    if !pointer.is_finite() || !bottom.is_finite() {
        return BOTTOM_DEFAULT_H;
    }
    let most = (sane(room) - BOTTOM_KEEP_ABOVE).max(BOTTOM_MIN_H);
    (bottom - pointer).clamp(BOTTOM_MIN_H, most)
}

/// The height of the band along the window's bottom edge that docks a dragged view along the
/// bottom: thin, so the lower quarters of the views above it keep their drops.
pub const BOTTOM_BAND: f32 = 22.0;

/// Where the band along the bottom runs across (window x): under the terminal area only, between
/// the two sides as drawn (`left_w`, `right_w`; the right one with the drawer beside it), and
/// clear of the left and right edge strips, in a body row from `start` to `end`. None: no room.
pub fn bottom_band_span(start: f32, end: f32, left_w: f32, right_w: f32) -> Option<(f32, f32)> {
    let a = start + left_w.max(EDGE_STRIP);
    let b = end - right_w.max(EDGE_STRIP);
    ([a, b].iter().all(|v| v.is_finite()) && b > a).then_some((a, b))
}

/// Is `(x, y)` on the band along the window's bottom edge that docks a dragged view along the
/// bottom ("Dock along the bottom")? It runs across `span` ([`bottom_band_span`]) and is
/// [`BOTTOM_BAND`] high, up from `bottom`, the end of the body row. Only while no dock is drawn
/// along the bottom: a drawn dock takes drops by its own zones.
pub fn bottom_band_at(x: f32, y: f32, span: Option<(f32, f32)>, bottom: f32) -> bool {
    let Some((start, end)) = span else {
        return false;
    };
    [x, y, bottom].iter().all(|v| v.is_finite())
        && y < bottom
        && y >= bottom - BOTTOM_BAND
        && x >= start
        && x < end
}

/// The drop zones of the bottom dock: its places sit side by side, so a view's upper and lower
/// quarters mean nothing there; they are part of its middle (a tab of its place, or in its
/// place). The left and right quarters stay (beside it, on that side).
pub fn bottom_columns(cols: Vec<BandColumn>) -> Vec<BandColumn> {
    cols.into_iter()
        .map(|(w, bands)| {
            let mut out: Vec<(Option<Zone>, f32)> = Vec::with_capacity(bands.len());
            for (z, len) in bands {
                let z = z.map(|z| match z {
                    Zone::Above(v) | Zone::Below(v) => Zone::Middle(v),
                    other => other,
                });
                match out.last_mut() {
                    Some((last, l)) if *last == z && z.is_some() => *l += len,
                    _ => out.push((z, len)),
                }
            }
            (w, out)
        })
        .collect()
}

/// Where the running transfers of the two file lists are drawn ([`strips_for`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripsAt {
    /// Each list has its own strip under it (stacked, one at a time, or apart).
    Each,
    /// This computer and Server sit side by side as the browser pair (on a side, or along the
    /// bottom): one strip runs under the pair across both lists and shows the rows of either
    /// (each row says its direction); neither list draws its own.
    Merged,
}

/// Where the strips go for a files area laid out by `plan`: one merged strip when both lists
/// are drawn side by side, else one under each list (the owner's design, step 5).
pub fn strips_for(plan: &DockPlan) -> StripsAt {
    if plan.side_by_side && plan.local.is_shown() && plan.remote.is_shown() {
        StripsAt::Merged
    } else {
        StripsAt::Each
    }
}

/// The zone at `frac` of a side's height (0 at its top) among `zones` as [`side_zones`] gives
/// them (each with its share, top to bottom). None for a side that offers none.
#[cfg(test)]
pub fn zone_at_share(zones: &[(Zone, f32)], frac: f32) -> Option<Zone> {
    let frac = if frac.is_finite() { frac } else { 0.0 };
    let mut top = 0.0;
    for (z, share) in zones {
        top += share;
        if frac < top {
            return Some(*z);
        }
    }
    zones.last().map(|(z, _)| *z)
}

/// One drawn place's stretch of a side, top to bottom, in pixels: `height` high, with its tab
/// rows `rows` high starting `rows_at` from its top (`rows` 0: no tab row).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlaceSpan {
    /// The place's drawn view.
    pub view: View,
    pub height: f32,
    pub rows_at: f32,
    pub rows: f32,
}

/// How a side with two places is drawn, for [`place_spans`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpanLayout {
    /// Two slots stacked, each with its rows at its top: one keeps `fixed` px (rows not
    /// counted; the first slot when `fixed_first`), the other takes the rest; a divider
    /// (`metrics::GRIP`) between them when `divider`.
    Slots {
        fixed: f32,
        fixed_first: bool,
        divider: bool,
    },
    /// Server and This computer stacked in one files area: `head` px of toolbar (and note),
    /// then the switch bar when one browser is folded, then each shown browser's half with its
    /// row at its top (the first is `first` px high without its row), a divider between two.
    FilesStacked {
        head: f32,
        first: Part,
        second: Part,
    },
    /// Two places side by side (the browser pair, or any two places): each has the side's whole
    /// height, with its row `rows_at` from its top (under the files toolbar for the browser pair,
    /// at the top of its column otherwise). The bands are then laid out in two columns
    /// ([`band_columns`]).
    Columns { rows_at: f32 },
    /// One list for both (Bookmarks with Recent): halves, no rows.
    OneList,
}

/// Each place's stretch of a side of `full_h` px as it is drawn, top to bottom (`a` the first
/// place's drawn view with rows `row_a` px high, `b` the second's), for [`side_bands`]. A place
/// that is not drawn (a browser folded to the switch) gets no height.
pub fn place_spans(
    a: View,
    b: Option<(View, f32)>,
    row_a: f32,
    full_h: f32,
    layout: SpanLayout,
) -> Vec<PlaceSpan> {
    let full_h = if full_h.is_finite() {
        full_h.max(0.0)
    } else {
        0.0
    };
    let span = |view, height: f32, rows_at, rows| PlaceSpan {
        view,
        height,
        rows_at,
        rows,
    };
    let Some((b, row_b)) = b else {
        return vec![span(a, full_h, 0.0, row_a)];
    };
    let g = metrics::GRIP;
    // The first place's height, its rows' offset and height, the second's rows' offset and
    // height.
    let (first_h, a_at, a_rows, b_at, b_rows) = match layout {
        SpanLayout::Slots {
            fixed,
            fixed_first,
            divider,
        } => {
            let grip = if divider { g } else { 0.0 };
            let first_h = if fixed_first {
                row_a + fixed
            } else {
                full_h - (grip + row_b + fixed)
            };
            (first_h, 0.0, row_a, grip, row_b)
        }
        SpanLayout::FilesStacked {
            head,
            first,
            second,
        } => match (first.is_shown(), second.is_shown()) {
            (true, true) => (head + row_a + first.size(), head, row_a, g, row_b),
            (true, false) => {
                // The switch bar (if any) above the first browser.
                let bar = if second == Part::Bar {
                    metrics::BAR
                } else {
                    0.0
                };
                (full_h, head + bar, row_a, 0.0, 0.0)
            }
            (false, true) => {
                let bar = if first == Part::Bar {
                    metrics::BAR
                } else {
                    0.0
                };
                // The first browser is not drawn: the second has the whole side.
                return vec![span(a, 0.0, 0.0, 0.0), span(b, full_h, head + bar, row_b)];
            }
            (false, false) => (full_h, 0.0, 0.0, 0.0, 0.0),
        },
        SpanLayout::Columns { rows_at } => {
            let at = if rows_at.is_finite() {
                rows_at.max(0.0)
            } else {
                0.0
            };
            return vec![span(a, full_h, at, row_a), span(b, full_h, at, row_b)];
        }
        SpanLayout::OneList => (full_h / 2.0, 0.0, 0.0, 0.0, 0.0),
    };
    let first_h = if first_h.is_finite() {
        first_h.clamp(0.0, full_h)
    } else {
        0.0
    };
    vec![
        span(a, first_h, a_at, a_rows),
        span(b, full_h - first_h, b_at, b_rows),
    ]
}

/// The drop bands of a side while an icon (or a tab) is dragged, top to bottom, each with its
/// height in pixels. For each place: the upper quarter, the middle half and the lower quarter of
/// its height less its tab rows ([`side_zones`]); the tab rows themselves are a gap (None). A tab
/// let go on its own row (a click that moved a few pixels) lands on the row, which cancels the
/// drag, never on a zone that would split its place.
pub fn side_bands(spans: &[PlaceSpan]) -> Vec<(Option<Zone>, f32)> {
    let mut out: Vec<(Option<Zone>, f32)> = Vec::new();
    for s in spans {
        let h = if s.height.is_finite() {
            s.height.max(0.0)
        } else {
            0.0
        };
        let rows = if s.rows.is_finite() {
            s.rows.clamp(0.0, h)
        } else {
            0.0
        };
        let at = if s.rows_at.is_finite() {
            s.rows_at.clamp(0.0, h - rows)
        } else {
            0.0
        };
        let rest = h - rows;
        let zones = [
            (Zone::Above(s.view), rest / 4.0),
            (Zone::Middle(s.view), rest / 2.0),
            (Zone::Below(s.view), rest / 4.0),
        ];
        // The zones laid over the place with the gap put in at `at` (a zone it falls in is cut
        // in two around it).
        let mut top = 0.0;
        let mut gap_done = rows <= 0.0;
        for (z, len) in zones {
            if !gap_done && at < top + len {
                let before = (at - top).max(0.0);
                if before > 0.0 {
                    out.push((Some(z), before));
                }
                out.push((None, rows));
                gap_done = true;
                let after = len - before;
                if after > 0.0 {
                    out.push((Some(z), after));
                }
            } else if len > 0.0 {
                out.push((Some(z), len));
            }
            top += len;
        }
        if !gap_done {
            out.push((None, rows));
        }
    }
    out
}

/// The band at `frac` of a side's height (0 at its top) among `bands` (heights in any unit,
/// [`side_bands`]): Some(Some(zone)), Some(None) over a tab row (nothing happens), None for a
/// side that offers none.
pub fn band_at_share(bands: &[(Option<Zone>, f32)], frac: f32) -> Option<Option<Zone>> {
    let total: f32 = bands.iter().map(|b| b.1).sum();
    if bands.is_empty() || total <= 0.0 || !total.is_finite() {
        return None;
    }
    let y = if frac.is_finite() { frac } else { 0.0 } * total;
    let mut top = 0.0;
    for (z, len) in bands {
        top += len;
        if y < top {
            return Some(*z);
        }
    }
    bands.last().map(|(z, _)| *z)
}

/// One column of a side's drop bands: its share of the side's width, and its bands top to
/// bottom ([`side_bands`]).
pub type BandColumn = (f32, Vec<(Option<Zone>, f32)>);

/// The share of a quarter at each side of a place that puts a view beside it ([`Zone::Left`],
/// [`Zone::Right`]); the middle half is cut into the bands of [`side_bands`].
pub const BESIDE_SHARE: f32 = 0.25;

/// The drop bands of a side in columns: one column for places stacked, one per place when
/// `columns` (the two places' drawn widths) says they sit side by side.
pub fn band_columns(spans: &[PlaceSpan], columns: Option<(f32, f32)>) -> Vec<BandColumn> {
    match (spans, columns) {
        ([a, b], Some((wa, wb))) => {
            let (wa, wb) = (sane(wa), sane(wb));
            let fa = if wa + wb > 0.0 { wa / (wa + wb) } else { 0.5 };
            vec![(fa, side_bands(&[*a])), (1.0 - fa, side_bands(&[*b]))]
        }
        _ => vec![(1.0, side_bands(spans))],
    }
}

/// The columns of an even split of `mode` (before a side is drawn): each place an equal share,
/// side by side or stacked as its arrangement says.
pub fn even_columns(mode: Option<PanelMode>) -> Vec<BandColumn> {
    let Some(m) = mode else {
        return Vec::new();
    };
    let some = |zs: Vec<(Zone, f32)>| zs.into_iter().map(|(z, s)| (Some(z), s)).collect();
    match (m.arrange(), m.second()) {
        (Arrange::SideBySide, Some(b)) => vec![
            (
                0.5,
                some(side_zones(Some(PanelMode::alone(m.first())), 1.0)),
            ),
            (0.5, some(side_zones(Some(PanelMode::alone(b)), 1.0))),
        ],
        _ => vec![(1.0, some(side_zones(mode, 0.5)))],
    }
}

/// The view a zone on a docked view is about.
fn zone_view(z: Zone) -> Option<View> {
    match z {
        Zone::Above(v) | Zone::Middle(v) | Zone::Below(v) | Zone::Left(v) | Zone::Right(v) => {
            Some(v)
        }
        Zone::Edge(_) | Zone::OwnWindow => None,
    }
}

/// The three strips of one column as drawn, left to right: its left quarter (each place's
/// [`Zone::Left`], one band per place), its middle half (the bands as they are) and its right
/// quarter ([`Zone::Right`]). The tab rows stay gaps in all three, so a tab let go on its own
/// row never lands beside its place.
pub fn column_strips(bands: &[(Option<Zone>, f32)]) -> [Vec<(Option<Zone>, f32)>; 3] {
    let outer = |to: fn(View) -> Zone| {
        let mut out: Vec<(Option<Zone>, f32)> = Vec::new();
        for (z, len) in bands {
            let z = z.and_then(zone_view).map(to);
            match out.last_mut() {
                // One band for a place: its upper, middle and lower bands are one stretch.
                Some((last, l)) if *last == z && z.is_some() => *l += len,
                _ => out.push((z, *len)),
            }
        }
        out
    };
    [outer(Zone::Left), bands.to_vec(), outer(Zone::Right)]
}

/// The zone under the point at `fx` of a side's width and `fy` of its height (0 at its left and
/// top) among `cols` ([`band_columns`]): in a place's left or right quarter it is put beside
/// that place, in the middle half the band's zone. Some(None) over a tab row (nothing
/// happens), None for a side that offers none.
pub fn zone_in_columns(cols: &[BandColumn], fx: f32, fy: f32) -> Option<Option<Zone>> {
    let total: f32 = cols.iter().map(|c| sane(c.0)).sum();
    if cols.is_empty() || total <= 0.0 || !total.is_finite() {
        return None;
    }
    let x = if fx.is_finite() { fx } else { 0.5 } * total;
    let mut left = 0.0;
    let mut pick = cols.len() - 1;
    for (i, (share, _)) in cols.iter().enumerate() {
        if x < left + sane(*share) {
            pick = i;
            break;
        }
        left += sane(*share);
    }
    let (share, bands) = &cols[pick];
    let share = sane(*share);
    let within = if share > 0.0 {
        ((x - left) / share).clamp(0.0, 1.0)
    } else {
        0.5
    };
    let z = band_at_share(bands, fy)?;
    Some(z.map(|z| match zone_view(z) {
        Some(v) if within < BESIDE_SHARE => Zone::Left(v),
        Some(v) if within >= 1.0 - BESIDE_SHARE => Zone::Right(v),
        _ => z,
    }))
}

/// A side's own width, remembered when it was widened to fit two places side by side, so it
/// goes back when the side no longer shows two places side by side (the pair broke or was
/// stacked). Each side keeps the width it had and the width it was widened to: the width goes
/// back only while the side is still that wide, so a width set in between (a drag, a reload of
/// the settings, another window, an import) is never overwritten.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Widened([Option<(f32, f32)>; 2]);

impl Widened {
    fn at(side: Side) -> usize {
        usize::from(side == Side::Right)
    }

    /// `side`, `width` wide, made wide enough for two lists side by side: the new width (never
    /// narrower). When it grew, its old width and the new one are remembered.
    pub fn widen(self, side: Side, width: f32) -> (Widened, f32) {
        let need = side_by_side_width();
        if !width.is_finite() || width >= need {
            return (self, width);
        }
        let mut out = self;
        out.0[Self::at(side)] = Some((width, need));
        (out, need)
    }

    /// The user set `side`'s width: nothing to give back there.
    pub fn forget(self, side: Side) -> Widened {
        let mut out = self;
        out.0[Self::at(side)] = None;
        out
    }

    /// After the sides changed to `sides`, with the sides `widths` wide now: the width each
    /// side goes back to (where it was widened, no longer shows two places side by side, and
    /// is still the width it was widened to), and what is still remembered.
    pub fn after(self, sides: Sides, widths: [f32; 2]) -> (Widened, [Option<f32>; 2]) {
        let mut out = self;
        let mut back = [None, None];
        for side in Side::BOTH {
            let i = Self::at(side);
            let sbs = sides
                .get(side)
                .is_some_and(|m| m.arrange() == Arrange::SideBySide);
            if sbs {
                continue;
            }
            if let Some((old, to)) = out.0[i].take()
                && (widths[i] - to).abs() <= 0.5
            {
                back[i] = Some(old);
            }
        }
        (out, back)
    }
}

/// What the panel remembers beyond the sides themselves, saved with them under
/// [`keys::MEMORY`] so a restart or a new window starts with it: where the Files icon hid the
/// file views and which ones the user closed, the last side of every view ([`LastSides`]), and
/// the widths the sides had before they were widened for two places side by side ([`Widened`]).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct PanelMemory {
    pub last: LastSides,
    pub widened: Widened,
    /// Where the Quick commands drawer goes back to ([`QuickBack`]), remembered with the layout it
    /// was remembered for, like the rest.
    pub quick: QuickBack,
}

const MEMORY_VERSION: &str = "v1";

/// The sides' views as one word (`left|right|bottom`, each as [`PanelMode::to_list`]).
fn sides_word(s: Sides) -> String {
    let list = |m: Option<PanelMode>| m.map_or_else(String::new, PanelMode::to_list);
    format!("{}|{}|{}", list(s.left), list(s.right), list(s.bottom))
}

/// The bits of the file views (the only views a remembered place may hold).
fn files_mask() -> u8 {
    View::FILES.into_iter().fold(0, |b, v| b | v.bit())
}

impl PanelMemory {
    /// The stored word: `v1;p=<the saved sides it goes with: left|right|bottom lists>;
    /// s=<last side per view: L, R or B>;c=<closed bits>;h=<hidden bits>;
    /// a=<arrangement per side: s stacked, b side by side>;k=<six places, `-` or
    /// active:members>;w=<per side `old:wide` width or `-`>`. `saved` is the layout saved
    /// with it (views in windows left out).
    pub fn to_setting(self, saved: Sides) -> String {
        let files = self.last.files;
        let sides: String = self
            .last
            .sides
            .iter()
            .map(|s| match s {
                Side::Left => 'L',
                Side::Right => 'R',
                Side::Bottom => 'B',
            })
            .collect();
        let arrange: String = files
            .arrange
            .iter()
            .map(|a| match a {
                Arrange::Stacked => 's',
                Arrange::SideBySide => 'b',
            })
            .collect();
        let cells: Vec<String> = files
            .cells
            .iter()
            .flatten()
            .map(|c| {
                c.map_or_else(
                    || "-".to_string(),
                    |c| format!("{}:{}", c.active.index(), c.members),
                )
            })
            .collect();
        let widths: Vec<String> = self
            .widened
            .0
            .iter()
            .map(|w| w.map_or_else(|| "-".to_string(), |(a, b)| format!("{a}:{b}")))
            .collect();
        let mut word = format!(
            "{MEMORY_VERSION};p={};s={sides};c={};h={};a={arrange};k={};w={}",
            sides_word(saved),
            self.last.closed,
            files.hidden,
            cells.join(","),
            widths.join(",")
        );
        if let Some(q) = self.quick.to_word() {
            word.push_str(";q=");
            word.push_str(&q);
        }
        word
    }

    /// The memory a stored word holds, for the layout `saved`; None for anything that is not
    /// one of this version's (another version, a cut or edited word, bits that are not file
    /// views) and for a word written for other sides (the sides were edited since: what it
    /// remembers is not about this layout).
    pub fn parse(s: &str, saved: Sides) -> Option<PanelMemory> {
        let mut parts = s.split(';');
        if parts.next()? != MEMORY_VERSION {
            return None;
        }
        let mut field =
            |name: &str| -> Option<&str> { parts.next()?.strip_prefix(name)?.strip_prefix('=') };
        if field("p")? != sides_word(saved) {
            return None;
        }
        let sides = field("s")?;
        let closed: u8 = field("c")?.parse().ok()?;
        let hidden: u8 = field("h")?.parse().ok()?;
        let arrange = field("a")?;
        let cells = field("k")?;
        let widths = field("w")?;
        let quick = match parts.next() {
            None => QuickBack::Unknown,
            Some(q) => {
                // A value this version does not know is "unknown", not a damaged word.
                let quick = q
                    .strip_prefix("q=")
                    .and_then(QuickBack::parse_word)
                    .unwrap_or(QuickBack::Unknown);
                if parts.next().is_some() {
                    return None;
                }
                quick
            }
        };
        let mask = files_mask();
        if closed & !mask != 0 || hidden & !mask != 0 {
            return None;
        }
        let mut out = PanelMemory::default();
        if sides.chars().count() != View::RAIL.len() {
            return None;
        }
        for (i, c) in sides.chars().enumerate() {
            out.last.sides[i] = match c {
                'L' => Side::Left,
                'R' => Side::Right,
                'B' => Side::Bottom,
                _ => return None,
            };
        }
        if arrange.chars().count() != 3 {
            return None;
        }
        for (i, c) in arrange.chars().enumerate() {
            out.last.files.arrange[i] = match c {
                's' => Arrange::Stacked,
                'b' => Arrange::SideBySide,
                _ => return None,
            };
        }
        let cells: Vec<&str> = cells.split(',').collect();
        if cells.len() != 6 {
            return None;
        }
        let mut placed = 0u8;
        for (n, c) in cells.into_iter().enumerate() {
            if c == "-" {
                continue;
            }
            let (active, members) = c.split_once(':')?;
            let active = View::RAIL.get(active.parse::<usize>().ok()?).copied()?;
            let members: u8 = members.parse().ok()?;
            if members == 0 || members & !mask != 0 || members & active.bit() == 0 {
                return None;
            }
            placed |= members;
            out.last.files.cells[n / 2][n % 2] = Some(Cell { active, members });
        }
        if hidden & !placed != 0 {
            return None;
        }
        out.last.files.hidden = hidden;
        out.last.closed = closed;
        let widths: Vec<&str> = widths.split(',').collect();
        if widths.len() != 2 {
            return None;
        }
        for (i, w) in widths.into_iter().enumerate() {
            if w == "-" {
                continue;
            }
            let (a, b) = w.split_once(':')?;
            let (a, b): (f32, f32) = (a.parse().ok()?, b.parse().ok()?);
            let ok = |w: f32| w.is_finite() && (MIN_SIDE_WIDTH..=100_000.0).contains(&w);
            if !(ok(a) && ok(b)) {
                return None;
            }
            out.widened.0[i] = Some((a, b));
        }
        out.quick = quick;
        Some(out)
    }
}

/// The panel as the whole app holds it: the layout the user chose and what the panel remembers
/// with it ([`PanelMemory`]: where the Files icon hid the file views, the views the user closed,
/// each view's last side, the widths before a pair widened a side). The owner's decision 1 of
/// the second implicit-state audit: one layout for the app, every window follows it, including
/// what the Files icon brings back. One value with one owner, the window hub ([`PanelHub`] in
/// `window_hub`); every terminal window mirrors it (`Root::panel_follow`) and sends its changes
/// as changes ([`AppPanel::rebase`]), never its whole copy.
///
/// What stays per window: views shown for now (a reveal for a drop, the bookmark shortcuts), the
/// window's drawn widths, and the Quick Commands drawer's way back (`QuickBack`).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct AppPanel {
    /// The sides the user chose (`Root::panel_saved`, no view shown for now) and the dividers.
    /// Never views in their own windows: those have their own owner (`view_window`), so
    /// `floats` is always empty here.
    pub layout: Docking,
    pub memory: PanelMemory,
}

impl AppPanel {
    pub fn new(layout: Docking, memory: PanelMemory) -> AppPanel {
        AppPanel {
            layout: Docking {
                floats: Floats::NONE,
                ..layout
            },
            memory,
        }
    }

    /// A window changed its copy from `before` to `after`: applied to the value held, part by
    /// part (each side, each divider, each view's last side, where the file views were hidden
    /// from, each closed view, each side's width to give back): what the window changed is taken
    /// from it, every other part stays as held, so two windows changing different parts both
    /// keep theirs and a copy that lags behind never puts back an older part. A view the two
    /// changes put on two sides stays on the first ([`Sides::normalized`]).
    pub fn rebase(self, before: AppPanel, after: AppPanel) -> AppPanel {
        AppPanel {
            layout: self.layout.rebase(before.layout, after.layout),
            memory: self.memory.rebase(before.memory, after.memory),
        }
    }

    /// The value after a settings read (an import, an edit of the file, another instance) that
    /// holds the layout `stored` and the memory saved with it (None: none that reads for those
    /// sides). The stored memory is taken; without one, the memory held is kept for the same
    /// sides, and where file views were hidden from is forgotten for other ones
    /// ([`LastSides::after_load`]).
    pub fn read(self, stored: Docking, memory: Option<PanelMemory>) -> AppPanel {
        let layout = AppPanel::new(stored, PanelMemory::default()).layout;
        let memory = match memory {
            Some(m) => m,
            None => PanelMemory {
                last: self
                    .memory
                    .last
                    .after_load(self.layout.sides, layout.sides, None),
                widened: self.memory.widened,
                quick: self
                    .memory
                    .quick
                    .after_load(self.layout.sides, layout.sides),
            },
        };
        AppPanel { layout, memory }
    }
}

/// `after` where a window changed it from `before`, else what is held.
fn pick<T: PartialEq>(held: T, before: T, after: T) -> T {
    if after != before { after } else { held }
}

impl Docking {
    /// [`AppPanel::rebase`] for the layout: per side and per divider. Never views in windows.
    pub fn rebase(self, before: Docking, after: Docking) -> Docking {
        let sides = Sides {
            left: pick(self.sides.left, before.sides.left, after.sides.left),
            right: pick(self.sides.right, before.sides.right, after.sides.right),
            bottom: pick(self.sides.bottom, before.sides.bottom, after.sides.bottom),
        };
        Docking {
            sides: if sides == after.sides {
                sides
            } else {
                sides.normalized()
            },
            split: pick(self.split, before.split, after.split),
            right_split: pick(self.right_split, before.right_split, after.right_split),
            files_split: pick(self.files_split, before.files_split, after.files_split),
            sbs_split: pick(self.sbs_split, before.sbs_split, after.sbs_split),
            beside_split: pick(self.beside_split, before.beside_split, after.beside_split),
            right_beside_split: pick(
                self.right_beside_split,
                before.right_beside_split,
                after.right_beside_split,
            ),
            bottom_beside_split: pick(
                self.bottom_beside_split,
                before.bottom_beside_split,
                after.bottom_beside_split,
            ),
            bottom_split: pick(self.bottom_split, before.bottom_split, after.bottom_split),
            pair_arrange: pick(self.pair_arrange, before.pair_arrange, after.pair_arrange),
            floats: Floats::NONE,
        }
    }
}

impl PanelMemory {
    /// [`AppPanel::rebase`] for the memory: per view, per closed view, per side's width; where
    /// the file views were hidden from is one record (its places only mean something together).
    pub fn rebase(self, before: PanelMemory, after: PanelMemory) -> PanelMemory {
        let mut last = self.last;
        for i in 0..last.sides.len() {
            last.sides[i] = pick(last.sides[i], before.last.sides[i], after.last.sides[i]);
        }
        last.files = pick(last.files, before.last.files, after.last.files);
        let flipped = before.last.closed ^ after.last.closed;
        last.closed = (last.closed & !flipped) | (after.last.closed & flipped);
        let mut widened = self.widened;
        for i in 0..2 {
            widened.0[i] = pick(widened.0[i], before.widened.0[i], after.widened.0[i]);
        }
        PanelMemory {
            last,
            widened,
            quick: pick(self.quick, before.quick, after.quick),
        }
    }
}

/// The app-wide state of the panel ([`AppPanel`]), kept by the window hub, with its one writer.
/// Its states are explicit:
/// * Not read yet (`value` None): there is nothing to show or write. A window keeps what its user
///   does to the sides before its first read as the action itself and does it again on the value
///   read (`Root::panel_or_later`), so what reaches the hub then is a change of the dividers or the
///   widths only (a divider drag): kept (`early`, the last [`PANEL_EARLY_MAX`]) and applied part
///   by part, in order, on top of the first read.
/// * Read: `disk` is what the settings hold as far as the hub knows (the last read taken or write
///   landed) and `value` is it with the changes not on disk yet on top. While they differ (or
///   widths or a write-again wait) a write is due. A write carries `disk` with the value: the
///   writer applies only the parts that differ ([`AppPanel::rebase`]) onto what the settings hold
///   in the same update, so it never writes back a part another writer (an import) changed.
/// * One write in flight at a time (`writing`, numbered: a landing that is not the write in
///   flight, such as an older one after the quit's, changes nothing).
/// * Failed: a write that failed leaves its change waiting, counts (`failures`), and asks for
///   one retry (`retry_due`, [`PanelWriteDone::retry_in`]); until the retry is due no write starts,
///   whatever changes meanwhile (they wait with the rest). The user is told once, at
///   [`PANEL_WRITE_TRIES`] failures in a row.
/// * A read is taken when no write is in flight and it started no earlier than the reload asked
///   for after the last landed write (`fresh_from`): the read becomes `disk`, and the changes
///   waiting are kept on top of it ([`AppPanel::rebase`]), so an import is never refused for a
///   change that waits and a waiting change is never lost to a read.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PanelHub {
    value: Option<AppPanel>,
    disk: Option<AppPanel>,
    /// Changes made before the first read, oldest first.
    early: Vec<(AppPanel, AppPanel)>,
    version: u64,
    /// The write in flight: its number and value.
    writing: Option<(u64, AppPanel)>,
    /// Numbers the writes.
    seq: u64,
    /// Write the value although it is on disk (a layout read in an old form).
    again: bool,
    /// The sides' widths (left, right) waiting to be written with the value: a width a pair
    /// widened is never on disk without the width it gives back (`PanelMemory::widened`).
    widths: [Option<f32>; 2],
    /// Reads from this generation on carry the last landed write.
    fresh_from: u64,
    /// Writes that failed in a row.
    failures: u8,
    /// A write failed and its one retry is not due yet: no write starts.
    retry_wait: bool,
}

/// Writes that fail in a row before the user is told (the hub keeps trying, slower).
pub const PANEL_WRITE_TRIES: u8 = 3;

/// The most changes kept before the first read (the store may never open); the oldest go.
pub const PANEL_EARLY_MAX: usize = 32;

/// How long a failed write waits before it is tried again: 2 s, and 30 s once the user was told
/// (`failures`: the writes failed in a row).
pub fn panel_retry_delay(failures: u8) -> std::time::Duration {
    std::time::Duration::from_secs(if failures < PANEL_WRITE_TRIES { 2 } else { 30 })
}

/// A panel write to do: the value, the value the settings held as far as the hub knew when it
/// started (only what differs is written), the widths, and the write's number.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelWrite {
    pub seq: u64,
    pub value: AppPanel,
    pub disk: AppPanel,
    pub widths: [Option<f32>; 2],
    /// Written although the value is on disk (a layout read in an old form): a failure leaves
    /// that waiting too.
    pub again: bool,
}

impl PanelWrite {
    /// What to write over `held`, the panel the settings hold in the update: the parts this
    /// write changes (those where `value` differs from `disk`), never the others.
    pub fn onto(&self, held: AppPanel) -> AppPanel {
        held.rebase(self.disk, self.value)
    }
}

/// What a landed (or failed) write asks of the writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelWriteDone {
    /// Writes failed in a row.
    pub failures: u8,
    /// Tell the user (once, at [`PANEL_WRITE_TRIES`]).
    pub tell: bool,
    /// Call [`PanelHub::retry_due`] after this long (a failed write's one retry).
    pub retry_in: Option<std::time::Duration>,
}

impl PanelHub {
    /// The value and its version (None before the first read).
    pub fn value(&self) -> Option<(AppPanel, u64)> {
        self.value.map(|v| (v, self.version))
    }

    fn set(&mut self, next: AppPanel) -> bool {
        if self.value == Some(next) {
            return false;
        }
        self.value = Some(next);
        self.version += 1;
        true
    }

    /// Something waits to be written.
    pub fn unsaved(&self) -> bool {
        self.value.is_some()
            && (self.value != self.disk || self.again || self.widths.iter().any(Option::is_some))
    }

    /// A settings read started at generation `read_gen` (None: the settings the app holds
    /// already, as a new window reads them) holding the layout `stored` and the memory saved with
    /// it. The first read is taken. A later one is taken when no write is in flight and it
    /// started no earlier than the reload asked for after the last landed write; the changes not
    /// on disk yet stay on top of it. A read with no generation after the first is never newer
    /// than what the hub holds. Returns whether the value changed.
    pub fn on_read(
        &mut self,
        stored: Docking,
        memory: Option<PanelMemory>,
        read_gen: Option<u64>,
    ) -> bool {
        let Some(cur) = self.value else {
            let read = AppPanel::new(stored, memory.unwrap_or_default());
            self.disk = Some(read);
            let v = std::mem::take(&mut self.early)
                .into_iter()
                .fold(read, |v, (b, a)| v.rebase(b, a));
            return self.set(v);
        };
        let fresh = read_gen.is_some_and(|g| g >= self.fresh_from);
        if self.writing.is_some() || !fresh {
            return false;
        }
        let disk = self.disk.unwrap_or(cur);
        let read = disk.read(stored, memory);
        self.disk = Some(read);
        self.set(read.rebase(disk, cur))
    }

    /// A window changed its copy from `before` to `after` ([`AppPanel::rebase`]), and the
    /// sides' widths in `widths` (None: not changed) are to be saved with it. Before the first
    /// read the change waits (`early`). Returns whether the value changed.
    pub fn change(&mut self, before: AppPanel, after: AppPanel, widths: [Option<f32>; 2]) -> bool {
        for (held, w) in self.widths.iter_mut().zip(widths) {
            if w.is_some() {
                *held = w;
            }
        }
        let Some(cur) = self.value else {
            if before != after {
                if self.early.len() >= PANEL_EARLY_MAX {
                    self.early.remove(0);
                }
                self.early.push((before, after));
            }
            return false;
        };
        self.set(cur.rebase(before, after))
    }

    /// Write the value even though it did not change (a layout read in an old form, written
    /// back in the new one).
    pub fn write_again(&mut self) {
        if self.value.is_some() {
            self.again = true;
        }
    }

    /// Start a write; None when a write is in flight (the next one starts when it lands), a
    /// failed write's retry is not due yet, nothing waits, or nothing was read yet.
    pub fn start_write(&mut self) -> Option<PanelWrite> {
        if self.writing.is_some() || self.retry_wait || !self.unsaved() {
            return None;
        }
        self.take_write()
    }

    fn take_write(&mut self) -> Option<PanelWrite> {
        let value = self.value?;
        let disk = self.disk.unwrap_or(value);
        self.seq += 1;
        self.writing = Some((self.seq, value));
        Some(PanelWrite {
            seq: self.seq,
            value,
            disk,
            widths: std::mem::take(&mut self.widths),
            again: std::mem::take(&mut self.again),
        })
    }

    /// A failed write's retry is due: the next [`PanelHub::start_write`] may start.
    pub fn retry_due(&mut self) {
        self.retry_wait = false;
    }

    /// What to write at quit, whatever is in flight or waits for its retry: None when nothing
    /// waits and nothing is in flight. The write in flight is replaced by it (numbered after it:
    /// its landing then changes nothing here, and the writer's commit order keeps it from
    /// landing over this one on disk).
    pub fn take_for_quit(&mut self) -> Option<PanelWrite> {
        if !self.unsaved() && self.writing.is_none() {
            return None;
        }
        self.take_write()
    }

    /// Write `seq` landed (`ok`; `fresh_from`: the generation of the settings reload asked for
    /// after it, the first one that carries it), or failed: then what it carried waits to be
    /// written again (the widths unless newer ones wait), with one retry asked for. A landing
    /// that is not the write in flight (an older one, after the quit's) changes nothing.
    pub fn write_done(&mut self, w: &PanelWrite, ok: bool, fresh_from: u64) -> PanelWriteDone {
        let none = PanelWriteDone {
            failures: self.failures,
            tell: false,
            retry_in: None,
        };
        match self.writing {
            Some((seq, _)) if seq == w.seq => {}
            _ => return none,
        }
        let written = self.writing.take().map(|(_, v)| v);
        if ok {
            self.disk = written;
            self.fresh_from = self.fresh_from.max(fresh_from);
            self.failures = 0;
            return PanelWriteDone {
                failures: 0,
                ..none
            };
        }
        self.failures = self.failures.saturating_add(1);
        self.again |= w.again;
        for (held, sent) in self.widths.iter_mut().zip(w.widths) {
            if held.is_none() {
                *held = sent;
            }
        }
        self.retry_wait = true;
        PanelWriteDone {
            failures: self.failures,
            tell: self.failures == PANEL_WRITE_TRIES,
            retry_in: Some(panel_retry_delay(self.failures)),
        }
    }
}

/// What a window shows after the app's layout became `stored` (floats: the views in windows
/// now), from what it shows now (`current`: the state and the sides the user chose; None before
/// its first). Views shown for now stay while the chosen sides are the same (less a view another
/// window just put in its own window: never in both); otherwise the window shows the stored
/// sides. Returns the state and the chosen sides.
pub fn mirror(current: Option<(Docking, Sides)>, stored: Docking) -> (Docking, Sides) {
    match current {
        None => (stored, stored.sides),
        Some((cur, saved)) => {
            let mut s = stored;
            if cur.sides != saved && stored.sides == saved {
                s.sides = stored.floats.strip(cur.sides);
            }
            (s, stored.sides)
        }
    }
}

/// What [`sync_widths`] decided.
#[derive(Clone, Debug, PartialEq)]
pub struct WidthSync {
    pub widened: Widened,
    /// The sides' widths (left, right).
    pub widths: [f32; 2],
    /// The sides whose width is to be saved: it changed, and the side shows two places side by
    /// side exactly when the saved layout has them so (a layout shown for now, such as Server
    /// revealed for a file drop, never saves a width the saved layout does not want).
    pub save: [bool; 2],
    /// The sides that just became two places side by side (or side by side with other
    /// places): the user is told when the window cannot draw them that wide.
    pub announce: Vec<Side>,
}

/// The widths that go with the sides on screen changing from `before` (None: the first time)
/// to `shown` (`saved`: the user's saved choice). The one place that keeps the widths in step
/// with the sides, whatever changed them:
/// * A side that becomes two places side by side, or side by side with places other than
///   before, is widened to fit two lists ([`Widened::widen`]). A side that stays the same pair
///   (a tab picked inside it) keeps the width it has, even a narrower one the user dragged.
/// * A side that no longer shows two places side by side gets the width it had back
///   ([`Widened::after`]).
pub fn sync_widths(
    widened: Widened,
    before: Option<Sides>,
    shown: Sides,
    saved: Sides,
    widths: [f32; 2],
) -> WidthSync {
    let sbs = |m: Option<PanelMode>| m.is_some_and(|m| m.arrange() == Arrange::SideBySide);
    let mut out = WidthSync {
        widened,
        widths,
        save: [false, false],
        announce: Vec::new(),
    };
    for side in Side::BOTH {
        let i = Widened::at(side);
        let now = shown.get(side);
        if !sbs(now) {
            continue;
        }
        let was = before.and_then(|b| b.get(side));
        // The same two places (in either order: swapped is not a new pair).
        let places = |m: Option<PanelMode>| {
            m.map(|m| {
                let [a, b] = m.tabs;
                (a.min(b), a.max(b))
            })
        };
        let same_pair = sbs(was) && places(was) == places(now);
        if same_pair {
            continue;
        }
        out.announce.push(side);
        let (w, grown) = out.widened.widen(side, out.widths[i]);
        out.widened = w;
        out.widths[i] = grown;
    }
    let (w, back) = out.widened.after(shown, out.widths);
    out.widened = w;
    for side in Side::BOTH {
        let i = Widened::at(side);
        if let Some(b) = back[i] {
            out.widths[i] = b;
        }
        out.save[i] =
            (out.widths[i] - widths[i]).abs() > 0.5 && sbs(shown.get(side)) == sbs(saved.get(side));
    }
    out
}

/// Does `Root::show_sides_with` save the panel? Only when the user's choice changed (the saved
/// sides, or what the panel remembers of them). The drawer's way back is derived from the saved
/// layout on every call, so a change of it alone is not a reason to write: that write (and the
/// reload it brings) can land after the sidebar was opened again and close it (a Files-icon click
/// on the saved layout after a load collapsed the panel).
pub fn show_sides_saves(save: bool, saved_changed: bool, memory_changed: bool) -> bool {
    save && (saved_changed || memory_changed)
}

/// The Quick commands shortcut. `prev` is what the drawer's side goes back to when the drawer
/// is alone there.
/// * Shown in a pair: it is hidden from the pair (the other view stays).
/// * Shown alone: its side goes back to `prev` (less what is on the other side now; a side
///   that showed nothing, or nothing left: the drawer is hidden as by its icon).
/// * On a side but the sides collapsed, or a tab that is not active: it becomes the active tab
///   and the sides open as they were (a pair comes back).
/// * On no side: shown alone where it was last, and what the user's saved layout (`saved`, not a
///   transient reveal such as Server after a file drop) has on that side is remembered as `prev`
///   (collapsed sides: it opens alone, so its side showed nothing). A saved layout that holds the
///   drawer already (stored when it went up, then hidden for now by a reveal) is not what it
///   replaces: `prev` stays.
///
/// Returns the new state and the new `prev`.
pub fn quick_toggle(s: RailState, saved: Sides, prev: QuickBack) -> (RailState, QuickBack) {
    let qc = View::QuickCommands;
    let prev = prev.off_windows(s.floats);
    let side = s.home(qc);
    // In its own window: it stays there (the root brings the window up).
    if s.floats.holds(qc) {
        return (s, prev);
    }
    if s.is_shown(qc) {
        if s.sides.get(side) == Some(PanelMode::QUICK_COMMANDS) {
            let back = match prev {
                // The side showed nothing: it shows nothing again.
                QuickBack::Empty => return (s.hide(qc), prev),
                QuickBack::Was(p) if !p.holds(qc) => p,
                _ => PanelMode::BOOKMARKS,
            };
            match keep_off_others(back, s.sides, side) {
                Some(b) => (s.show(side, b), prev),
                None => (s.hide(qc), prev),
            }
        } else {
            (s.hide(qc), prev)
        }
    } else if s.sides.holds(qc) {
        (s.with(s.sides.activate(qc)), prev)
    } else {
        let replaced = if !s.open {
            QuickBack::Empty
        } else if saved.holds(qc) {
            prev
        } else {
            QuickBack::of(saved.get(side))
        };
        (s.show(side, PanelMode::QUICK_COMMANDS), replaced)
    }
}

/// The saved layout once the Quick commands drawer is toggled off by its shortcut. `saved` is
/// the saved layout while the drawer is up and `prev` what its side showed before it. The drawer
/// leaves the saved layout; where it was alone on its side, that side goes back to `prev` (as
/// [`quick_toggle`] draws it), never to a transient reveal that is on screen. A layout that would
/// be left with nothing stays as it was (the sides collapse and keep the drawer).
pub fn quick_saved_after_toggle_off(saved: Sides, prev: QuickBack) -> Sides {
    let qc = View::QuickCommands;
    let Some(side) = saved.side_of(qc) else {
        return saved;
    };
    let next = if saved.get(side) == Some(PanelMode::QUICK_COMMANDS) {
        let back = match prev {
            QuickBack::Empty => None,
            QuickBack::Was(p) if !p.holds(qc) => Some(p),
            _ => Some(PanelMode::BOOKMARKS),
        };
        saved.with(side, back.and_then(|b| keep_off_others(b, saved, side)))
    } else {
        saved.without(qc)
    };
    if next.is_empty() { saved } else { next }
}

/// What the Quick commands drawer's side showed before the shortcut put the drawer alone there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum QuickBack {
    /// Nothing remembered (the drawer was shown another way): the bookmark list.
    #[default]
    Unknown,
    /// The side showed nothing.
    Empty,
    Was(PanelMode),
}

impl QuickBack {
    /// What a side shows now, as a value to go back to.
    pub fn of(mode: Option<PanelMode>) -> QuickBack {
        mode.map_or(QuickBack::Empty, QuickBack::Was)
    }

    /// The value after the settings were read again: `old` and `new` are the saved sides before
    /// and after. The panel's own write read back keeps it; another layout (an import, an edit
    /// of the settings file) is not the one it was remembered for.
    pub fn after_load(self, old: Sides, new: Sides) -> QuickBack {
        if old == new { self } else { QuickBack::Unknown }
    }

    /// What the side a hidden drawer was on showed in the saved layout `saved`, as a way back. It
    /// is read from the saved choice, never from the sides on screen: a view shown for now (a
    /// reveal for a drop) is not what the drawer replaced and must not reach the app's memory.
    pub fn hidden_from(saved: Sides, side: Side) -> QuickBack {
        QuickBack::of(saved.get(side))
    }

    /// The stored word (`PanelMemory`'s `q=` field): `e` for an empty side, the list of the
    /// side's places otherwise; None for [`QuickBack::Unknown`], which is not written.
    pub fn to_word(self) -> Option<String> {
        match self {
            QuickBack::Unknown => None,
            QuickBack::Empty => Some("e".to_string()),
            QuickBack::Was(p) => Some(p.to_list()),
        }
    }

    /// The value a stored word holds (see [`QuickBack::to_word`]); None for one that is not.
    pub fn parse_word(s: &str) -> Option<QuickBack> {
        if s == "e" {
            return Some(QuickBack::Empty);
        }
        // `parse_list` skips words it does not know: a word that changes when written again is
        // not one this wrote.
        let mode = PanelMode::parse_list(s)?;
        (mode.to_list() == s).then_some(QuickBack::Was(mode))
    }

    /// The value less every view now in a window of its own: going back to it never docks a
    /// view that was moved to its window after it was remembered (nor closes that window). A
    /// mode left with nothing is a side that showed nothing.
    pub fn off_windows(self, floats: Floats) -> QuickBack {
        match self {
            QuickBack::Was(p) => View::RAIL
                .into_iter()
                .filter(|v| floats.holds(*v))
                .try_fold(p, |m, v| m.without(v))
                .map_or(QuickBack::Empty, QuickBack::Was),
            other => other,
        }
    }
}

/// The saved layout after the Quick commands shortcut, from the rail state `s` it acts on, the
/// saved layout `saved` and the remembered `prev` (as given to [`quick_toggle`]). It is derived
/// from `saved` only, so a view on screen for the moment (Server after a file drop) is never
/// saved, on either side:
/// * the drawer on screen: hidden as [`quick_saved_after_toggle_off`] says;
/// * collapsed sides that hold it: they open as they were, nothing new is chosen;
/// * collapsed sides without it: it opens alone, and that is saved;
/// * a saved drawer hidden for now by a reveal: shown again, already saved;
/// * else: the drawer alone on its side of the saved layout.
pub fn quick_saved_after_toggle(s: RailState, saved: Sides, prev: QuickBack) -> Sides {
    let qc = View::QuickCommands;
    let prev = prev.off_windows(s.floats);
    if s.floats.holds(qc) {
        saved
    } else if s.is_shown(qc) {
        quick_saved_after_toggle_off(saved, prev)
    } else if s.sides.holds(qc) || (s.open && saved.holds(qc)) {
        saved
    } else if !s.open {
        quick_toggle(s, saved, prev).0.sides
    } else {
        saved.put(s.home(qc), PanelMode::QUICK_COMMANDS)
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
    /// Alone on that side ("Dock left", "Dock right").
    Dock(Side),
    /// Stacked under this shown view, on its side.
    StackWith(View),
    /// In a window of its own ("Own window").
    OwnWindow,
    /// Off the screen; for a view in its own window, that window closed ("Close window").
    Hide,
}

/// Bookmarks and Recent together are the one list with its Recent section, whichever is first.
pub fn draws_as_one(a: View, b: View) -> bool {
    matches!(
        (a, b),
        (View::Bookmarks, View::Recent) | (View::Recent, View::Bookmarks)
    )
}

/// The entries of the menu of the icon of `v`, in order. Transfers has one like the others.
/// Not offered when it would change nothing: `v` alone on that side already, `v` below `o`
/// already, or the two drawn the same (Bookmarks with Recent is the one list). Own window is
/// offered unless `v` is in one; then Hide is that window's Close window, and the dock choices
/// bring it back to a side.
pub fn menu_choices(s: RailState, v: View) -> Vec<Choice> {
    let mut out = Vec::new();
    for side in Side::ALL {
        if !choose(s, v, Choice::Dock(side)).same(s) {
            out.push(Choice::Dock(side));
        }
    }
    if s.open {
        for o in s.sides.views() {
            if o != v && !draws_as_one(o, v) && !choose(s, v, Choice::StackWith(o)).same(s) {
                out.push(Choice::StackWith(o));
            }
        }
    }
    if !s.floats.holds(v) {
        out.push(Choice::OwnWindow);
    }
    // A tab that is not active is on its side too: Hide takes it out of its place.
    if (s.open && s.sides.holds(v)) || s.floats.holds(v) {
        out.push(Choice::Hide);
    }
    out
}

/// What a choice from that menu does (a choice that no longer applies changes nothing).
pub fn choose(s: RailState, v: View, c: Choice) -> RailState {
    match c {
        // The menu's Dock is alone on that side ("Stack with" adds); a drop on the edge strip
        // adds (`edge_mode`).
        Choice::Dock(side) => on_purpose(s, v, s.show(side, PanelMode::alone(v))),
        Choice::StackWith(o) => place(s, v, Zone::Below(o)),
        Choice::OwnWindow => on_purpose(s, v, s.own_window(v)),
        Choice::Hide if s.floats.holds(v) => s.close_window(v),
        Choice::Hide => s.hide(v),
    }
}

/// Move a layout saved with the old Files view's Remote / Local / Both switch (`ui.files_side`)
/// to the two browser views. Only a mode that shows the Server view and not This computer
/// changes (that is what the old Files view stored):
/// * "local": This computer in its place.
/// * "both": This computer above Server, as Both drew them. The panel shows two views at most,
///   so a view that was stacked with the old Files view gives way to the pair.
/// * "remote", anything else, or no value: unchanged.
pub fn migrate_side(mode: PanelMode, side: Option<&str>) -> PanelMode {
    if !mode.shows_server() || mode.shows_local_files() {
        return mode;
    }
    match side {
        Some("local") => mode.replacing(View::Files, View::LocalFiles),
        Some("both") => PanelMode::BOTH_BROWSERS,
        _ => mode,
    }
}

/// The browser the files area's toolbar (and a key sent to it) acts on: the only one shown,
/// else `active` (the one clicked or typed in last).
pub fn acting_side(mode: PanelMode, active: Which) -> Which {
    match mode.browsers() {
        Some(Browsers::Local) => Which::Local,
        Some(Browsers::Remote) => Which::Remote,
        Some(Browsers::Both { .. }) | None => active,
    }
}

/// Where the keyboard goes when it is sent into the files area (Ctrl+Shift+Y): the remote
/// browser when it is shown and has a list to take it, else the local one when it is shown.
pub fn dock_focus_target(remote: bool, local: bool) -> Option<Which> {
    if remote {
        Some(Which::Remote)
    } else if local {
        Some(Which::Local)
    } else {
        None
    }
}

/// The views the arrangement (stacked or side by side) needs: Server and This computer
/// together on one side. A side that shows them already keeps its order; otherwise This computer
/// above Server (the order Browse = Both had) takes the side of the Server view, else of This
/// computer, else where Server was last (`server_home`), and leaves the other side. The pair is
/// made from the place already there: the browser that is not in it is stacked beside it, out of
/// it when it was a tab there ([`PanelMode::beside`]), so the place's other tabs (Transfers)
/// stay; the side's other place gives way (two places at most). Two put together sit as the
/// pair's preference says (`pair`, [`Docking::pair_arrange`]).
pub fn arrange_sides(sides: Sides, server_home: Side, pair: Arrange) -> Sides {
    if sides.browsers_side().is_some() {
        return sides;
    }
    let (f, l) = (View::Files, View::LocalFiles);
    let side = sides.side_of(f).or(sides.side_of(l)).unwrap_or(server_home);
    let mode = match sides.get(side) {
        // Each in a place of its own already: drawing both is enough (rebuilding from one of
        // them would lose the other place and its tabs).
        Some(m) if m.holds(f) && m.holds(l) && m.cell_of(f) != m.cell_of(l) => m,
        Some(m) if m.holds(f) => m.beside(f, l, true),
        Some(m) if m.holds(l) => m.beside(l, f, false),
        _ => PanelMode::BOTH_BROWSERS,
    };
    sides.put(side, mode.activate(f).activate(l).arranged(pair))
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
    /// The first (upper) browser's share of the files area's height when Server and This
    /// computer are stacked.
    pub files_split: f32,
    /// The first (left) browser's share of the width when they are side by side. Its own value:
    /// the stacked divider's fraction (often dragged well off the middle to give one list more
    /// rows) gave the local side a third of the width (rc.4 second on-screen check, item 6).
    pub sbs_split: f32,
    /// The first (left) place's share of the width when two places that are not the browser
    /// pair sit side by side (the side's own value). Stacked or side by side is the mode's
    /// ([`PanelMode::arrange`]).
    pub beside_split: f32,
}

impl Default for PanelState {
    fn default() -> Self {
        PanelState {
            mode: PanelMode::BOOKMARKS,
            // The bookmarks take at most 40% (and never more than they have to show).
            split: 0.4,
            files_split: 0.5,
            sbs_split: 0.5,
            beside_split: 0.5,
        }
    }
}

/// Everything the two sides remember: what each shows (and how its two places sit, part of its
/// [`PanelMode`]), each one's dividers, and the layout of the Server and This computer pair (on
/// whichever side has it).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Docking {
    pub sides: Sides,
    /// The left side's divider (as [`PanelState::split`]).
    pub split: f32,
    /// The right side's divider.
    pub right_split: f32,
    pub files_split: f32,
    pub sbs_split: f32,
    /// The left side's divider between two places side by side (as
    /// [`PanelState::beside_split`]).
    pub beside_split: f32,
    /// The right side's.
    pub right_beside_split: f32,
    /// The bottom dock's divider between its two places (always side by side there).
    pub bottom_beside_split: f32,
    /// The bottom dock's stacked divider: only used when the window is too narrow for two
    /// lists side by side there (then its places are drawn stacked). Not saved.
    pub bottom_split: f32,
    /// How Server and This computer sit when they come together (stacked or side by side): the
    /// browser pair's own preference, kept while the two are apart. It changes only when the
    /// user arranges the pair (the saved layout holds it, [`Docking::with_pair_of`]); a reveal
    /// of Server beside This computer, and putting the two together from the "..." menu or the
    /// palette, use it. Stored in the old key (`keys::ARRANGE`), which older versions read for
    /// the pair.
    pub pair_arrange: Arrange,
    /// The views in a window of their own (none of them is on a side).
    pub floats: Floats,
}

impl Default for Docking {
    fn default() -> Self {
        let d = PanelState::default();
        Docking {
            sides: Sides::default(),
            split: d.split,
            right_split: d.split,
            files_split: d.files_split,
            sbs_split: d.sbs_split,
            beside_split: d.beside_split,
            right_beside_split: d.beside_split,
            bottom_beside_split: d.beside_split,
            bottom_split: d.split,
            pair_arrange: Arrange::Stacked,
            floats: Floats::NONE,
        }
    }
}

/// A side's stored arrangement (`keys::LEFT_ARRANGE`, `keys::RIGHT_ARRANGE`) for the side that
/// now holds `m`: "side_by_side:<list>" is written with the side's stored list of places
/// ([`PanelMode::to_list`]) and counts only while the side holds exactly those places (an older
/// version that changed the side's views leaves a stale one behind); a bare word (an edit by
/// hand) counts for whatever the side holds. None: not one that counts here.
pub fn side_arrange(stored: &str, m: PanelMode) -> Option<Arrange> {
    let (word, list) = match stored.split_once(':') {
        Some((w, l)) => (w, Some(l)),
        None => (stored, None),
    };
    let word = word.trim();
    if word != Arrange::Stacked.as_str() && word != Arrange::SideBySide.as_str() {
        return None;
    }
    list.is_none_or(|l| l.trim() == m.to_list())
        .then(|| Arrange::parse(word))
}

/// The stored form of a side's arrangement (read back by [`side_arrange`]).
fn side_arrange_word(m: Option<PanelMode>) -> String {
    match m {
        Some(m) => format!("{}:{}", m.arrange().as_str(), m.to_list()),
        None => Arrange::Stacked.as_str().to_string(),
    }
}

impl Docking {
    /// With the pair preference taken from `saved` (the user's saved layout) when that holds
    /// Server and This computer together: arranging the pair is the user's choice for it. The bottom
    /// dock does not count: its places always sit side by side, whatever the pair prefers.
    pub fn with_pair_of(self, saved: Sides) -> Docking {
        match saved
            .browsers_side()
            .filter(|s| *s != Side::Bottom)
            .and_then(|s| saved.get(s))
        {
            Some(m) => Docking {
                pair_arrange: m.arrange(),
                ..self
            },
            None => self,
        }
    }

    pub fn split(&self, side: Side) -> f32 {
        match side {
            Side::Left => self.split,
            Side::Right => self.right_split,
            Side::Bottom => self.bottom_split,
        }
    }

    pub fn split_mut(&mut self, side: Side) -> &mut f32 {
        match side {
            Side::Left => &mut self.split,
            Side::Right => &mut self.right_split,
            Side::Bottom => &mut self.bottom_split,
        }
    }

    pub fn beside_split(&self, side: Side) -> f32 {
        match side {
            Side::Left => self.beside_split,
            Side::Right => self.right_beside_split,
            Side::Bottom => self.bottom_beside_split,
        }
    }

    pub fn beside_split_mut(&mut self, side: Side) -> &mut f32 {
        match side {
            Side::Left => &mut self.beside_split,
            Side::Right => &mut self.right_beside_split,
            Side::Bottom => &mut self.bottom_beside_split,
        }
    }

    /// The layout of one side as [`plan`] takes it (None: the side shows nothing).
    pub fn side_state(&self, side: Side) -> Option<PanelState> {
        Some(PanelState {
            mode: self.sides.get(side)?,
            split: self.split(side),
            files_split: self.files_split,
            sbs_split: self.sbs_split,
            beside_split: self.beside_split(side),
        })
    }

    /// Read from the settings' extra values (a missing or wrong value is the default). A layout
    /// saved with the old Remote / Local / Both switch is moved to the two browser views here
    /// ([`migrate_side`]); [`Docking::needs_migration_write`] says when to write it back. A view
    /// listed on both sides stays left ([`Sides::normalized`]). The app reads with
    /// [`Docking::from_settings_using`]; this is the plain form its tests read with.
    #[cfg(test)]
    pub fn from_settings(
        get_str: impl Fn(&str) -> Option<String>,
        get_f64: impl Fn(&str) -> Option<f64>,
    ) -> Docking {
        Docking::from_settings_using(get_str, get_f64, |disk| disk)
    }

    /// [`Docking::from_settings`] with the list of views in windows chosen by `list` from the
    /// stored one: the app keeps the list in memory while a write of it is on its way
    /// (`view_window::list_for_read`), so a panel reload that lands first never strips a view from
    /// the sides by a list that is no longer true (or keeps one on a side that is in a window).
    pub fn from_settings_using(
        get_str: impl Fn(&str) -> Option<String>,
        get_f64: impl Fn(&str) -> Option<f64>,
        list: impl FnOnce(Floats) -> Floats,
    ) -> Docking {
        let d = Docking::default();
        let (views, old) = (get_str(keys::VIEWS), get_str(keys::MODE));
        // An empty list with no old word is a left side that shows nothing (this version writes
        // it so); anything else is read as before, the bookmark list when nothing usable is there.
        let left_empty = old.is_none() && views.as_deref().is_some_and(|v| v.trim().is_empty());
        let left = (!left_empty).then(|| {
            let mode = PanelMode::from_stored(views.as_deref(), old.as_deref())
                .unwrap_or(PanelMode::BOOKMARKS);
            migrate_side(mode, get_str(keys::SIDE).as_deref())
        });
        let right = get_str(keys::RIGHT_VIEWS)
            .as_deref()
            .and_then(PanelMode::parse_list);
        // How each side's two places sit: its own key, when it was written for the places the
        // side holds ([`side_arrange`]); else, for the browser pair, the pair's old key (all an
        // older version writes, and the choice of the pair when it was apart); else stacked.
        let old_arrange = get_str(keys::ARRANGE).map(|s| Arrange::parse(&s));
        let arranged = |m: PanelMode, key: &str| {
            let own = get_str(key).and_then(|s| side_arrange(&s, m));
            let pair = matches!(m.browsers(), Some(Browsers::Both { .. }));
            let a = match (own, old_arrange) {
                (Some(o), _) => o,
                (None, Some(old)) if pair => old,
                (None, _) => Arrange::Stacked,
            };
            m.arranged(a)
        };
        let left = left.map(|m| arranged(m, keys::LEFT_ARRANGE));
        let right = right.map(|m| arranged(m, keys::RIGHT_ARRANGE));
        // The bottom dock: always side by side (`Sides::normalized`); none in an older layout.
        let bottom = get_str(keys::BOTTOM_VIEWS)
            .as_deref()
            .and_then(PanelMode::parse_list);
        let split = |k: &str, d: f32| get_f64(k).map_or(d, |f| unit(f as f32));
        // A view saved both docked and in a window is in its window: the list is written on its
        // own and a terminal window's panel save may lag behind it (it never writes a floated view
        // on a side once it knows), so the list is the newer word.
        let floats = list(
            get_str(keys::VIEW_WINDOWS)
                .as_deref()
                .map_or(Floats::NONE, Floats::parse_list),
        );
        let sides = floats.strip(
            Sides {
                left,
                right,
                bottom,
            }
            .normalized(),
        );
        Docking {
            floats,
            sides,
            split: split(keys::SPLIT, d.split),
            right_split: split(keys::RIGHT_SPLIT, d.right_split),
            files_split: get_f64(keys::FILES_SPLIT).map_or(d.files_split, clamp_split),
            sbs_split: get_f64(keys::SBS_SPLIT).map_or(d.sbs_split, clamp_split),
            beside_split: get_f64(keys::BESIDE_SPLIT).map_or(d.beside_split, clamp_split),
            right_beside_split: get_f64(keys::RIGHT_BESIDE_SPLIT)
                .map_or(d.right_beside_split, clamp_split),
            bottom_beside_split: get_f64(keys::BOTTOM_BESIDE_SPLIT)
                .map_or(d.bottom_beside_split, clamp_split),
            bottom_split: split(keys::BOTTOM_SPLIT, d.bottom_split),
            pair_arrange: old_arrange.unwrap_or_default(),
        }
        .with_pair_of(sides)
    }

    /// Does the store still hold the retired switch? Then the layout read from it must be
    /// written back (which removes the key), or the next start would move it again over a later
    /// choice.
    pub fn needs_migration_write(has_key: impl Fn(&str) -> bool) -> bool {
        keys_retired().iter().any(|k| has_key(k))
    }

    /// The values as the settings store them, all written together: a value, or None for a key
    /// to remove. The old word (`MODE`) is the left side's nearest old value; with nothing on the
    /// left it is removed (an older version then reads its default, the bookmark list).
    /// The windows' list (`VIEW_WINDOWS`) is not among them: it has one owner, the app-global
    /// `view_window` state, so a terminal window's panel save can never put an old list back.
    /// `floats` here is that state's list: a view in its own window is left out of the sides
    /// written, so a panel save made from a copy that lags behind never docks it again on disk.
    pub fn to_settings(self) -> [(&'static str, Option<serde_json::Value>); 15] {
        let list = |m: Option<PanelMode>| m.map_or_else(String::new, PanelMode::to_list);
        let sides = self.floats.strip(self.sides);
        // The old key: the browser pair's preference (older versions read it for the pair), from
        // the side that holds the two when one does; kept as it was while they are apart.
        let pair = self.with_pair_of(sides).pair_arrange;
        [
            (keys::MODE, sides.left.map(|m| m.as_str().into())),
            (keys::VIEWS, Some(list(sides.left).into())),
            (keys::SPLIT, Some(f64::from(self.split).into())),
            (keys::RIGHT_VIEWS, Some(list(sides.right).into())),
            (keys::RIGHT_SPLIT, Some(f64::from(self.right_split).into())),
            (keys::FILES_SPLIT, Some(f64::from(self.files_split).into())),
            (keys::SBS_SPLIT, Some(f64::from(self.sbs_split).into())),
            (keys::ARRANGE, Some(pair.as_str().into())),
            (
                keys::LEFT_ARRANGE,
                Some(side_arrange_word(sides.left).into()),
            ),
            (
                keys::RIGHT_ARRANGE,
                Some(side_arrange_word(sides.right).into()),
            ),
            (
                keys::BESIDE_SPLIT,
                Some(f64::from(self.beside_split).into()),
            ),
            (
                keys::RIGHT_BESIDE_SPLIT,
                Some(f64::from(self.right_beside_split).into()),
            ),
            (keys::BOTTOM_VIEWS, Some(list(sides.bottom).into())),
            (
                keys::BOTTOM_BESIDE_SPLIT,
                Some(f64::from(self.bottom_beside_split).into()),
            ),
            (
                keys::BOTTOM_SPLIT,
                Some(f64::from(self.bottom_split).into()),
            ),
        ]
    }
}

/// Keys a save of the panel removes: values this version no longer writes, kept only to read an
/// old layout once.
pub fn keys_retired() -> [&'static str; 1] {
    [keys::SIDE]
}

/// What a settings reload does to the sides.
/// * The first read takes the stored state.
/// * A read that started before the panel's last write landed (`read_gen <= written_gen`) is
///   older than the panel's own state: it changes nothing (it would put an old layout back).
/// * A newer read is a real change (an import, another window): it applies, except that views
///   shown for now (`current.sides != saved`) stay while the stored choice is the same one.
///
/// `current`: the state and the sides the user chose, None before the first read.
/// `pending_writes`: number of panel saves currently in flight; while any write is pending,
/// reloads cannot overwrite the user's in-flight choice.
/// Returns the new state and chosen sides, or None to keep the panel as it is.
///
/// The app runs it in two halves: the gate is the app-wide [`PanelHub::on_read`], and every
/// window then follows the value with [`mirror`]. This one function is the pair as one window
/// sees it, for the tests of the two halves together.
#[cfg(test)]
pub fn on_reload(
    current: Option<(Docking, Sides)>,
    stored: Docking,
    read_gen: u64,
    written_gen: u64,
    pending_writes: u64,
) -> Option<(Docking, Sides)> {
    match current {
        None => Some(mirror(None, stored)),
        Some(_) if pending_writes > 0 || read_gen <= written_gen => None,
        Some(c) => Some(mirror(Some(c), stored)),
    }
}

/// Transiently reveal the Server view without mutating saved preferences. It comes on the side
/// where it was last (`server_home`): a This computer view there stays, with Server under it
/// (the pair drag and drop needs); otherwise Server joins the first view of that side (that
/// place keeps its tabs), or is alone on it. Server as a tab that is not active becomes the
/// active tab where it is. Server in its own window is shown there instead: nothing here changes.
///
/// Returns `(next_panel, prefer_bookmarks, files_reveal_opened_sidebar)`.
pub fn reveal_dock_files_state(
    mut panel: Docking,
    server_home: Side,
    sidebar_visible: bool,
    mut files_reveal_opened_sidebar: bool,
) -> (Docking, bool, bool) {
    if panel.floats.holds(View::Files) {
        return (panel, false, files_reveal_opened_sidebar);
    }
    if panel.sides.holds(View::Files) {
        panel.sides = panel.sides.activate(View::Files);
    } else {
        let mode = match panel.sides.get(server_home) {
            // The two browsers together: as the pair's preference says.
            Some(m) if m.shows_local_files() => m
                .beside(View::LocalFiles, View::Files, false)
                .arranged(panel.pair_arrange),
            Some(m) => m.beside(m.first(), View::Files, false),
            None => PanelMode::FILES,
        };
        panel.sides = panel.sides.put(server_home, mode);
    }
    if !sidebar_visible {
        files_reveal_opened_sidebar = true;
    }
    (panel, false, files_reveal_opened_sidebar)
}

/// The side the bookmark shortcuts bring the list up on, and what that side shows then: the list
/// above the side's browser (Server first), else above Recent, else alone (the place it is put
/// above keeps its tabs). The list as a tab that is not active becomes the active tab where it
/// is. None: it is shown.
pub fn with_bookmarks(sides: Sides, home: Side) -> Option<(Side, PanelMode)> {
    let b = View::Bookmarks;
    if sides.shows(b) {
        return None;
    }
    if let Some(side) = sides.side_of(b) {
        return Some((side, sides.get(side)?.activate(b)));
    }
    // Recent is drawn by the bookmark list: the list comes up on its side.
    let home = sides.side_of(View::Recent).unwrap_or(home);
    let m = sides.get(home);
    let anchor = [View::Files, View::LocalFiles, View::Recent]
        .into_iter()
        .find(|v| m.is_some_and(|m| m.shows(*v)));
    let mode = match (m, anchor) {
        (Some(m), Some(a)) => m.beside(a, b, true),
        _ => PanelMode::BOOKMARKS,
    };
    Some((home, mode))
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

/// What "Open files for this host" (Ctrl+Shift+Y, the toolbar's Files button, the terminal
/// menu's row, a bookmark's "Open files") does. "Files" has one meaning: the Server view of the
/// side panel. The browser in a pane of the tab is the other action, "Open files as a pane"
/// (`files_toggle`), and never answers this one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesKey {
    /// The keyboard is in the docked Files view: give it back to the terminal.
    LeaveDock,
    /// Show the Server view (its tab where it is hidden, the panel where that is closed), open
    /// the docked browser for the active host if there is none, and put the keyboard in it.
    ShowDock,
    /// The active tab is not an SSH session: there is no host whose files to show.
    NotSsh,
}

/// The rule, in order:
/// 1. With the keyboard in the docked view the key leaves it (it toggles).
/// 2. With the active tab not SSH there is nothing to show: the user is told how to pick a host.
/// 3. Otherwise the Server view is shown and takes the keyboard, whether or not it was on screen
///    (a Files pane of the host in the tab does not change this: that is the other action).
pub fn files_key(keyboard_in_dock: bool, active_is_ssh: bool) -> FilesKey {
    if keyboard_in_dock {
        FilesKey::LeaveDock
    } else if active_is_ssh {
        FilesKey::ShowDock
    } else {
        FilesKey::NotSsh
    }
}

/// Must the keyboard-into-the-Files-panel request stay pending after "Open files"? It stays when
/// the keyboard did not land (the browser is not drawn or owned yet) or when the docked browser is
/// not installed yet; the install and the login then retry it (scrub 3 B1-4).
pub fn dock_focus_pending(dock_present: bool, landed: bool) -> bool {
    !dock_present || !landed
}

/// How many frames a pending "keyboard into the Files panel" request retries by itself (the panel
/// is drawn a frame after the reveal). After that only the install and the login retry it.
pub const DOCK_FOCUS_RETRIES: u8 = 12;

/// Is a retry of the pending request due this frame?
pub fn dock_retry_due(pending: bool, retries_used: u8) -> bool {
    pending && retries_used < DOCK_FOCUS_RETRIES
}

/// Does the user's own move of the keyboard cancel the pending request? Any home but the side
/// panel does (a click in the terminal, a dialog the user opened): a later login must not pull
/// the keyboard out of it.
pub fn dock_wish_cancelled_by(new_home_is_sidebar: bool) -> bool {
    !new_home_is_sidebar
}

/// The tooltip of a rail icon: one line. The docking rules (edges, stacking, tabs, own window)
/// are not in it; dragging is said in three words and the right-click menu has the choices.
pub fn view_tip_line(name: &str, state: &str) -> String {
    format!("{name}{state}. Click to show or hide it, drag to move it. Right-click: more.")
}

/// The tooltip of the Files icon: one line, with the running transfers and the "!" note where
/// they apply.
pub fn files_tip_line(
    server: &str,
    history: &str,
    state: &str,
    running_note: &str,
    note: &str,
) -> String {
    format!(
        "Files: This computer, {server}, {history}{state}.{running_note} Click to show or hide them, drag to move them. Right-click: more.{note}"
    )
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

/// One focusable stop along the window's dock keyboard-navigation ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockTarget {
    /// The active terminal / content pane in the center of the window.
    Terminal,
    /// A drawn, non-floated docked view on one of the three dock sides.
    View(Side, View),
    /// The right-side AI assistant drawer.
    AiPanel,
    /// The right-side Widgets drawer.
    WidgetsPanel,
    /// The bottom broadcast Fleet Diff drawer.
    FleetDiff,
}

/// Snapshot of docked panel visibility and focusability used to compute keyboard navigation order.
#[derive(Clone, Copy, Debug)]
pub struct DockNavInput {
    pub sides: Sides,
    pub floats: Floats,
    pub sidebar_visible: bool,
    pub bottom_drawn: bool,
    pub left_plan: Option<DockPlan>,
    pub bottom_plan: Option<DockPlan>,
    pub right_plan: Option<DockPlan>,
    pub local_focusable: bool,
    pub remote_focusable: bool,
    pub transfers_focusable: bool,
    pub ai_panel_visible: bool,
    pub widgets_panel_visible: bool,
    pub fleet_diff_visible: bool,
}

impl DockNavInput {
    fn plan_for(&self, side: Side) -> Option<DockPlan> {
        match side {
            Side::Left => self.left_plan,
            Side::Bottom => self.bottom_plan,
            Side::Right => self.right_plan,
        }
    }

    fn view_focusable(&self, v: View) -> bool {
        match v {
            View::Bookmarks | View::Recent | View::QuickCommands => true,
            View::LocalFiles => self.local_focusable,
            View::Files => self.remote_focusable,
            View::Transfers => self.transfers_focusable,
        }
    }
}

/// Drawn, non-floated, focusable views on `side` in visual order.
/// When `Bookmarks` and `Recent` are both drawn on the same side they render as a single
/// `Sidebar` widget, so the pair yields one stop (`View::Bookmarks`).
pub fn dock_views_on_side(inp: &DockNavInput, side: Side) -> Vec<View> {
    if !inp.sidebar_visible {
        return Vec::new();
    }
    if side == Side::Bottom && !inp.bottom_drawn {
        return Vec::new();
    }
    let Some(mode) = inp.sides.get(side) else {
        return Vec::new();
    };
    let plan = inp.plan_for(side);
    let mut out = Vec::new();
    let mut saw_sidebar = false;
    for v in mode.views() {
        if inp.floats.holds(v) {
            continue;
        }
        if plan.is_some_and(|p| !drawn_in(&p, mode, v)) {
            continue;
        }
        if !inp.view_focusable(v) {
            continue;
        }
        if matches!(v, View::Bookmarks | View::Recent) {
            if saw_sidebar {
                continue;
            }
            saw_sidebar = true;
            // Both Bookmarks and Recent render inside `Sidebar`; normalize to `View::Bookmarks`
            // whenever Bookmarks is also drawn on this side so this matches
            // `Root::current_dock_target` even when `Recent` appears first in `PanelMode::pair`.
            let canonical = if mode.shows(View::Bookmarks)
                && !inp.floats.holds(View::Bookmarks)
                && plan.is_none_or(|p| drawn_in(&p, mode, View::Bookmarks))
            {
                View::Bookmarks
            } else {
                v
            };
            out.push(canonical);
            continue;
        }
        out.push(v);
    }
    out
}

/// Ordered keyboard-focus stops across the window: `Terminal`, then drawn non-floated docked
/// views walking `Side::Left` -> `Side::Bottom` -> `Side::Right`, then right-side drawers
/// (`AiPanel`, `WidgetsPanel`).
pub fn dock_focus_order(inp: &DockNavInput) -> Vec<DockTarget> {
    let mut out = vec![DockTarget::Terminal];
    for side in [Side::Left, Side::Bottom, Side::Right] {
        for v in dock_views_on_side(inp, side) {
            out.push(DockTarget::View(side, v));
        }
    }
    if inp.ai_panel_visible {
        out.push(DockTarget::AiPanel);
    }
    if inp.widgets_panel_visible {
        out.push(DockTarget::WidgetsPanel);
    }
    if inp.fleet_diff_visible {
        out.push(DockTarget::FleetDiff);
    }
    out
}

/// Step forward or backward around `order` from `current` (wrapping at both ends).
pub fn next_dock_target(
    order: &[DockTarget],
    current: Option<DockTarget>,
    forward: bool,
) -> Option<DockTarget> {
    if order.is_empty() {
        return None;
    }
    if order.len() == 1 {
        return Some(order[0]);
    }
    match current.and_then(|cur| order.iter().position(|t| *t == cur)) {
        Some(i) => {
            let next = if forward {
                (i + 1) % order.len()
            } else {
                (i + order.len() - 1) % order.len()
            };
            Some(order[next])
        }
        None => Some(if forward {
            order[0]
        } else {
            order[order.len() - 1]
        }),
    }
}

/// Whether `View::Transfers` is currently folded to a bar on its docked side according to `plan`
/// (derived directly from `sides` + `plan` so tab switches never see a stale render flag).
pub fn transfers_is_folded(sides: Sides, plan: Option<DockPlan>) -> bool {
    let Some(side) = sides.side_of(View::Transfers) else {
        return false;
    };
    let Some(mode) = sides.get(side) else {
        return false;
    };
    plan.is_some_and(|p| !drawn_in(&p, mode, View::Transfers))
}

/// Step through the tabs in `active_view`'s docked place in `forward` order, returning the first
/// other tab accepted by `can_focus` (skipping unfocusable tabs such as an unattached remote
/// `View::Files` placeholder). Returns `None` when `active_view` is not in a multi-tab place or
/// no other tab in that place is focusable.
pub fn cycle_focusable_place_tab(
    sides: Sides,
    active_view: View,
    forward: bool,
    mut can_focus: impl FnMut(View) -> bool,
) -> Option<(Sides, View)> {
    let side = sides.side_of(active_view)?;
    let mode = sides.get(side)?;
    let tabs = mode.tabs(active_view);
    if tabs.len() < 2 {
        return None;
    }
    let idx = tabs.iter().position(|&v| v == active_view)?;
    for step in 1..tabs.len() {
        let next_idx = if forward {
            (idx + step) % tabs.len()
        } else {
            (idx + tabs.len() - step) % tabs.len()
        };
        let candidate = tabs[next_idx];
        if can_focus(candidate) {
            return Some((sides.activate(candidate), candidate));
        }
    }
    None
}

/// Switch to the next or previous tab inside the docked place whose drawn view is `active_view`.
/// Returns `None` when `active_view` is not drawn or its place holds fewer than two tabs.
#[cfg_attr(not(test), allow(dead_code))]
pub fn cycle_place_tab(sides: Sides, active_view: View, forward: bool) -> Option<(Sides, View)> {
    cycle_focusable_place_tab(sides, active_view, forward, |_| true)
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
        // The old word for a mode with This computer is "files" (the nearest old view).
        assert_eq!(PanelMode::LOCAL_FILES.as_str(), "files");
        assert_eq!(PanelMode::BOTH_BROWSERS.as_str(), "files");
        assert_eq!(
            PanelMode::pair(View::Bookmarks, View::LocalFiles).as_str(),
            "both"
        );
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
        let l = PanelMode::LOCAL_FILES;
        assert!(l.shows_files() && l.shows_local_files() && !l.shows_server());
        let r = PanelMode::FILES;
        assert!(r.shows_files() && !r.shows_local_files() && r.shows_server());
        let b = PanelMode::BOTH_BROWSERS;
        assert!(b.shows_local_files() && b.shows_server() && !b.shows_other());
        assert_eq!(l.browsers(), Some(Browsers::Local));
        assert_eq!(r.browsers(), Some(Browsers::Remote));
        assert_eq!(b.browsers(), Some(Browsers::Both { local_first: true }));
        assert_eq!(
            PanelMode::pair(View::Files, View::LocalFiles).browsers(),
            Some(Browsers::Both { local_first: false })
        );
        assert_eq!(PanelMode::BOOKMARKS.browsers(), None);
        assert_eq!(
            PanelMode::pair(View::Recent, View::LocalFiles).browsers(),
            Some(Browsers::Local)
        );
    }

    #[test]
    fn every_rail_icon_has_a_distinct_name() {
        let mut seen = std::collections::HashSet::new();
        for v in View::RAIL {
            assert!(v.label().chars().all(|c| c.is_alphabetic() || c == ' '));
            assert!(seen.insert(v.label()));
        }
        assert_eq!(View::Files.label(), "Server");
        assert_eq!(View::LocalFiles.label(), "This computer");
    }

    #[test]
    fn the_two_browser_views_draw_as_one_files_area_in_their_order() {
        use SidebarPart as P;
        assert_eq!(PanelMode::BOTH_BROWSERS.slots(), vec![Slot::Files]);
        assert_eq!(PanelMode::LOCAL_FILES.slots(), vec![Slot::Files]);
        assert_eq!(
            PanelMode::pair(View::LocalFiles, View::Recent).slots(),
            vec![Slot::Files, Slot::Sidebar(P::Recent)]
        );
        let p = plan(&input((1366.0, 768.0), PanelMode::BOTH_BROWSERS));
        assert!(p.local_first && p.local.is_shown() && p.remote.is_shown());
        let p = plan(&input(
            (1366.0, 768.0),
            PanelMode::pair(View::Files, View::LocalFiles),
        ));
        assert!(!p.local_first && p.local.is_shown() && p.remote.is_shown());
        // The stacked split is the upper list's share, whichever that is.
        let mut i = input(
            (1366.0, 768.0),
            PanelMode::pair(View::Files, View::LocalFiles),
        );
        i.state.files_split = 0.7;
        let p = plan(&i);
        assert!(p.remote.size() > p.local.size(), "{p:?}");
        i.state.mode = PanelMode::BOTH_BROWSERS;
        let p = plan(&i);
        assert!(p.local.size() > p.remote.size(), "{p:?}");
    }

    #[test]
    fn an_old_files_side_moves_to_the_two_views_once() {
        use View::{Bookmarks, Files, LocalFiles, Recent};
        let m = |mode, side| migrate_side(mode, side);
        // Local: This computer in the place of Files.
        assert_eq!(m(PanelMode::FILES, Some("local")), PanelMode::LOCAL_FILES);
        assert_eq!(
            m(PanelMode::BOOKMARKS_FILES, Some("local")),
            PanelMode::pair(Bookmarks, LocalFiles)
        );
        assert_eq!(
            m(PanelMode::pair(Files, Recent), Some("local")),
            PanelMode::pair(LocalFiles, Recent)
        );
        // Both: This computer above Server (a third view gives way).
        assert_eq!(m(PanelMode::FILES, Some("both")), PanelMode::BOTH_BROWSERS);
        assert_eq!(
            m(PanelMode::BOOKMARKS_FILES, Some("both")),
            PanelMode::BOTH_BROWSERS
        );
        // Remote, unknown or missing: unchanged.
        for side in [Some("remote"), Some("zzz"), None] {
            assert_eq!(
                m(PanelMode::BOOKMARKS_FILES, side),
                PanelMode::BOOKMARKS_FILES
            );
        }
        // Files not shown: nothing to move, whatever the old switch said.
        assert_eq!(m(PanelMode::BOOKMARKS, Some("both")), PanelMode::BOOKMARKS);
        // A mode that already has This computer (written by this version) is left alone.
        let new = PanelMode::pair(Files, LocalFiles);
        assert_eq!(m(new, Some("local")), new);
        assert_eq!(
            m(PanelMode::LOCAL_FILES, Some("both")),
            PanelMode::LOCAL_FILES
        );

        // Read from the settings: the moved layout, and the key asks for a write-back.
        let stored = |k: &str| match k {
            k if k == keys::VIEWS => Some("recent,files".to_string()),
            k if k == keys::MODE => Some("files".to_string()),
            k if k == keys::SIDE => Some("both".to_string()),
            k if k == keys::ARRANGE => Some("side_by_side".to_string()),
            _ => None,
        };
        let st = Docking::from_settings(stored, |k| (k == keys::FILES_SPLIT).then_some(0.3));
        let st_left = st.sides.left;
        assert_eq!(
            st.sides.left,
            Some(PanelMode::BOTH_BROWSERS.arranged(Arrange::SideBySide))
        );
        assert_eq!(
            st.sides.left.map(PanelMode::arrange),
            Some(Arrange::SideBySide),
            "the arrangement is kept"
        );
        assert!((st.files_split - 0.3).abs() < 1e-6, "the divider is kept");
        assert!(Docking::needs_migration_write(|k| stored(k).is_some()));
        // What is written back has no old switch in it, so the next read moves nothing.
        let w = written(st);
        assert!(!w.contains_key(keys::SIDE));
        assert!(keys_retired().contains(&keys::SIDE));
        assert!(!Docking::needs_migration_write(|k| w.contains_key(k)));
        let again = read_back(&w);
        assert_eq!(again.sides.left, st_left);
        // A later choice of Server alone is not moved back (the key is gone).
        let later = Docking {
            sides: Sides::left_only(PanelMode::FILES),
            ..again
        };
        assert_eq!(
            read_back(&written(later)).sides.left,
            Some(PanelMode::FILES)
        );
    }

    fn written(d: Docking) -> std::collections::HashMap<&'static str, serde_json::Value> {
        d.to_settings()
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect()
    }

    fn read_back(w: &std::collections::HashMap<&'static str, serde_json::Value>) -> Docking {
        Docking::from_settings(
            |k| w.get(k).and_then(|v| v.as_str()).map(str::to_string),
            |k| w.get(k).and_then(|v| v.as_f64()),
        )
    }

    #[test]
    fn the_toolbar_acts_on_the_only_browser_shown_else_the_last_used() {
        use Which::{Local, Remote};
        assert_eq!(acting_side(PanelMode::LOCAL_FILES, Remote), Local);
        assert_eq!(acting_side(PanelMode::FILES, Local), Remote);
        assert_eq!(acting_side(PanelMode::BOOKMARKS_FILES, Local), Remote);
        assert_eq!(acting_side(PanelMode::BOTH_BROWSERS, Local), Local);
        assert_eq!(acting_side(PanelMode::BOTH_BROWSERS, Remote), Remote);
        // The keyboard goes to the server's list when it is there, else this computer's.
        assert_eq!(dock_focus_target(true, true), Some(Remote));
        assert_eq!(dock_focus_target(false, true), Some(Local));
        assert_eq!(dock_focus_target(false, false), None);
    }

    #[test]
    fn the_arrangement_shows_both_browsers_and_keeps_their_order() {
        use View::{Files, LocalFiles};
        let one = |m| Sides::left_only(m);
        let arr = |s| arrange_sides(s, Side::Left, Arrange::Stacked);
        assert_eq!(arr(one(PanelMode::FILES)), one(PanelMode::BOTH_BROWSERS));
        assert_eq!(
            arr(one(PanelMode::BOOKMARKS)),
            one(PanelMode::BOTH_BROWSERS)
        );
        let r = one(PanelMode::pair(Files, LocalFiles));
        assert_eq!(arr(r), r);
        // On two sides: the pair goes to the Server view's side and leaves the other.
        let split = Sides {
            left: Some(PanelMode::pair(View::Bookmarks, LocalFiles)),
            right: Some(PanelMode::FILES),
            bottom: None,
        };
        assert_eq!(
            arr(split),
            Sides {
                left: Some(PanelMode::BOOKMARKS),
                right: Some(PanelMode::BOTH_BROWSERS),
                bottom: None,
            }
        );
        // Neither shown: where Server was last.
        let none = Sides {
            left: Some(PanelMode::BOOKMARKS),
            right: None,
            bottom: None,
        };
        assert_eq!(
            arrange_sides(none, Side::Right, Arrange::Stacked).right,
            Some(PanelMode::BOTH_BROWSERS)
        );
        assert_eq!(
            arrange_sides(none, Side::Right, Arrange::Stacked).left,
            none.left
        );
        // "Show local files" on the Server view puts This computer in its place.
        assert_eq!(
            PanelMode::BOOKMARKS_FILES.replacing(Files, LocalFiles),
            PanelMode::pair(View::Bookmarks, LocalFiles)
        );
        assert_eq!(
            PanelMode::BOTH_BROWSERS.replacing(Files, LocalFiles),
            PanelMode::LOCAL_FILES
        );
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
        let s = Docking {
            sides: Sides {
                left: Some(
                    PanelMode::pair(View::Files, View::LocalFiles).arranged(Arrange::SideBySide),
                ),
                right: Some(
                    PanelMode::pair(View::Transfers, View::Recent).arranged(Arrange::SideBySide),
                ),
                bottom: Some(PanelMode::QUICK_COMMANDS),
            },
            split: 0.3,
            right_split: 0.7,
            files_split: 0.6,
            sbs_split: 0.35,
            beside_split: 0.4,
            right_beside_split: 0.65,
            bottom_beside_split: 0.3,
            bottom_split: 0.4,
            pair_arrange: Arrange::SideBySide,
            floats: Floats::NONE,
        };
        let back = read_back(&written(s));
        assert_eq!(back.sides, s.sides);
        assert!((back.split - 0.3).abs() < 1e-6);
        assert!((back.right_split - 0.7).abs() < 1e-6);
        assert!((back.files_split - 0.6).abs() < 1e-6);
        assert!((back.sbs_split - 0.35).abs() < 1e-6);
        assert!((back.beside_split - 0.4).abs() < 1e-6);
        assert!((back.right_beside_split - 0.65).abs() < 1e-6);
        assert!((back.bottom_beside_split - 0.3).abs() < 1e-6);
        // Review finding: the bottom's stacked divider was not saved, and every settings reload
        // (any window's save) put it back to the default.
        assert!((back.bottom_split - 0.4).abs() < 1e-6);
        let cur = Docking {
            bottom_split: 0.25,
            ..s
        };
        let (reloaded, _) = on_reload(Some((cur, cur.sides)), read_back(&written(cur)), 2, 1, 0)
            .expect("a newer read applies");
        assert!((reloaded.bottom_split - 0.25).abs() < 1e-6);
        for side in Side::BOTH {
            let m = back.sides.get(side).expect("both sides");
            assert_eq!(m.arrange(), Arrange::SideBySide, "{side:?}");
        }
        // The browser pair's old key says what an older version reads for it.
        assert_eq!(
            written(s).get(keys::ARRANGE).and_then(|v| v.as_str()),
            Some("side_by_side")
        );
        assert_eq!(Arrange::parse("x"), Arrange::Stacked);
    }

    /// The panel in a window `h` logical px high (the tab bar is 30; the rail has no height of
    /// its own to take off: it stands beside the panel).
    fn panel_h(window_h: f32) -> f32 {
        window_h - 30.0
    }

    fn input(window: (f32, f32), mode: PanelMode) -> DockInput {
        DockInput {
            // The panel's default width.
            width: 260.0,
            height: panel_h(window.1),
            state: PanelState {
                mode,
                ..PanelState::default()
            },
            // Four bookmarks and a Recent row: what the owner's screenshots show.
            bookmarks_content: 40.0 + 4.0 * 26.0 + 70.0,
            prefer_bookmarks: false,
            active: Which::Remote,
            remote_extra: 0.0,
            local_extra: 0.0,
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

    /// Every mode with a browser in it: each browser alone, the two together in both orders,
    /// and each with another view above or below.
    fn file_modes() -> Vec<PanelMode> {
        use View::{Bookmarks, Files, LocalFiles, Transfers};
        vec![
            PanelMode::FILES,
            PanelMode::LOCAL_FILES,
            PanelMode::BOTH_BROWSERS,
            PanelMode::pair(Files, LocalFiles),
            PanelMode::BOOKMARKS_FILES,
            PanelMode::pair(Bookmarks, LocalFiles),
            PanelMode::pair(LocalFiles, Transfers),
        ]
    }

    #[test]
    fn every_list_that_is_shown_has_at_least_four_rows_at_every_window_size() {
        for win in WINDOWS {
            for mode in file_modes() {
                for arrange in [Arrange::Stacked, Arrange::SideBySide] {
                    let mut i = input(win, mode);
                    i.state.mode = mode.arranged(arrange);
                    let p = plan(&i);
                    let mut shown = 0;
                    for (name, part) in [("local", p.local), ("remote", p.remote)] {
                        if let Part::Shown(h) = part {
                            shown += 1;
                            assert!(
                                metrics::rows_in(h) >= 4,
                                "{win:?} {mode:?} {arrange:?}: {name} shows {} rows ({h} px)",
                                metrics::rows_in(h)
                            );
                        }
                    }
                    assert!(shown >= 1, "{win:?} {mode:?}: no list at all");
                }
            }
        }
    }

    #[test]
    fn both_browsers_keep_both_lists_in_a_normal_window() {
        for win in [(1280.0, 720.0), (1366.0, 768.0), (1333.0, 853.0)] {
            let p = plan(&input(win, PanelMode::BOTH_BROWSERS));
            assert!(p.local.is_shown() && p.remote.is_shown(), "{win:?}: {p:?}");
            // A browser with the bookmarks keeps both too.
            let p = plan(&input(win, PanelMode::BOOKMARKS_FILES));
            assert!(
                p.bookmarks.is_shown() && p.remote.is_shown(),
                "{win:?}: {p:?}"
            );
        }
    }

    #[test]
    fn the_parts_never_add_up_to_more_than_the_panel() {
        let mut modes = file_modes();
        modes.extend(PanelMode::ALL);
        for win in WINDOWS {
            for &mode in &modes {
                for (arrange, width) in [
                    (Arrange::Stacked, 260.0),
                    (Arrange::SideBySide, 260.0),
                    (Arrange::SideBySide, 400.0),
                ] {
                    let mut i = input(win, mode);
                    i.state.mode = mode.arranged(arrange);
                    i.width = width;
                    let p = plan(&i);
                    let grip = if p.bookmarks.is_shown() && p.files.is_shown() {
                        metrics::GRIP
                    } else {
                        0.0
                    };
                    if let Some((a, b)) = p.columns {
                        // Side by side: each place the whole height, the widths and the
                        // divider the whole width.
                        assert!(p.bookmarks.size() <= i.height + 0.01, "{p:?}");
                        assert!(p.files.size() <= i.height + 0.01, "{p:?}");
                        assert!((a + b + metrics::GRIP - width).abs() < 0.01, "{p:?}");
                        assert!(a >= metrics::MIN_LIST_W && b >= metrics::MIN_LIST_W);
                    } else {
                        let outer = p.bookmarks.size() + p.files.size() + grip;
                        assert!(outer <= i.height + 0.01, "{win:?} {mode:?}: {p:?}");
                    }
                    if p.files.is_shown() {
                        let note = if p.side_by_side_refused {
                            metrics::NOTE_BAR
                        } else {
                            0.0
                        };
                        assert!(
                            p.files_body + metrics::TOOLBAR + note <= p.files.size() + 0.01,
                            "{win:?} {mode:?}: {p:?}"
                        );
                    }
                    if p.files.is_shown() && !p.side_by_side {
                        let inner_grip = if p.local.is_shown() && p.remote.is_shown() {
                            metrics::GRIP
                        } else {
                            0.0
                        };
                        let inner = p.local.size() + p.remote.size() + inner_grip;
                        assert!(inner <= p.files_body + 0.01, "{win:?} {mode:?}: {p:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_bookmark_half_gets_at_most_what_it_has_to_show() {
        let mut i = input((1333.0, 853.0), PanelMode::BOOKMARKS_FILES);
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
        // Tiny: the bookmarks collapse to a bar, the browser keeps the room.
        let mut i = input((800.0, 280.0), PanelMode::BOOKMARKS_FILES);
        let p = plan(&i);
        assert_eq!(p.bookmarks, Part::Bar);
        assert!(p.files.is_shown() && p.remote.is_shown());
        // The user asked for the bookmarks: they get the room, the browser a bar.
        i.prefer_bookmarks = true;
        let p = plan(&i);
        assert!(p.bookmarks.is_shown());
        assert_eq!(p.files, Part::Bar);
        // The two browsers in a panel that short: one plus the Local | Remote bar, the active
        // one shown.
        let mut i = input((800.0, 300.0), PanelMode::BOTH_BROWSERS);
        let p = plan(&i);
        assert_eq!(p.local, Part::Bar);
        assert!(p.remote.is_shown());
        i.active = Which::Local;
        let p = plan(&i);
        assert!(p.local.is_shown());
        assert_eq!(p.remote, Part::Bar);
    }

    #[test]
    fn side_by_side_needs_room_for_two_lists_and_says_so_when_refused() {
        let mut i = input((1333.0, 853.0), PanelMode::BOTH_BROWSERS);
        i.state.mode = i.state.mode.arranged(Arrange::SideBySide);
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
        // Only one browser shown (with or without another view): nothing to arrange, nothing
        // refused.
        for mode in [
            PanelMode::LOCAL_FILES,
            PanelMode::FILES,
            PanelMode::BOOKMARKS_FILES,
        ] {
            i.state.mode = mode;
            i.width = 200.0;
            let p = plan(&i);
            assert!(!p.side_by_side_refused && !p.side_by_side, "{mode:?}");
        }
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
        let mut i = input((1333.0, 853.0), PanelMode::BOTH_BROWSERS);
        i.state.mode = i.state.mode.arranged(Arrange::SideBySide);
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
        // With Server first (left), the same split gives the server's list the 60%.
        i.state.mode = PanelMode::pair(View::Files, View::LocalFiles).arranged(Arrange::SideBySide);
        let p = plan(&i);
        assert!(p.remote.size() > p.local.size());
        i.state.mode = PanelMode::BOTH_BROWSERS;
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
            for mode in file_modes() {
                let mut i = input((0.0, 0.0), mode);
                i.width = w;
                i.height = h;
                let p = plan(&i);
                for part in [p.bookmarks, p.files, p.local, p.remote] {
                    assert!(part.size() >= 0.0, "{part:?}");
                }
            }
        }
    }

    #[test]
    fn missing_or_wild_settings_are_the_defaults() {
        let d = Docking::default();
        let none = Docking::from_settings(|_| None, |_| None);
        assert_eq!(none, d);
        let wild = Docking::from_settings(|_| Some("zzz".into()), |_| Some(f64::NAN));
        assert_eq!(wild.sides, Sides::left_only(PanelMode::BOOKMARKS));
        assert_eq!(wild.split, 0.5);
        assert_eq!(wild.right_split, 0.5);
        let huge = Docking::from_settings(|_| None, |_| Some(1e9));
        assert_eq!(huge.split, 1.0);
    }

    /// The layout with one side per view taken back from the settings, as written.
    fn dk(sides: Sides) -> Docking {
        Docking {
            sides,
            ..Docking::default()
        }
    }

    fn sl(mode: PanelMode) -> Sides {
        Sides::left_only(mode)
    }

    /// A possible cause of the Show switch ignoring a click on Files (on-screen pass): every
    /// settings write reloads the settings and the panel took the stored state each time, so a
    /// read that started before the click put the old mode back. Only such stale reads are
    /// dropped: a newer one (an import) still applies.
    #[test]
    fn a_settings_read_older_than_the_panels_last_write_changes_nothing() {
        let stored = dk(sl(PanelMode::BOOKMARKS_FILES));
        let (first, saved) = on_reload(None, stored, 1, 0, 0).expect("the first read applies");
        assert_eq!(
            (first.sides, saved),
            (
                sl(PanelMode::BOOKMARKS_FILES),
                sl(PanelMode::BOOKMARKS_FILES)
            )
        );
        let clicked = Docking {
            sides: sl(PanelMode::FILES),
            ..first
        };
        let chosen = sl(PanelMode::FILES);
        // The click was written when read 5 was the latest started: reads up to 5 are stale.
        assert_eq!(on_reload(Some((clicked, chosen)), stored, 5, 5, 0), None);
        assert_eq!(on_reload(Some((clicked, chosen)), stored, 3, 5, 0), None);
        // While a write is in flight (`pending_writes > 0`), even a newer read cannot overwrite
        // the panel's local state before the write commits and latches `written_gen`.
        assert_eq!(on_reload(Some((clicked, chosen)), stored, 6, 0, 1), None);
        // A read that started after the write is a real change and applies.
        let imported = Docking {
            sides: Sides {
                left: Some(PanelMode::BOOKMARKS),
                right: Some(PanelMode::BOTH_BROWSERS),
                bottom: None,
            },
            ..stored
        };
        let (s, saved) = on_reload(Some((clicked, chosen)), imported, 6, 5, 0).expect("applies");
        assert_eq!((s.sides, saved), (imported.sides, imported.sides));
    }

    #[test]
    fn a_mode_shown_for_now_survives_a_reload_of_the_same_choice() {
        let stored = dk(sl(PanelMode::BOOKMARKS));
        let (now, prefer_bookmarks, opened_sidebar) =
            reveal_dock_files_state(stored, Side::Left, false, false);
        assert_eq!(now.sides, sl(PanelMode::BOOKMARKS_FILES));
        assert!(!prefer_bookmarks);
        assert!(opened_sidebar);

        // Reloading the same stored settings preserves the transient reveal without clobbering
        // the saved mode.
        let (reloaded, saved) =
            on_reload(Some((now, stored.sides)), stored, 9, 1, 0).expect("applies");
        assert_eq!(reloaded.sides, sl(PanelMode::BOOKMARKS_FILES));
        assert_eq!(saved, sl(PanelMode::BOOKMARKS));

        // In a short window, prefer_bookmarks = false ensures the browser is shown (not folded
        // to a bar).
        let mut short = input((800.0, 360.0), PanelMode::BOOKMARKS_FILES);
        short.prefer_bookmarks = prefer_bookmarks;
        assert!(plan(&short).files.is_shown());
    }

    #[test]
    fn a_reveal_of_the_server_keeps_this_computer_on_screen() {
        use View::{Bookmarks, Files, LocalFiles, Transfers};
        let reveal = |mode| {
            reveal_dock_files_state(dk(sl(mode)), Side::Left, true, false)
                .0
                .sides
                .left
        };
        // This computer shown (alone or with another view): it stays, Server under it.
        assert_eq!(
            reveal(PanelMode::LOCAL_FILES),
            Some(PanelMode::BOTH_BROWSERS)
        );
        assert_eq!(
            reveal(PanelMode::pair(Bookmarks, LocalFiles)),
            Some(PanelMode::BOTH_BROWSERS)
        );
        // Server shown already: nothing changes (its place and order are kept).
        let r = PanelMode::pair(Files, LocalFiles);
        assert_eq!(reveal(r), Some(r));
        assert_eq!(
            reveal(PanelMode::BOOKMARKS_FILES),
            Some(PanelMode::BOOKMARKS_FILES)
        );
        // Otherwise Server joins the first view.
        assert_eq!(
            reveal(PanelMode::pair(Transfers, Bookmarks)),
            Some(PanelMode::pair(Transfers, Files))
        );
        // The sidebar was already open: the reveal did not open it.
        let (_, _, opened) = reveal_dock_files_state(Docking::default(), Side::Left, true, false);
        assert!(!opened);
    }

    #[test]
    fn a_reveal_of_the_server_comes_on_the_side_it_was_last_on() {
        use View::{Bookmarks, Files, LocalFiles};
        // This computer on the left, Server last on the right (hidden): it comes on the right,
        // alone, and the left side is left as it was.
        let local_left = dk(sl(PanelMode::pair(Bookmarks, LocalFiles)));
        let (now, _, _) = reveal_dock_files_state(local_left, Side::Right, true, false);
        assert_eq!(
            now.sides,
            Sides {
                left: Some(PanelMode::pair(Bookmarks, LocalFiles)),
                right: Some(PanelMode::FILES),
                bottom: None,
            }
        );
        // Server on the right already: nothing moves.
        let (again, _, _) = reveal_dock_files_state(now, Side::Left, true, false);
        assert_eq!(again.sides, now.sides);
        assert_eq!(now.sides.side_of(Files), Some(Side::Right));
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
        let mut i = input((1366.0, 768.0), PanelMode::BOOKMARKS_FILES);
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

    /// This computer's transfer strip is in the plan like the remote side's extras: in every
    /// arrangement (alone, beside another view, with the Server list stacked or side by side),
    /// a shown list keeps its rows under what it draws besides.
    #[test]
    fn this_computer_keeps_four_rows_above_its_transfer_strip_in_every_arrangement() {
        for win in WINDOWS {
            for mode in file_modes() {
                // Side by side on a side as wide as it is, and on one wide enough for two lists
                // (any two places then sit in columns, a file list's strip under it in its own).
                for (arrange, wide) in [
                    (Arrange::Stacked, false),
                    (Arrange::SideBySide, false),
                    (Arrange::SideBySide, true),
                ] {
                    for (local, remote) in [(0.0, 0.0), (26.0, 0.0), (60.0, 26.0), (120.0, 60.0)] {
                        let mut i = input(win, mode);
                        i.state.mode = mode.arranged(arrange);
                        if wide {
                            i.width = side_by_side_width();
                        }
                        i.local_extra = local;
                        i.remote_extra = remote;
                        let (_, p, _) = plan_with_tabs(&i);
                        let what =
                            format!("{win:?} {mode:?} {arrange:?} wide {wide} {local}/{remote}");
                        // The browser pair side by side: each list is the files body tall (its
                        // `Part` is its width).
                        let tall = |part: Part| match part {
                            Part::Shown(_) if p.side_by_side => Some(p.files_body),
                            Part::Shown(h) => Some(h),
                            _ => None,
                        };
                        if let Some(h) = tall(p.local) {
                            assert!(metrics::rows_in(h - local) >= 4, "local: {what}");
                        }
                        if let Some(h) = tall(p.remote) {
                            assert!(metrics::rows_in(h - remote) >= 4, "remote: {what}");
                        }
                    }
                }
            }
        }
        // It counts: with a tall strip, the two lists stacked need more room than without.
        let mut i = input((949.0, 553.0), PanelMode::BOTH_BROWSERS);
        let need = |i: &DockInput| files_min(i.state.mode.browsers(), false, false, i);
        let before = need(&i);
        i.local_extra = 60.0;
        assert_eq!(need(&i), before + 60.0);
    }

    /// Review finding: the plan did not count what the remote side draws besides its list (the
    /// row of open browsers, the transfer strip, a connection banner).
    #[test]
    fn the_remote_list_keeps_four_rows_with_extras_drawn_above_or_below_it() {
        for win in WINDOWS {
            for extra in [0.0, 26.0, 60.0, 120.0] {
                let mut i = input(win, PanelMode::BOTH_BROWSERS);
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
    fn rail_tooltips_are_one_short_line_that_says_drag_to_move() {
        let one = view_tip_line("Bookmarks (Ctrl+Shift+B)", " - shown");
        let files = files_tip_line(
            "Server (Ctrl+Shift+Y)",
            "Transfer history",
            " - shown",
            " 2 transfers running.",
            "",
        );
        for t in [one, files] {
            assert!(!t.contains('\n'), "{t}");
            assert!(t.len() <= 170, "{} chars: {t}", t.len());
            assert!(t.contains("drag to move"), "{t}");
            assert!(t.contains("Right-click: more"), "{t}");
            assert!(!t.contains("stack") && !t.contains("own window"), "{t}");
        }
    }

    #[test]
    fn the_key_leaves_the_docked_view_first() {
        assert_eq!(files_key(true, true), FilesKey::LeaveDock);
        assert_eq!(files_key(true, false), FilesKey::LeaveDock);
    }

    #[test]
    fn files_means_the_side_panel_for_an_ssh_tab_whatever_is_on_screen() {
        // One meaning: the Server view comes up even when it was hidden (the rail's Files icon
        // would have shown it) and whether or not the tab holds a Files pane of the host.
        assert_eq!(files_key(false, true), FilesKey::ShowDock);
    }

    #[test]
    fn open_files_keeps_asking_for_the_keyboard_until_it_lands() {
        // Dock not installed yet: pending, whether or not the keyboard landed.
        assert!(dock_focus_pending(false, false));
        assert!(dock_focus_pending(false, true));
        // Dock present and the keyboard in it: done.
        assert!(!dock_focus_pending(true, true));
        // Dock present but the keyboard did not land (first frame after the reveal): still asked.
        assert!(dock_focus_pending(true, false));
    }

    #[test]
    fn the_pending_request_retries_a_bounded_number_of_frames_and_ends_when_cleared() {
        assert!(dock_retry_due(true, 0));
        assert!(dock_retry_due(true, DOCK_FOCUS_RETRIES - 1));
        assert!(!dock_retry_due(true, DOCK_FOCUS_RETRIES));
        // Cleared (the keyboard landed, or the user moved it): nothing is retried.
        assert!(!dock_retry_due(false, 0));
        // A retry that lands in an installed browser clears the request (`dock_focus_pending`).
        assert!(!dock_focus_pending(true, true));
    }

    #[test]
    fn the_user_moving_the_keyboard_elsewhere_cancels_the_request() {
        assert!(dock_wish_cancelled_by(false));
        assert!(!dock_wish_cancelled_by(true));
    }

    #[test]
    fn without_an_ssh_tab_the_user_is_told_how_to_pick_a_host() {
        assert_eq!(files_key(false, false), FilesKey::NotSsh);
    }

    // ------------------------------------------------------------ the rail

    use View::{Bookmarks, Files, QuickCommands, Recent, Transfers};

    /// Everything on the left side (the layout before there was a right one).
    fn rs(mode: PanelMode, open: bool) -> RailState {
        RailState {
            sides: Sides::left_only(mode),
            open,
            last: LastSides::default(),
            floats: Floats::NONE,
        }
    }

    /// `left` and `right`, open, with where the views are remembered as their places.
    fn two(left: Option<PanelMode>, right: Option<PanelMode>) -> RailState {
        let sides = Sides {
            left,
            right,
            bottom: None,
        };
        RailState {
            sides,
            open: true,
            last: LastSides::default().record(sides),
            floats: Floats::NONE,
        }
    }

    /// The Quick commands shortcut with the saved layout the one on screen (no transient reveal).
    fn qt(s: RailState, prev: QuickBack) -> (RailState, QuickBack) {
        quick_toggle(s, s.sides, prev)
    }

    /// What the sides show, open or not, and the windows: the state less where hidden file
    /// views were (`FilesBack`, remembered by any change that hides one).
    fn panel(p: RailState) -> RailState {
        RailState {
            last: LastSides {
                files: FilesBack::default(),
                ..p.last
            },
            ..p
        }
    }

    #[test]
    fn the_two_browser_views_are_shown_stacked_and_hidden_like_any_other() {
        use View::LocalFiles;
        // A click shows This computer alone (in place of Server).
        let server = rs(PanelMode::FILES, true);
        assert_eq!(
            panel(click(server, LocalFiles)),
            rs(PanelMode::LOCAL_FILES, true)
        );
        // Dropped on the lower half of Server it stacks under it; on This computer's upper half,
        // Server goes above it.
        assert_eq!(
            place(server, LocalFiles, Zone::Below(Files)),
            rs(PanelMode::pair(Files, LocalFiles), true)
        );
        let local = rs(PanelMode::LOCAL_FILES, true);
        assert_eq!(
            place(local, Files, Zone::Below(LocalFiles)),
            rs(PanelMode::BOTH_BROWSERS, true)
        );
        // In the pair, Hide takes one; the other stays alone.
        let both = rs(PanelMode::BOTH_BROWSERS, true);
        assert_eq!(panel(choose(both, Files, Choice::Hide)), local);
        assert_eq!(panel(choose(both, LocalFiles, Choice::Hide)), server);
        // The menu reorders the pair (Server above This computer) and docks either elsewhere.
        assert_eq!(
            menu_choices(both, Files),
            vec![
                Choice::Dock(Side::Left),
                Choice::Dock(Side::Right),
                Choice::Dock(Side::Bottom),
                Choice::OwnWindow,
                Choice::Hide
            ]
        );
        assert_eq!(
            menu_choices(both, LocalFiles),
            vec![
                Choice::Dock(Side::Left),
                Choice::Dock(Side::Right),
                Choice::Dock(Side::Bottom),
                Choice::StackWith(Files),
                Choice::OwnWindow,
                Choice::Hide
            ]
        );
        assert_eq!(
            choose(both, LocalFiles, Choice::StackWith(Files)),
            rs(PanelMode::pair(Files, LocalFiles), true)
        );
        // With the bookmarks and Server, This computer dropped under Server takes the
        // bookmarks' place (never more than two on a side).
        let bm = rs(PanelMode::BOOKMARKS_FILES, true);
        assert_eq!(
            place(bm, LocalFiles, Zone::Below(Files)),
            rs(PanelMode::pair(Files, LocalFiles), true)
        );
        // Collapsed with the pair: either icon brings the pair back.
        let c = rs(PanelMode::BOTH_BROWSERS, false);
        assert_eq!(click(c, LocalFiles), both);
        assert_eq!(click(c, Files), both);
        // A click on the only shown browser collapses the panel.
        assert_eq!(click(local, LocalFiles), rs(PanelMode::LOCAL_FILES, false));
        // History and Quick commands work beside This computer too (History's shortcut hides
        // the file views of its own place only: This computer stays).
        let h = history_toggle(rs(PanelMode::pair(LocalFiles, Transfers), true));
        assert!(h.open);
        assert_eq!(h.sides, Sides::left_only(PanelMode::LOCAL_FILES));
        assert_eq!(
            qt(
                rs(PanelMode::pair(LocalFiles, QuickCommands), true),
                QuickBack::Was(PanelMode::BOOKMARKS)
            )
            .0,
            local
        );
    }

    #[test]
    fn every_view_is_listed_once_in_tab_order_and_every_one_is_a_panel_view() {
        use View::LocalFiles;
        assert_eq!(
            View::RAIL,
            [
                Bookmarks,
                LocalFiles,
                Files,
                Recent,
                Transfers,
                QuickCommands
            ]
        );
        for (i, v) in View::RAIL.into_iter().enumerate() {
            assert_eq!(View::parse_key(v.key()), Some(v));
            assert_eq!(v.index(), i);
        }
        // Server keeps the stored word of the single Files view: saved layouts keep it.
        assert_eq!(View::parse_key("files"), Some(Files));
        assert_eq!(View::parse_key("local_files"), Some(LocalFiles));
        assert_eq!(
            PanelMode::parse_list("local_files,files"),
            Some(PanelMode::BOTH_BROWSERS)
        );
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
        assert_eq!(
            panel(click(s, Transfers)),
            rs(PanelMode::alone(Transfers), true)
        );
        assert_eq!(
            place(s, Transfers, Zone::Below(Files)),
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
            vec![
                Choice::Dock(Side::Left),
                Choice::Dock(Side::Right),
                Choice::Dock(Side::Bottom),
                Choice::StackWith(Files),
                Choice::OwnWindow
            ]
        );
        assert_eq!(
            panel(choose(s, Transfers, Choice::Dock(Side::Left))),
            rs(PanelMode::alone(Transfers), true)
        );
        let both = rs(PanelMode::pair(Files, Transfers), true);
        assert_eq!(
            panel(choose(both, Transfers, Choice::Hide)),
            rs(PanelMode::FILES, true)
        );
    }

    #[test]
    fn a_dropped_icon_stacks_with_a_docked_view_and_never_makes_a_third() {
        let one = rs(PanelMode::BOOKMARKS, true);
        let two = panel(place(one, Files, Zone::Below(Bookmarks)));
        assert_eq!(two, rs(PanelMode::BOOKMARKS_FILES, true));
        // Above: the dropped view goes first.
        assert_eq!(
            place(one, Files, Zone::Above(Bookmarks)),
            rs(PanelMode::pair(Files, Bookmarks), true)
        );
        // A third view dropped on one of a pair takes the other's place.
        let three = panel(place(two, QuickCommands, Zone::Below(Bookmarks)));
        assert_eq!(three, rs(PanelMode::pair(Bookmarks, QuickCommands), true));
        let three = panel(place(two, QuickCommands, Zone::Above(Files)));
        assert_eq!(three, rs(PanelMode::pair(QuickCommands, Files), true));
        // Dropped on its own half, on a view that is not shown, or with the sides collapsed:
        // nothing changes.
        assert_eq!(place(two, Files, Zone::Below(Files)), two);
        assert_eq!(place(one, Files, Zone::Below(Recent)), one);
        let c = rs(PanelMode::BOOKMARKS, false);
        assert_eq!(place(c, Files, Zone::Below(Bookmarks)), c);
        // A move inside a pair reorders it.
        assert_eq!(
            place(two, Bookmarks, Zone::Below(Files)),
            rs(PanelMode::pair(Files, Bookmarks), true)
        );
    }

    #[test]
    fn a_drop_on_the_edge_of_an_open_side_adds_below_its_view() {
        use View::LocalFiles;
        // The owner's report: This computer on the right, Server dropped on the right edge strip
        // took its place. Now it goes below it.
        let sbs = |m: PanelMode| m.arranged(Arrange::SideBySide);
        let s = two(Some(PanelMode::BOOKMARKS), Some(PanelMode::LOCAL_FILES));
        let d = place(s, Files, Zone::Edge(Side::Right));
        // Alongside it, as the owner asked: the two browsers side by side, Server outermost.
        assert_eq!(d.sides.right, Some(sbs(PanelMode::pair(LocalFiles, Files))));
        assert_eq!(d.sides.left, Some(PanelMode::BOOKMARKS));
        assert!(edge_adds(s, Side::Right, Files));
        assert_eq!(newly_side_by_side(s.sides, d.sides), vec![Side::Right]);
        // On the left edge the dropped view is the outer (left) one.
        let l = two(Some(PanelMode::LOCAL_FILES), None);
        assert_eq!(
            place(l, Files, Zone::Edge(Side::Left)).sides.left,
            Some(sbs(PanelMode::pair(Files, LocalFiles)))
        );
        // On the lower quarter of the other browser: stacked, whatever was chosen before.
        assert_eq!(
            place(s, Files, Zone::Below(LocalFiles)).sides.right,
            Some(PanelMode::pair(LocalFiles, Files))
        );
        let sbs_pair = two(None, Some(sbs(PanelMode::pair(LocalFiles, Files))));
        assert_eq!(
            place(sbs_pair, Files, Zone::Above(LocalFiles)).sides.right,
            Some(PanelMode::pair(Files, LocalFiles))
        );
        // Not a browser pair: an edge drop stacks.
        let b = two(None, Some(PanelMode::BOOKMARKS));
        assert_eq!(
            place(b, Files, Zone::Edge(Side::Right)).sides.right,
            Some(PanelMode::pair(Bookmarks, Files))
        );
        let both = two(None, Some(PanelMode::pair(LocalFiles, Files)));
        // Dropped on the edge where it already is: nothing moves, the stacked choice stays, and
        // the band does not say "Add".
        assert_eq!(
            place(both, Files, Zone::Edge(Side::Right)).sides,
            both.sides
        );
        assert_eq!(
            place(sbs_pair, Files, Zone::Edge(Side::Right)).sides,
            sbs_pair.sides
        );
        assert!(!edge_adds(both, Side::Right, Files));
        assert!(edge_adds(both, Side::Right, Bookmarks));
        // Bookmarks and Recent are never parted by an edge drop: the dropped one keeps its
        // partner, the other view gives way.
        let fr = two(Some(PanelMode::pair(Files, Recent)), None);
        assert_eq!(
            place(fr, Bookmarks, Zone::Edge(Side::Left)).sides.left,
            Some(PanelMode::pair(Bookmarks, Recent))
        );
        let fb = two(None, Some(PanelMode::pair(Files, Bookmarks)));
        assert_eq!(
            place(fb, Recent, Zone::Edge(Side::Right)).sides.right,
            Some(PanelMode::pair(Bookmarks, Recent))
        );
        assert!(side_by_side_width() - metrics::GRIP >= 2.0 * metrics::MIN_LIST_W);
        // From the other side: it leaves there.
        let s = two(Some(PanelMode::FILES), Some(PanelMode::LOCAL_FILES));
        let d = place(s, Files, Zone::Edge(Side::Right));
        assert_eq!(d.sides.right, Some(sbs(PanelMode::pair(LocalFiles, Files))));
        assert_eq!(d.sides.left, None);
        // Two there already: the second gives way (never more than two).
        let s = two(None, Some(PanelMode::pair(Bookmarks, LocalFiles)));
        let d = place(s, Files, Zone::Edge(Side::Right));
        assert_eq!(d.sides.right, Some(PanelMode::pair(Bookmarks, Files)));
        // Already there: nothing changes.
        let s = two(None, Some(PanelMode::pair(LocalFiles, Files)));
        assert_eq!(place(s, Files, Zone::Edge(Side::Right)).sides, s.sides);
        // An empty side: alone, as before; its band says Dock.
        let s = two(Some(PanelMode::BOOKMARKS), None);
        assert!(!edge_adds(s, Side::Right, Files));
        assert_eq!(
            place(s, Files, Zone::Edge(Side::Right)).sides.right,
            Some(PanelMode::FILES)
        );
        // Collapsed sides: alone, as before.
        let c = RailState {
            open: false,
            ..two(None, Some(PanelMode::LOCAL_FILES))
        };
        assert!(!edge_adds(c, Side::Right, Files));
        assert_eq!(
            place(c, Files, Zone::Edge(Side::Right)).sides.right,
            Some(PanelMode::FILES)
        );
        // The menu's Dock right stays "alone there".
        let s = two(None, Some(PanelMode::LOCAL_FILES));
        assert_eq!(
            choose(s, Files, Choice::Dock(Side::Right)).sides.right,
            Some(PanelMode::FILES)
        );
    }

    #[test]
    fn a_view_docked_on_the_other_side_leaves_the_first_and_is_on_one_side_only() {
        use View::LocalFiles;
        // Server dropped on the right edge: it leaves the left pair and is alone on the right.
        let s = rs(PanelMode::pair(LocalFiles, Files), true);
        let moved = place(s, Files, Zone::Edge(Side::Right));
        assert_eq!(moved.sides.left, Some(PanelMode::LOCAL_FILES));
        assert_eq!(moved.sides.right, Some(PanelMode::FILES));
        assert_eq!(moved.last.get(Files), Side::Right);
        // Every view is on one side at most, whatever is dropped where.
        let zones = |s: RailState| {
            let mut z: Vec<Zone> = Side::BOTH.into_iter().map(Zone::Edge).collect();
            for v in s.sides.views() {
                z.push(Zone::Above(v));
                z.push(Zone::Below(v));
            }
            z
        };
        let mut states = vec![moved, s, rs(PanelMode::BOOKMARKS, true)];
        for _ in 0..2 {
            let mut next = Vec::new();
            for st in &states {
                for v in View::RAIL {
                    for z in zones(*st) {
                        next.push(place(*st, v, z));
                    }
                }
            }
            states = next;
        }
        for st in states {
            for v in View::RAIL {
                let on: Vec<Side> = Side::BOTH
                    .into_iter()
                    .filter(|sd| st.sides.get(*sd).is_some_and(|m| m.holds(v)))
                    .collect();
                assert!(on.len() <= 1, "{v:?} on {on:?}: {st:?}");
            }
            // Bookmarks and Recent (one list) are never on different sides.
            let (b, r) = (st.sides.side_of(Bookmarks), st.sides.side_of(Recent));
            assert!(b.is_none() || r.is_none() || b == r, "{st:?}");
            for side in Side::BOTH {
                assert!(
                    st.sides.get(side).is_none_or(|m| m.views().count() <= 2),
                    "{side:?}: {st:?}"
                );
            }
        }
    }

    #[test]
    fn a_hidden_view_comes_back_on_the_side_it_was_last_on() {
        use View::LocalFiles;
        let s = two(Some(PanelMode::LOCAL_FILES), Some(PanelMode::FILES));
        // Server hidden: its side shows nothing, the left one stays.
        let hidden = click(s, Files);
        assert_eq!(hidden.sides.right, None);
        assert_eq!(hidden.sides.left, Some(PanelMode::LOCAL_FILES));
        assert!(hidden.open);
        // A click brings it back on the right, not on the left.
        let back = click(hidden, Files);
        assert_eq!(back.sides, s.sides);
        // The only view on screen: the sides collapse and keep it.
        let only = two(None, Some(PanelMode::FILES));
        let c = click(only, Files);
        assert!(!c.open);
        assert_eq!(c.sides, only.sides);
        assert_eq!(click(c, Files), only);
        // A click on a view in a pair shows it alone on its side; the other side stays.
        let pair = two(
            Some(PanelMode::BOOKMARKS),
            Some(PanelMode::pair(Transfers, Files)),
        );
        let alone = click(pair, Transfers);
        assert_eq!(alone.sides.right, Some(PanelMode::alone(Transfers)));
        assert_eq!(alone.sides.left, Some(PanelMode::BOOKMARKS));
        // Hide in a pair keeps the other; LocalFiles first time comes on the left.
        assert_eq!(
            choose(pair, Files, Choice::Hide).sides.right,
            Some(PanelMode::alone(Transfers))
        );
        assert_eq!(
            click(pair, LocalFiles).sides.left,
            Some(PanelMode::LOCAL_FILES)
        );
    }

    #[test]
    fn a_view_hidden_by_its_icon_does_not_come_back_with_another_one() {
        use View::LocalFiles;
        let empty = Sides {
            left: None,
            right: None,
            bottom: None,
        };
        // Transfers alone on the right, nothing on the left: its click hides it (the sides
        // collapse); a click on Bookmarks then shows Bookmarks only.
        let only = two(None, Some(PanelMode::alone(Transfers)));
        let hidden = click(only, Transfers);
        assert!(!hidden.open);
        let b = click(hidden, Bookmarks);
        assert!(b.open);
        assert_eq!(b.sides, Sides::left_only(PanelMode::BOOKMARKS));
        // The Quick commands shortcut and the menu the same. The History shortcut is the file
        // family's: History comes back as a tab of the Server it was hidden with (This computer,
        // not on screen then, stays hidden).
        let q = click(two(None, Some(PanelMode::FILES)), Files);
        assert_eq!(
            history_toggle(q).sides,
            empty.put(
                Side::Right,
                PanelMode::FILES
                    .with_tab(Files, Transfers)
                    .activate(Transfers)
            )
        );
        assert_eq!(
            choose(q, LocalFiles, Choice::Dock(Side::Left)).sides,
            Sides::left_only(PanelMode::LOCAL_FILES)
        );
        let (qs, _) = qt(q, QuickBack::Unknown);
        assert_eq!(qs.sides, Sides::left_only(PanelMode::QUICK_COMMANDS));
        assert_eq!(
            place(q, Recent, Zone::Edge(Side::Left)).sides,
            Sides::left_only(PanelMode::RECENT)
        );
        // Collapsed by the toggle (Ctrl+Shift+B) with the user's two sides: a view that is on a
        // side opens them as they were; any other view opens alone.
        let user = two(Some(PanelMode::BOOKMARKS), Some(PanelMode::FILES));
        let toggled = RailState {
            open: false,
            ..user
        };
        assert_eq!(click(toggled, Files), user);
        assert_eq!(click(toggled, Bookmarks), user);
        assert_eq!(
            click(toggled, Transfers).sides,
            Sides::left_only(PanelMode::alone(Transfers))
        );
        // The hidden view's own icon still brings it back where it was.
        assert_eq!(click(hidden, Transfers), only);
    }

    #[test]
    fn the_quick_commands_shortcut_remembers_the_saved_mode_not_a_transient_reveal() {
        // Saved: Bookmarks. A drop revealed Server for now, so the left shows Bookmarks + Server.
        let saved = Sides::left_only(PanelMode::BOOKMARKS);
        let (s, p) = quick_toggle(
            rs(PanelMode::BOOKMARKS_FILES, true),
            saved,
            QuickBack::Unknown,
        );
        assert_eq!(panel(s), rs(PanelMode::QUICK_COMMANDS, true));
        assert_eq!(
            p,
            QuickBack::Was(PanelMode::BOOKMARKS),
            "the mode to come back to is the saved one"
        );
        // While the drawer is up it is the saved layout; toggled off, the saved choice comes back.
        let up = Sides::left_only(PanelMode::QUICK_COMMANDS);
        let (s2, p2) = quick_toggle(s, up, p);
        assert_eq!(s2.sides, saved);
        assert_eq!(quick_saved_after_toggle_off(up, p2), saved);
        // The same on the right side, the left keeping what it shows.
        let saved = two(Some(PanelMode::FILES), Some(PanelMode::RECENT));
        let shown = two(
            Some(PanelMode::FILES),
            Some(PanelMode::pair(Recent, View::LocalFiles)),
        );
        let shown = RailState {
            last: saved.last.record(Sides {
                left: None,
                right: Some(PanelMode::QUICK_COMMANDS),
                bottom: None,
            }),
            ..shown
        };
        let (on, p) = quick_toggle(shown, saved.sides, QuickBack::Unknown);
        assert_eq!(p, QuickBack::Was(PanelMode::RECENT));
        // Shown: the drawer on the right, the left as it is; saved: the drawer in Recent's place.
        assert_eq!(on.sides.right, Some(PanelMode::QUICK_COMMANDS));
        let saved_on = quick_saved_after_toggle(shown, saved.sides, QuickBack::Unknown);
        assert_eq!(
            saved_on,
            Sides {
                left: Some(PanelMode::FILES),
                right: Some(PanelMode::QUICK_COMMANDS),
                bottom: None,
            }
        );
        assert_eq!(quick_saved_after_toggle(on, saved_on, p), saved.sides);
    }

    #[test]
    fn turning_the_drawer_on_never_saves_a_reveal_on_the_other_side() {
        let qc_right = LastSides::default().record(Sides {
            left: None,
            right: Some(PanelMode::QUICK_COMMANDS),
            bottom: None,
        });
        // Saved: Bookmarks on the left, nothing on the right; the drawer was last on the right.
        // A file drop revealed Server beside the bookmarks for now.
        let saved = Sides::left_only(PanelMode::BOOKMARKS);
        let shown = RailState {
            sides: Sides::left_only(PanelMode::BOOKMARKS_FILES),
            open: true,
            last: qc_right,
            floats: Floats::NONE,
        };
        let (on, p) = quick_toggle(shown, saved, QuickBack::Unknown);
        // On screen the reveal stays; saved is the user's layout with the drawer added.
        assert_eq!(
            on.sides,
            Sides {
                left: Some(PanelMode::BOOKMARKS_FILES),
                right: Some(PanelMode::QUICK_COMMANDS),
                bottom: None,
            }
        );
        let saved_on = quick_saved_after_toggle(shown, saved, QuickBack::Unknown);
        assert_eq!(
            saved_on,
            Sides {
                left: Some(PanelMode::BOOKMARKS),
                right: Some(PanelMode::QUICK_COMMANDS),
                bottom: None,
            }
        );
        // Off again: the saved layout is the one before, Server not in it.
        assert_eq!(quick_saved_after_toggle(on, saved_on, p), saved);
        // The mirror: the reveal on the right, the drawer on the left.
        let saved = Sides {
            left: Some(PanelMode::RECENT),
            right: Some(PanelMode::alone(Transfers)),
            bottom: None,
        };
        let shown = RailState {
            sides: Sides {
                left: Some(PanelMode::RECENT),
                right: Some(PanelMode::pair(Transfers, Files)),
                bottom: None,
            },
            open: true,
            last: LastSides::default(),
            floats: Floats::NONE,
        };
        let (on, p) = quick_toggle(shown, saved, QuickBack::Unknown);
        assert_eq!(on.sides.right, Some(PanelMode::pair(Transfers, Files)));
        let saved_on = quick_saved_after_toggle(shown, saved, QuickBack::Unknown);
        assert_eq!(
            saved_on,
            Sides {
                left: Some(PanelMode::QUICK_COMMANDS),
                right: Some(PanelMode::alone(Transfers)),
                bottom: None,
            }
        );
        assert_eq!(quick_saved_after_toggle(on, saved_on, p), saved);
    }

    #[test]
    fn reopening_collapsed_sides_with_the_drawer_never_saves_the_reveal() {
        // Saved: the drawer alone. A reveal put Server beside it, then the sides were
        // collapsed (Ctrl+Shift+B); the shortcut opens them as they were, the saved layout stays.
        let saved = Sides::left_only(PanelMode::QUICK_COMMANDS);
        let shown = rs(PanelMode::pair(Files, QuickCommands), false);
        let p = QuickBack::Was(PanelMode::RECENT);
        let (open, p2) = quick_toggle(shown, saved, p);
        assert!(open.open);
        assert_eq!(open.sides, shown.sides);
        assert_eq!(p2, p);
        assert_eq!(quick_saved_after_toggle(shown, saved, p), saved);
        // Collapsed with the drawer on no side: it opens alone (what the collapsed sides held
        // does not come back), and that is what is saved.
        let user = two(Some(PanelMode::BOOKMARKS), Some(PanelMode::FILES));
        let collapsed = RailState {
            open: false,
            ..user
        };
        let (on, _) = quick_toggle(collapsed, user.sides, QuickBack::Unknown);
        assert_eq!(on.sides, Sides::left_only(PanelMode::QUICK_COMMANDS));
        assert_eq!(
            quick_saved_after_toggle(collapsed, user.sides, QuickBack::Unknown),
            on.sides
        );
        // A reveal hid the saved drawer: shown again, the saved layout already has it.
        let hidden = rs(PanelMode::BOOKMARKS_FILES, true);
        assert_eq!(quick_saved_after_toggle(hidden, saved, p), saved);
    }

    #[test]
    fn a_reload_that_changes_the_saved_sides_forgets_what_the_drawer_replaced() {
        let a = Sides::left_only(PanelMode::BOOKMARKS);
        let b = Sides::left_only(PanelMode::QUICK_COMMANDS);
        let p = QuickBack::Was(PanelMode::RECENT);
        // The panel's own write read back: the same saved sides, the value stays.
        assert_eq!(p.after_load(a, a), p);
        // Another layout (an import, an edit of the settings file): it no longer applies.
        assert_eq!(p.after_load(a, b), QuickBack::Unknown);
        assert_eq!(QuickBack::Empty.after_load(b, a), QuickBack::Unknown);
    }

    #[test]
    fn the_quick_commands_shortcut_keeps_the_pick_made_before_the_drawer() {
        // Saved: Recent. The drawer goes up (the drawer alone is stored as the layout).
        let recent = Sides::left_only(PanelMode::RECENT);
        let (s, prev) = quick_toggle(rs(PanelMode::RECENT, true), recent, QuickBack::Unknown);
        assert_eq!(
            (s.sides.left, prev),
            (
                Some(PanelMode::QUICK_COMMANDS),
                QuickBack::Was(PanelMode::RECENT)
            )
        );
        let saved = Sides::left_only(PanelMode::QUICK_COMMANDS);
        // A transient reveal hides the drawer for now (Bookmarks shown, saved still the drawer).
        let shown = rs(PanelMode::BOOKMARKS, true);
        // Toggled on: the view it replaces is still the pick made before, not the stored drawer.
        let (s, prev) = quick_toggle(shown, saved, prev);
        assert_eq!(
            (s.sides.left, prev),
            (
                Some(PanelMode::QUICK_COMMANDS),
                QuickBack::Was(PanelMode::RECENT)
            )
        );
        // Toggled off: back to Recent, and that is what is saved.
        let (s, prev) = quick_toggle(s, saved, prev);
        assert_eq!(s.sides, recent);
        assert_eq!(quick_saved_after_toggle_off(saved, prev), recent);
    }

    #[test]
    fn toggling_the_drawer_off_saves_the_pick_before_it_not_a_transient_reveal() {
        let qc = QuickCommands;
        let prev = QuickBack::Was(PanelMode::RECENT);
        // The drawer alone was saved (Server may be revealed beside it): the pick before it.
        assert_eq!(
            quick_saved_after_toggle_off(Sides::left_only(PanelMode::QUICK_COMMANDS), prev),
            Sides::left_only(PanelMode::RECENT)
        );
        // A pair the user chose (Server + the drawer) keeps what is left of it.
        assert_eq!(
            quick_saved_after_toggle_off(Sides::left_only(PanelMode::pair(Files, qc)), prev),
            Sides::left_only(PanelMode::FILES)
        );
        // Drawer alone with a remembered mode that has the drawer too: the bookmark list.
        assert_eq!(
            quick_saved_after_toggle_off(
                Sides::left_only(PanelMode::QUICK_COMMANDS),
                QuickBack::Was(PanelMode::QUICK_COMMANDS)
            ),
            Sides::default()
        );
        // On the right, from a side that showed nothing: nothing again; the left stays.
        let right = Sides {
            left: Some(PanelMode::FILES),
            right: Some(PanelMode::QUICK_COMMANDS),
            bottom: None,
        };
        assert_eq!(
            quick_saved_after_toggle_off(right, QuickBack::Empty),
            Sides::left_only(PanelMode::FILES)
        );
        // Back to a view now on the other side: it is not put on both.
        assert_eq!(
            quick_saved_after_toggle_off(right, QuickBack::Was(PanelMode::FILES)),
            Sides::left_only(PanelMode::FILES)
        );
        // Nothing would be left: the saved layout stays (the sides collapse and keep it).
        let alone = Sides::left_only(PanelMode::QUICK_COMMANDS);
        assert_eq!(quick_saved_after_toggle_off(alone, QuickBack::Empty), alone);
        // Not saved with the drawer: unchanged.
        assert_eq!(
            quick_saved_after_toggle_off(Sides::default(), prev),
            Sides::default()
        );
    }

    #[test]
    fn the_quick_commands_shortcut_leaves_an_empty_side_empty() {
        // Files on the left, nothing on the right, the drawer last on the right.
        let s = two(Some(PanelMode::FILES), None);
        let s = RailState {
            last: s.last.record(Sides {
                left: None,
                right: Some(PanelMode::QUICK_COMMANDS),
                bottom: None,
            }),
            ..s
        };
        let (on, was) = qt(s, QuickBack::Unknown);
        assert_eq!(on.sides.right, Some(PanelMode::QUICK_COMMANDS));
        assert_eq!(was, QuickBack::Empty);
        let (off, _) = qt(on, was);
        assert!(off.open);
        assert_eq!(off.sides, s.sides);
        // Nothing remembered: the bookmark list, as before.
        let (off, _) = qt(on, QuickBack::Unknown);
        assert_eq!(off.sides.right, Some(PanelMode::BOOKMARKS));
    }

    #[test]
    fn a_grip_drag_in_a_squeezed_layout_follows_the_pointer_both_ways() {
        use crate::ui::split::{GRIP_WIDTH, MIN_CONTENT};
        // Widths remembered from a wider window: drawn smaller than remembered.
        let (start, end) = (metrics::RAIL_W, metrics::RAIL_W + 952.0);
        let (mut l, mut r) = (Some(260.0), Some(600.0));
        let drawn = fit_sides(end - start, l, r);
        assert!(drawn.0 < 260.0 && drawn.1 < 600.0);
        for want in [200.0, 190.0, 215.0, 200.0] {
            (l, r) = drag_side(Side::Left, start + want, start, end, l, r);
            let (dl, dr) = fit_sides(end - start, l, r);
            assert!(
                (dl - want).abs() < 0.5,
                "left drawn {dl}, pointer at {want}"
            );
            assert!(dl + dr + 2.0 * GRIP_WIDTH + MIN_CONTENT <= end - start + 1e-3);
        }
        // The right grip the same.
        for want in [300.0, 280.0, 320.0] {
            (l, r) = drag_side(Side::Right, end - want, start, end, l, r);
            let (_, dr) = fit_sides(end - start, l, r);
            assert!(
                (dr - want).abs() < 0.5,
                "right drawn {dr}, pointer at {want}"
            );
        }
        // A side not drawn stays not drawn.
        assert_eq!(
            drag_side(Side::Left, start + 250.0, start, end, Some(200.0), None).1,
            None
        );
    }

    #[test]
    fn a_stored_side_width_is_never_below_the_least_width() {
        assert_eq!(stored_side_width(300.0), Some(300.0));
        assert_eq!(stored_side_width(0.0), Some(MIN_SIDE_WIDTH));
        assert_eq!(stored_side_width(-50.0), Some(MIN_SIDE_WIDTH));
        assert_eq!(stored_side_width(f64::NAN), None);
        assert_eq!(stored_side_width(f64::INFINITY), None);
        // As written by a grip drag and read back from the settings value.
        let v = serde_json::json!(275.0_f32);
        assert_eq!(v.as_f64().and_then(stored_side_width), Some(275.0));
        assert_eq!(keys::RIGHT_WIDTH, "ui.right_width");
    }

    #[test]
    fn the_bookmark_shortcuts_bring_the_list_up_beside_what_its_side_shows() {
        use View::LocalFiles;
        // Shown already: nothing to do.
        assert_eq!(with_bookmarks(Sides::default(), Side::Right), None);
        // On its home side, beside the browser there (Server first).
        let s = Sides {
            left: Some(PanelMode::alone(Transfers)),
            right: Some(PanelMode::BOTH_BROWSERS),
            bottom: None,
        };
        assert_eq!(
            with_bookmarks(s, Side::Right),
            Some((Side::Right, PanelMode::BOOKMARKS_FILES))
        );
        assert_eq!(
            with_bookmarks(s, Side::Left),
            Some((Side::Left, PanelMode::BOOKMARKS))
        );
        let local = Sides {
            left: Some(PanelMode::LOCAL_FILES),
            right: None,
            bottom: None,
        };
        assert_eq!(
            with_bookmarks(local, Side::Left),
            Some((Side::Left, PanelMode::pair(Bookmarks, LocalFiles)))
        );
        // Recent shown: the list comes up on Recent's side, whatever the home.
        let recent = Sides {
            left: Some(PanelMode::FILES),
            right: Some(PanelMode::RECENT),
            bottom: None,
        };
        assert_eq!(
            with_bookmarks(recent, Side::Left),
            Some((Side::Right, PanelMode::pair(Bookmarks, Recent)))
        );
    }

    #[test]
    fn bookmarks_and_recent_never_sit_on_different_sides() {
        let s = two(Some(PanelMode::pair(Bookmarks, Recent)), None);
        // Recent docked right: the bookmark list (the same thing drawn) leaves the left.
        let r = place(s, Recent, Zone::Edge(Side::Right));
        assert_eq!(r.sides.right, Some(PanelMode::RECENT));
        assert_eq!(r.sides.left, None);
        // Bookmarks shown alone where they were last (left): Recent leaves the right.
        let b = click(r, Bookmarks);
        assert_eq!(b.sides.left, Some(PanelMode::BOOKMARKS));
        assert_eq!(b.sides.right, None);
        // Read from settings with them split: the right one gives way.
        let read = Sides {
            left: Some(PanelMode::BOOKMARKS),
            right: Some(PanelMode::pair(Recent, Transfers)),
            bottom: None,
        }
        .normalized();
        assert_eq!(read.right, Some(PanelMode::alone(Transfers)));
    }

    #[test]
    fn the_menu_offers_what_applies() {
        let files = rs(PanelMode::FILES, true);
        let docks = [
            Choice::Dock(Side::Left),
            Choice::Dock(Side::Right),
            Choice::Dock(Side::Bottom),
        ];
        assert_eq!(
            menu_choices(files, Recent),
            [&docks[..], &[Choice::StackWith(Files), Choice::OwnWindow]].concat()
        );
        // Alone on the left already: only the right side, its own window and Hide.
        assert_eq!(
            menu_choices(files, Files),
            vec![
                Choice::Dock(Side::Right),
                Choice::Dock(Side::Bottom),
                Choice::OwnWindow,
                Choice::Hide
            ]
        );
        let pair = rs(PanelMode::BOOKMARKS_FILES, true);
        // Files is below the bookmarks already: "Stack with Bookmarks" would change nothing.
        assert_eq!(
            menu_choices(pair, Files),
            [&docks[..], &[Choice::OwnWindow, Choice::Hide]].concat()
        );
        // The bookmarks can go below Files (a reorder).
        assert_eq!(
            menu_choices(pair, Bookmarks),
            [
                &docks[..],
                &[Choice::StackWith(Files), Choice::OwnWindow, Choice::Hide]
            ]
            .concat()
        );
        // Recent with Bookmarks draws the same as Bookmarks alone: not offered.
        assert_eq!(
            menu_choices(pair, Recent),
            [&docks[..], &[Choice::StackWith(Files), Choice::OwnWindow]].concat()
        );
        assert_eq!(
            menu_choices(rs(PanelMode::BOOKMARKS, true), Recent),
            [&docks[..], &[Choice::OwnWindow]].concat()
        );
        // Collapsed: nothing to stack with; hide has nothing to hide; "Dock left" opens.
        let c = rs(PanelMode::FILES, false);
        assert_eq!(
            menu_choices(c, Files),
            [&docks[..], &[Choice::OwnWindow]].concat()
        );
        // A view on the right offers to stack with the views of either side.
        let s = two(Some(PanelMode::BOOKMARKS), Some(PanelMode::FILES));
        assert_eq!(
            menu_choices(s, Transfers),
            [
                &docks[..],
                &[
                    Choice::StackWith(Bookmarks),
                    Choice::StackWith(Files),
                    Choice::OwnWindow
                ]
            ]
            .concat()
        );
        assert_eq!(
            choose(s, Transfers, Choice::StackWith(Files)).sides.right,
            Some(PanelMode::pair(Files, Transfers))
        );
        assert_eq!(
            menu_choices(s, Files),
            vec![
                Choice::Dock(Side::Left),
                Choice::Dock(Side::Bottom),
                Choice::StackWith(Bookmarks),
                Choice::OwnWindow,
                Choice::Hide
            ]
        );
    }

    #[test]
    fn the_quick_commands_shortcut_works_on_pairs_and_remembers_only_the_alone_case() {
        let qc = QuickCommands;
        let prev = QuickBack::Was(PanelMode::BOOKMARKS);
        // From another mode: the drawer alone, and that mode is remembered.
        let (s, p) = qt(rs(PanelMode::BOOKMARKS_FILES, true), prev);
        assert_eq!(
            (panel(s), p),
            (
                rs(PanelMode::QUICK_COMMANDS, true),
                QuickBack::Was(PanelMode::BOOKMARKS_FILES)
            )
        );
        // Alone: back to what it replaced.
        let (s2, _) = qt(s, p);
        assert_eq!(s2, rs(PanelMode::BOOKMARKS_FILES, true));
        // Alone with a remembered mode that has it too: the bookmark list.
        let (s3, _) = qt(
            rs(PanelMode::QUICK_COMMANDS, true),
            QuickBack::Was(PanelMode::QUICK_COMMANDS),
        );
        assert_eq!(s3.sides.left, Some(PanelMode::BOOKMARKS));
        // In a pair: only the drawer goes; the other view stays; the remembered mode is kept.
        let pair = rs(PanelMode::pair(Files, qc), true);
        let (s4, p4) = qt(pair, QuickBack::Was(PanelMode::RECENT));
        assert_eq!(
            (s4, p4),
            (
                rs(PanelMode::FILES, true),
                QuickBack::Was(PanelMode::RECENT)
            )
        );
        let pair2 = rs(PanelMode::pair(qc, Recent), true);
        assert_eq!(qt(pair2, prev).0, rs(PanelMode::RECENT, true));
        // Collapsed with the drawer in a pair: the panel opens as it was.
        let (s5, p5) = qt(rs(PanelMode::pair(Files, qc), false), prev);
        assert_eq!((s5, p5), (rs(PanelMode::pair(Files, qc), true), prev));
        // On the right: alone there, back to what the right showed; what is on the left now
        // stays there.
        let r = two(Some(PanelMode::BOOKMARKS), Some(PanelMode::FILES));
        let r = RailState {
            last: r.last.record(Sides {
                left: None,
                right: Some(PanelMode::QUICK_COMMANDS),
                bottom: None,
            }),
            ..r
        };
        let (on, was) = qt(r, QuickBack::Unknown);
        assert_eq!(on.sides.right, Some(PanelMode::QUICK_COMMANDS));
        assert_eq!(on.sides.left, Some(PanelMode::BOOKMARKS));
        assert_eq!(was, QuickBack::Was(PanelMode::FILES));
        let (off, _) = qt(on, QuickBack::Was(PanelMode::BOOKMARKS_FILES));
        assert_eq!(off.sides.right, Some(PanelMode::FILES));
        assert_eq!(off.sides.left, Some(PanelMode::BOOKMARKS));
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
        let mut i = input((1280.0, 720.0), PanelMode::pair(Files, Recent));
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
            panel(click(c, Files)),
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
            choose(files, Recent, Choice::StackWith(Files)),
            rs(PanelMode::pair(Files, Recent), true)
        );
        assert_eq!(
            panel(choose(files, Recent, Choice::Dock(Side::Left))),
            rs(PanelMode::RECENT, true)
        );
        // Dock right: alone there, the left side keeps its view.
        let right = choose(files, Recent, Choice::Dock(Side::Right));
        assert_eq!(right.sides.left, Some(PanelMode::FILES));
        assert_eq!(right.sides.right, Some(PanelMode::RECENT));
        // Reorder inside a pair.
        let pair = rs(PanelMode::BOOKMARKS_FILES, true);
        assert_eq!(choose(pair, Files, Choice::StackWith(Bookmarks)), pair);
        assert_eq!(
            choose(pair, Bookmarks, Choice::StackWith(Files)),
            rs(PanelMode::pair(Files, Bookmarks), true)
        );
        assert_eq!(
            panel(choose(pair, Files, Choice::Hide)),
            rs(PanelMode::BOOKMARKS, true)
        );
        assert_eq!(
            choose(files, Files, Choice::Hide),
            rs(PanelMode::FILES, false)
        );
        // "Stack with X" where X is not shown (the panel changed while the menu was open):
        // nothing.
        assert_eq!(choose(files, Recent, Choice::StackWith(Bookmarks)), files);
        // Hiding a view that is not shown changes nothing.
        assert_eq!(choose(files, Recent, Choice::Hide), files);
    }

    #[test]
    fn a_side_offers_the_quarters_and_middle_of_its_views_as_drop_zones() {
        use View::LocalFiles;
        assert!(side_zones(None, 0.5).is_empty());
        let one = side_zones(Some(PanelMode::FILES), 0.3);
        assert_eq!(
            one,
            vec![
                (Zone::Above(Files), 0.25),
                (Zone::Middle(Files), 0.5),
                (Zone::Below(Files), 0.25)
            ]
        );
        let two = side_zones(Some(PanelMode::BOOKMARKS_FILES), 0.4);
        let zs: Vec<Zone> = two.iter().map(|z| z.0).collect();
        assert_eq!(
            zs,
            vec![
                Zone::Above(Bookmarks),
                Zone::Middle(Bookmarks),
                Zone::Below(Bookmarks),
                Zone::Above(Files),
                Zone::Middle(Files),
                Zone::Below(Files)
            ]
        );
        let total: f32 = two.iter().map(|z| z.1).sum();
        assert!((total - 1.0).abs() < 1e-6);
        // Each view's quarter, half, quarter of its own share.
        let shares: Vec<f32> = two.iter().map(|z| z.1).collect();
        for (got, want) in shares.iter().zip([0.1, 0.2, 0.1, 0.15, 0.3, 0.15]) {
            assert!((got - want).abs() < 1e-6, "{shares:?}");
        }
        // Where a pointer lands: the upper quarter of the first view stacks above it, its middle
        // is the middle zone, past its share the second view's zones.
        assert_eq!(zone_at_share(&two, 0.05), Some(Zone::Above(Bookmarks)));
        assert_eq!(zone_at_share(&two, 0.2), Some(Zone::Middle(Bookmarks)));
        assert_eq!(zone_at_share(&two, 0.35), Some(Zone::Below(Bookmarks)));
        assert_eq!(zone_at_share(&two, 0.45), Some(Zone::Above(Files)));
        assert_eq!(zone_at_share(&two, 0.7), Some(Zone::Middle(Files)));
        assert_eq!(zone_at_share(&two, 0.95), Some(Zone::Below(Files)));
        // A tab that is not drawn offers no zones of its own (its place is the drawn one's).
        let tabs = PanelMode::FILES.with_tab(Files, LocalFiles);
        let zs: Vec<Zone> = side_zones(Some(tabs), 0.5).iter().map(|z| z.0).collect();
        assert_eq!(
            zs,
            vec![
                Zone::Above(LocalFiles),
                Zone::Middle(LocalFiles),
                Zone::Below(LocalFiles)
            ]
        );
        // A share that is not a number still adds up.
        let wild: f32 = side_zones(Some(PanelMode::BOOKMARKS_FILES), f32::NAN)
            .iter()
            .map(|z| z.1)
            .sum();
        assert!((wild - 1.0).abs() < 1e-6);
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
        let left = |x, window: f32, other| {
            side_width_at(Side::Left, x, metrics::RAIL_W, window, other, 180.0)
        };
        // The pointer on the edge of a 260 px panel: rail + 260.
        assert_eq!(left(metrics::RAIL_W + 260.0, 1200.0, 0.0), 260.0);
        // Never narrower than the minimum, never more than half of what is left of the window.
        assert_eq!(left(0.0, 1200.0, 0.0), 180.0);
        assert_eq!(left(5000.0, 1000.0, 0.0), (1000.0 - metrics::RAIL_W) * 0.5);
        // The content keeps its least width beside the rail and the panel.
        let w = left(900.0, 400.0, 0.0);
        assert!(w + metrics::RAIL_W + crate::ui::split::MIN_CONTENT <= 400.0 + 1e-3 || w <= 180.0);
        assert!(left(f32::NAN, 1200.0, 0.0) >= 0.0);
    }

    #[test]
    fn the_right_side_is_dragged_from_its_left_edge_and_both_leave_the_terminal_room() {
        use crate::ui::split::{GRIP_WIDTH, MIN_CONTENT};
        let (start, end) = (metrics::RAIL_W, 1400.0);
        // The pointer 300 px left of the window's right edge: 300 wide.
        assert_eq!(
            side_width_at(Side::Right, end - 300.0, start, end, 0.0, 180.0),
            300.0
        );
        // With a wide left side, the right one stops where the terminal keeps its least width.
        let left = 600.0;
        let r = side_width_at(Side::Right, start, start, end, left, 180.0);
        assert!(
            left + r + 2.0 * GRIP_WIDTH + MIN_CONTENT <= end - start + 1e-3,
            "{r}"
        );
        // And the left one the same with the right one open.
        let l = side_width_at(Side::Left, end, start, end, 500.0, 180.0);
        assert!(l + 500.0 + 2.0 * GRIP_WIDTH + MIN_CONTENT <= end - start + 1e-3);
    }

    #[test]
    fn two_remembered_widths_that_do_not_fit_together_give_way_in_proportion() {
        use crate::ui::split::{GRIP_WIDTH, MIN_CONTENT};
        // They fit: drawn as remembered.
        assert_eq!(fit_sides(1200.0, Some(260.0), Some(300.0)), (260.0, 300.0));
        assert_eq!(fit_sides(1200.0, Some(260.0), None), (260.0, 0.0));
        assert_eq!(fit_sides(1200.0, None, None), (0.0, 0.0));
        // A narrower window: both shrink by the same share, the terminal keeps its least width.
        let room = 800.0;
        let (l, r) = fit_sides(room, Some(400.0), Some(400.0));
        assert!((l - r).abs() < 1e-3);
        assert!((l + r + 2.0 * GRIP_WIDTH + MIN_CONTENT - room).abs() < 1e-3);
        let (l, r) = fit_sides(room, Some(600.0), Some(200.0));
        assert!((l / r - 3.0).abs() < 1e-3, "{l} {r}");
        // Nonsense in, nothing negative out.
        let (l, r) = fit_sides(f32::NAN, Some(f32::NAN), Some(-5.0));
        assert!(l >= 0.0 && r >= 0.0);
        let (l, r) = fit_sides(100.0, Some(300.0), Some(300.0));
        assert!(l >= 0.0 && r >= 0.0 && l + r <= 1e-3);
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
            let mut i = input((1280.0, 720.0), PanelMode::pair(other, Files));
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
            let back = read_back(&written(dk(sl(mode))));
            assert_eq!(back.sides, sl(mode));
            // The same views on the right, nothing on the left.
            let right = Sides {
                left: None,
                right: Some(mode),
                bottom: None,
            };
            assert_eq!(read_back(&written(dk(right))).sides, right);
        }
        // The old key is written too, as the nearest old value of the left side.
        let both = written(dk(sl(PanelMode::BOOKMARKS_FILES)));
        assert_eq!(both.get(keys::MODE).and_then(|v| v.as_str()), Some("both"));
        assert_eq!(PanelMode::pair(Recent, Files).as_str(), "files");
        assert_eq!(PanelMode::RECENT.as_str(), "bookmarks");
        // Nothing on the left: the old key is removed (so it cannot win over the empty list)
        // and the list is empty.
        let empty = dk(Sides {
            left: None,
            right: Some(PanelMode::FILES),
            bottom: None,
        });
        let values = empty.to_settings();
        assert!(values.iter().any(|(k, v)| *k == keys::MODE && v.is_none()));
        assert!(
            values
                .iter()
                .any(|(k, v)| *k == keys::VIEWS && v.as_ref().and_then(|v| v.as_str()) == Some(""))
        );
        // Every key is written or removed in the one save.
        let ks: Vec<&str> = values.iter().map(|(k, _)| *k).collect();
        for k in [
            keys::MODE,
            keys::VIEWS,
            keys::SPLIT,
            keys::RIGHT_VIEWS,
            keys::RIGHT_SPLIT,
            keys::FILES_SPLIT,
            keys::SBS_SPLIT,
            keys::ARRANGE,
        ] {
            assert!(ks.contains(&k), "{k}");
        }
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
                Docking::from_settings(|k| (k == keys::MODE).then(|| old.to_string()), |_| None);
            assert_eq!(st.sides, sl(want), "old value {old:?}");
        }
        // Neither key: the default.
        assert_eq!(
            Docking::from_settings(|_| None, |_| None).sides,
            sl(PanelMode::BOOKMARKS)
        );
    }

    #[test]
    fn the_new_list_wins_over_the_old_value_and_junk_in_it_is_skipped() {
        let read = |views: &str, old: Option<&str>| {
            Docking::from_settings(
                |k| match k {
                    k if k == keys::VIEWS => Some(views.to_string()),
                    k if k == keys::MODE => old.map(str::to_string),
                    _ => None,
                },
                |_| None,
            )
            .sides
            .left
            .unwrap_or(PanelMode::QUICK_COMMANDS)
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
        assert_eq!(read("nonsense", None), PanelMode::BOOKMARKS);
        assert_eq!(read("", Some("files")), PanelMode::FILES);
        assert_eq!(read("transfers", None), PanelMode::alone(Transfers));
        // The old key is written with it as the bookmark list: the list still wins.
        assert_eq!(
            PanelMode::from_stored(Some("transfers"), Some("bookmarks")),
            Some(PanelMode::alone(Transfers))
        );
        // An empty list and no old word: nothing on the left (written so when every view was
        // moved to the right).
        let left = |views: &str| {
            Docking::from_settings(|k| (k == keys::VIEWS).then(|| views.to_string()), |_| None)
                .sides
                .left
        };
        assert_eq!(left(""), None);
        assert_eq!(left("  "), None);
    }

    #[test]
    fn a_view_listed_on_both_sides_is_read_on_the_left() {
        let read = |left: &str, right: &str| {
            Docking::from_settings(
                |k| match k {
                    k if k == keys::VIEWS => Some(left.to_string()),
                    k if k == keys::RIGHT_VIEWS => Some(right.to_string()),
                    _ => None,
                },
                |_| None,
            )
            .sides
        };
        assert_eq!(
            read("files", "files,transfers"),
            Sides {
                left: Some(PanelMode::FILES),
                right: Some(PanelMode::alone(Transfers)),
                bottom: None,
            }
        );
        assert_eq!(
            read("files", "files"),
            Sides {
                left: Some(PanelMode::FILES),
                right: None,
                bottom: None,
            }
        );
        // Junk on the right is nothing there.
        assert_eq!(read("bookmarks", "zzz").right, None);
        // An old layout moved by the retired switch still leaves the right side consistent.
        let st = Docking::from_settings(
            |k| match k {
                k if k == keys::VIEWS => Some("files".to_string()),
                k if k == keys::SIDE => Some("both".to_string()),
                k if k == keys::RIGHT_VIEWS => Some("local_files,quick_commands".to_string()),
                _ => None,
            },
            |_| None,
        );
        assert_eq!(st.sides.left, Some(PanelMode::BOTH_BROWSERS));
        assert_eq!(st.sides.right, Some(PanelMode::QUICK_COMMANDS));
    }

    // ------------------------------------------------------------ a view in its own window

    /// Never both docked and in a window, whatever the state came from.
    fn one_place(s: RailState) {
        for v in View::RAIL {
            assert!(
                !(s.sides.holds(v) && s.floats.holds(v)),
                "{v:?} docked and in a window: {s:?}"
            );
        }
    }

    #[test]
    fn own_window_takes_the_view_off_its_side_and_remembers_the_side() {
        let s = two(
            Some(PanelMode::pair(Bookmarks, Files)),
            Some(PanelMode::alone(Transfers)),
        );
        let w = place(s, Files, Zone::OwnWindow);
        one_place(w);
        assert!(w.floats.holds(Files));
        assert_eq!(w.sides.left, Some(PanelMode::BOOKMARKS));
        assert_eq!(w.sides.right, s.sides.right);
        assert!(w.open);
        // The menu choice does the same as the drop.
        assert_eq!(choose(s, Files, Choice::OwnWindow), w);
        // Transfers was alone on the right: that side shows nothing now.
        let t = w.own_window(Transfers);
        one_place(t);
        assert_eq!(t.sides.right, None);
        assert!(t.open);
        // Again: unchanged.
        assert_eq!(t.own_window(Transfers), t);
        // Closed: hidden, and a click docks it where it was before the window.
        let closed = t.close_window(Transfers);
        assert!(!closed.floats.holds(Transfers));
        assert!(!closed.sides.shows(Transfers));
        let back = click(closed, Transfers);
        assert_eq!(back.sides.right, Some(PanelMode::alone(Transfers)));
        one_place(back);
    }

    #[test]
    fn the_last_docked_view_in_a_window_collapses_the_sides() {
        let s = rs(PanelMode::alone(Transfers), true);
        let w = s.own_window(Transfers);
        assert!(w.sides.is_empty());
        assert!(!w.open);
        // Another icon then opens that view alone, the window stays.
        let c = click(w, Files);
        assert_eq!(c.sides, Sides::left_only(PanelMode::FILES));
        assert!(c.open);
        assert!(c.floats.holds(Transfers));
    }

    #[test]
    fn a_click_or_a_shortcut_on_a_view_in_a_window_changes_nothing() {
        let w = two(Some(PanelMode::BOOKMARKS), None)
            .own_window(Transfers)
            .own_window(QuickCommands);
        assert_eq!(click(w, Transfers), w);
        assert_eq!(history_toggle(w), w);
        assert_eq!(
            quick_toggle(w, w.sides, QuickBack::Unknown),
            (w, QuickBack::Unknown)
        );
        assert_eq!(
            quick_saved_after_toggle(w, w.sides, QuickBack::Unknown),
            w.sides
        );
    }

    #[test]
    fn docking_a_view_in_a_window_closes_the_window() {
        let w = two(Some(PanelMode::BOOKMARKS), None).own_window(Files);
        for z in [
            Zone::Edge(Side::Right),
            Zone::Below(Bookmarks),
            Zone::Above(Bookmarks),
        ] {
            let d = place(w, Files, z);
            one_place(d);
            assert!(d.sides.shows(Files), "{z:?}");
            assert!(!d.floats.holds(Files), "{z:?}");
        }
        let d = choose(w, Files, Choice::Dock(Side::Left));
        assert_eq!(d.sides.left, Some(PanelMode::FILES));
        assert!(d.floats.is_empty());
        // Close window from the menu: hidden, nothing on the sides changes.
        let h = choose(w, Files, Choice::Hide);
        assert!(h.floats.is_empty());
        assert_eq!(h.sides, w.sides);
    }

    #[test]
    fn the_menu_offers_own_window_or_close_window() {
        let s = two(Some(PanelMode::BOOKMARKS), None);
        let m = menu_choices(s, Transfers);
        assert!(m.contains(&Choice::OwnWindow));
        assert!(!m.contains(&Choice::Hide));
        let w = s.own_window(Transfers);
        let m = menu_choices(w, Transfers);
        assert!(!m.contains(&Choice::OwnWindow));
        // Hide closes the window; both docks bring it back.
        assert!(m.contains(&Choice::Hide));
        assert!(m.contains(&Choice::Dock(Side::Left)));
        assert!(m.contains(&Choice::Dock(Side::Right)));
    }

    #[test]
    fn bookmarks_and_recent_are_one_window() {
        let s = two(Some(PanelMode::pair(Bookmarks, Recent)), None);
        let w = s.own_window(Recent);
        // The whole list went: one window, named after the view put there.
        assert!(w.sides.is_empty());
        assert!(w.floats.holds(Bookmarks) && w.floats.holds(Recent));
        assert_eq!(w.floats.views().collect::<Vec<_>>(), vec![Recent]);
        assert_eq!(w.floats.window_of(Bookmarks), Some(Recent));
        assert_eq!(w.own_window(Bookmarks), w);
        // Docking Bookmarks closes the list's window.
        let d = place(w, Bookmarks, Zone::Edge(Side::Left));
        one_place(d);
        assert!(d.floats.is_empty());
        // Closing it from either icon's menu closes the one window.
        assert!(choose(w, Bookmarks, Choice::Hide).floats.is_empty());
    }

    #[test]
    fn show_local_files_in_a_server_window_puts_this_computer_in_that_window() {
        let rs = |sides: Sides, floats: Floats| RailState {
            sides,
            open: !sides.is_empty(),
            last: LastSides::default(),
            floats,
        };
        // Server in its own window, Bookmarks docked: This computer takes the window.
        let s = rs(sl(PanelMode::BOOKMARKS), Floats::NONE.with(Files));
        let n = local_instead(s);
        assert_eq!(n.floats, Floats::NONE.with(View::LocalFiles));
        assert_eq!(n.sides, s.sides);
        assert!(n.open);
        // This computer was docked alone: it leaves its side for the window; the sides collapse.
        let s = rs(
            sl(PanelMode::alone(View::LocalFiles)),
            Floats::NONE.with(Files).with(Transfers),
        );
        let n = local_instead(s);
        assert_eq!(
            n.floats,
            Floats::NONE.with(View::LocalFiles).with(Transfers)
        );
        assert!(n.sides.is_empty());
        assert!(!n.open);
        // Docked: it takes the Server view's place on its side (as before).
        let s = rs(sl(PanelMode::BOOKMARKS_FILES), Floats::NONE);
        let n = local_instead(s);
        assert!(n.sides.shows(View::LocalFiles) && !n.sides.shows(Files));
        assert_eq!(n.sides.side_of(View::LocalFiles), Some(Side::Left));
        // Docked while This computer was in a window: that window closes (one place).
        let s = rs(sl(PanelMode::FILES), Floats::NONE.with(View::LocalFiles));
        let n = local_instead(s);
        assert!(n.sides.shows(View::LocalFiles) && n.floats.is_empty());
        // The Server view nowhere: nothing changes.
        let s = rs(sl(PanelMode::BOOKMARKS), Floats::NONE);
        assert_eq!(local_instead(s), s);
        assert!(rs(sl(PanelMode::BOOKMARKS), Floats::NONE.with(Files)).present(Files));
    }

    #[test]
    fn a_key_for_the_files_acts_on_a_browser_in_its_own_window_too() {
        let rs = RailState {
            sides: sl(PanelMode::BOOKMARKS),
            open: true,
            last: LastSides::default(),
            floats: Floats::NONE.with(Files),
        };
        // Only the Server view is anywhere (in its window): it is the one, whatever was last.
        let b = acting_browser(
            rs.present(View::LocalFiles),
            rs.present(Files),
            Which::Local,
        );
        assert_eq!(b, Which::Remote);
        assert_eq!(acting_browser(true, false, Which::Remote), Which::Local);
        assert_eq!(acting_browser(true, true, Which::Local), Which::Local);
        assert_eq!(acting_browser(false, false, Which::Remote), Which::Remote);
    }

    #[test]
    fn a_panel_reload_before_the_list_write_lands_keeps_the_view_just_docked() {
        // Server was in a window and was just docked: the panel write (Server on the left) landed
        // before the list write, so the disk still lists Server in a window. Read with the list in
        // memory (nothing in windows), Server stays on its side.
        let get = |k: &str| match k {
            k if k == keys::VIEWS => Some("bookmarks,files".to_string()),
            k if k == keys::VIEW_WINDOWS => Some("files".to_string()),
            _ => None,
        };
        let st = Docking::from_settings_using(get, |_| None, |_disk| Floats::NONE);
        assert_eq!(st.sides.left, Some(PanelMode::BOOKMARKS_FILES));
        assert!(st.floats.is_empty());
        // Read with the disk's list (nothing waiting to be written): in its window.
        let st = Docking::from_settings_using(get, |_| None, |disk| disk);
        assert_eq!(st.sides.left, Some(PanelMode::BOOKMARKS));
    }

    #[test]
    fn a_change_made_from_an_old_copy_keeps_the_windows_it_did_not_know() {
        // The app-wide list has Server and Transfers; a terminal window whose copy only had
        // Server closes Server: Transfers stays.
        let global = Floats::NONE.with(Files).with(Transfers);
        let stale = Floats::NONE.with(Files);
        assert_eq!(
            global.rebase(stale, Floats::NONE),
            Floats::NONE.with(Transfers)
        );
        // It adds Quick commands: the others stay.
        assert_eq!(
            global.rebase(stale, stale.with(QuickCommands)),
            global.with(QuickCommands)
        );
        // Recent put in a window while the list's window is already open: still one window.
        let list = Floats::NONE.with(Bookmarks);
        assert_eq!(list.rebase(Floats::NONE, Floats::NONE.with(Recent)), list);
        // No change: nothing changes.
        assert_eq!(global.rebase(stale, stale), global);
    }

    #[test]
    fn floats_stored_form_round_trips_and_bad_words_are_skipped() {
        let f = Floats::NONE.with(Files).with(Transfers);
        assert_eq!(f.to_list(), "files,transfers");
        assert_eq!(Floats::parse_list(&f.to_list()), f);
        assert_eq!(Floats::parse_list(""), Floats::NONE);
        assert_eq!(
            Floats::parse_list(" transfers , nonsense,,files"),
            Floats::NONE.with(Transfers).with(Files)
        );
        // Recent after Bookmarks is already in the list's window.
        assert_eq!(
            Floats::parse_list("bookmarks,recent").to_list(),
            "bookmarks"
        );
    }

    #[test]
    fn a_panel_save_never_writes_the_windows_list_nor_docks_a_floated_view() {
        // The list has one owner (the app-wide view-window state): a terminal window's panel
        // save, made from a copy that may lag behind, never writes it.
        let d = Docking {
            floats: Floats::NONE.with(Transfers).with(Files),
            ..dk(sl(PanelMode::BOOKMARKS))
        };
        let w = written(d);
        assert!(!w.contains_key(keys::VIEW_WINDOWS));
        assert_eq!(read_back(&w).sides, d.sides);
        // A copy that still has a floated view on a side saves it off the side.
        let both = Docking {
            floats: Floats::NONE.with(Files),
            ..dk(sl(PanelMode::BOOKMARKS_FILES))
        };
        let w = written(both);
        assert!(!w.contains_key(keys::VIEW_WINDOWS));
        assert_eq!(read_back(&w).sides, sl(PanelMode::BOOKMARKS));
        // Stored docked and in a window (a panel save that lagged behind the list, or an edited
        // file): the list, written on its own, wins; the view is in one place.
        let st = Docking::from_settings(
            |k| match k {
                k if k == keys::VIEWS => Some("bookmarks,files".to_string()),
                k if k == keys::VIEW_WINDOWS => Some("files,transfers,???".to_string()),
                _ => None,
            },
            |_| None,
        );
        assert_eq!(st.sides.left, Some(PanelMode::BOOKMARKS));
        assert_eq!(st.floats, Floats::NONE.with(Files).with(Transfers));
        // Missing: no windows.
        assert_eq!(read_back(&Default::default()).floats, Floats::NONE);
    }

    #[test]
    fn a_reload_never_keeps_a_reveal_of_a_view_another_window_floated() {
        // On screen: the saved Bookmarks with Server revealed for a drop. Another window then put
        // Server in its own window (same saved sides).
        let saved = sl(PanelMode::BOOKMARKS);
        let cur = dk(sl(PanelMode::BOOKMARKS_FILES));
        let stored = Docking {
            floats: Floats::NONE.with(Files),
            ..dk(saved)
        };
        let (s, chosen) = on_reload(Some((cur, saved)), stored, 5, 1, 0).unwrap();
        assert_eq!(s.sides, saved);
        assert_eq!(chosen, saved);
        assert!(s.floats.holds(Files));
    }

    #[test]
    fn the_server_reveal_leaves_a_server_window_alone() {
        let d = Docking {
            floats: Floats::NONE.with(Files),
            ..dk(sl(PanelMode::BOOKMARKS))
        };
        let (next, _, opened) = reveal_dock_files_state(d, Side::Left, false, false);
        assert_eq!(next, d);
        assert!(!opened);
    }

    // ------------------------------------------------------------ tabs

    /// Server and This computer as tabs of one place on the left, This computer drawn.
    fn browser_tabs() -> PanelMode {
        PanelMode::FILES.with_tab(Files, View::LocalFiles)
    }

    /// Every view in at most one place (one side, drawn or as a tab, or its own window), at most
    /// two places a side, a place's tabs one family, and Bookmarks and Recent never on different
    /// sides.
    fn whole(st: RailState) {
        for v in View::RAIL {
            // Left, right, bottom: in one of them at most.
            let on: Vec<Side> = Side::ALL
                .into_iter()
                .filter(|sd| st.sides.get(*sd).is_some_and(|m| m.holds(v)))
                .collect();
            assert!(on.len() <= 1, "{v:?} on {on:?}: {st:?}");
            assert!(
                !(st.sides.holds(v) && st.floats.holds(v)),
                "{v:?} docked and in a window: {st:?}"
            );
        }
        let (b, r) = (st.sides.side_of(Bookmarks), st.sides.side_of(Recent));
        assert!(b.is_none() || r.is_none() || b == r, "{st:?}");
        // Along the bottom two places always sit side by side (never stacked there).
        if let Some(m) = st.sides.bottom
            && let Some(b) = m.second()
            && !draws_as_one(m.first(), b)
        {
            assert_eq!(m.arrange(), Arrange::SideBySide, "{st:?}");
        }
        for m in Side::ALL.into_iter().filter_map(|sd| st.sides.get(sd)) {
            assert!(m.views().count() <= 2, "{m:?}");
            // No second place, no second set of members; each place's drawn view is one of
            // its members.
            assert_eq!(m.second().is_none(), m.tabs[1] == 0, "{m:?}");
            assert!(m.tabs[0] & m.first().bit() != 0, "{m:?}");
            assert!(m.second().is_none_or(|b| m.tabs[1] & b.bit() != 0), "{m:?}");
            assert_eq!(m.tabs[0] & m.tabs[1], 0, "a view in two places: {m:?}");
            // Side by side only ever with two places that are not the one bookmark list.
            if m.beside {
                let b = m.second().expect("side by side with one place");
                assert!(!draws_as_one(m.first(), b), "{m:?}");
                assert_eq!(m.arrange(), Arrange::SideBySide);
            } else {
                assert_eq!(m.arrange(), Arrange::Stacked);
            }
            for v in m.views() {
                let tabs = m.tabs(v);
                assert!(tabs.contains(&v), "{m:?}");
                assert!(tabs.iter().all(|t| t.family() == v.family()), "{m:?}");
            }
        }
    }

    #[test]
    fn views_share_a_place_as_tabs_only_within_their_family() {
        use View::LocalFiles;
        let files = [Files, LocalFiles, Transfers];
        let list = [Bookmarks, Recent];
        for a in View::RAIL {
            for b in View::RAIL {
                let same = (files.contains(&a) && files.contains(&b))
                    || (list.contains(&a) && list.contains(&b))
                    || (a == QuickCommands && b == QuickCommands);
                assert_eq!(middle_joins(a, b), same, "{a:?} on {b:?}");
                assert_eq!(a.family() == b.family(), same);
            }
        }
    }

    #[test]
    fn a_drop_on_the_middle_of_a_view_tabs_with_it_or_takes_its_place() {
        use View::LocalFiles;
        let s = two(Some(PanelMode::FILES), Some(PanelMode::BOOKMARKS));
        // The same family: a tab of that place, the active one.
        let t = place(s, LocalFiles, Zone::Middle(Files));
        let left = t.sides.left.expect("left");
        assert!(left.holds(Files) && left.holds(LocalFiles));
        assert!(left.shows(LocalFiles) && !left.shows(Files));
        assert_eq!(left.tabs(LocalFiles), vec![LocalFiles, Files]);
        assert_eq!(left.second(), None, "one place, not a stack");
        assert_eq!(t.sides.right, Some(PanelMode::BOOKMARKS));
        assert!(t.present(Files) && !t.is_shown(Files) && t.is_shown(LocalFiles));
        // Another family: in that place instead; what it held is hidden (on no side).
        let r = place(t, QuickCommands, Zone::Middle(LocalFiles));
        assert_eq!(r.sides.left, Some(PanelMode::QUICK_COMMANDS));
        assert!(!r.present(Files) && !r.present(LocalFiles));
        // A view from the other side joins as a tab and leaves that side.
        let s2 = two(Some(PanelMode::FILES), Some(PanelMode::alone(Transfers)));
        let t2 = place(s2, Transfers, Zone::Middle(Files));
        assert_eq!(t2.sides.right, None);
        assert_eq!(
            t2.sides.left.map(|m| m.tabs(Transfers)),
            Some(vec![Files, Transfers])
        );
        assert_eq!(t2.last.get(Transfers), Side::Left);
        // From the other place of the same side: it leaves that place.
        let s3 = rs(PanelMode::pair(Files, Transfers), true);
        let t3 = place(s3, Transfers, Zone::Middle(Files));
        assert_eq!(t3.sides.left.map(|m| m.second()), Some(None));
        assert_eq!(
            t3.sides.left.map(|m| m.tabs(Transfers)),
            Some(vec![Files, Transfers])
        );
        // A third tab joins and is active.
        let t4 = place(t, Transfers, Zone::Middle(LocalFiles));
        assert_eq!(
            t4.sides.left.map(|m| m.tabs(Transfers)),
            Some(vec![LocalFiles, Files, Transfers])
        );
        // On collapsed sides, or on a view that is gone, nothing changes.
        let closed = RailState { open: false, ..s };
        assert_eq!(place(closed, LocalFiles, Zone::Middle(Files)), closed);
        assert_eq!(place(s, LocalFiles, Zone::Middle(Recent)), s);
        for st in [t, r, t2, t3, t4] {
            whole(st);
        }
    }

    #[test]
    fn a_drop_on_the_middle_of_itself_or_of_its_own_place_makes_it_active() {
        use View::LocalFiles;
        let s = rs(browser_tabs(), true);
        let back = place(s, Files, Zone::Middle(LocalFiles));
        assert_eq!(back.sides.left, Some(browser_tabs().activate(Files)));
        assert!(back.is_shown(Files) && back.sides.holds(LocalFiles));
        assert_eq!(place(s, LocalFiles, Zone::Middle(LocalFiles)), s);
        let alone = rs(PanelMode::FILES, true);
        assert_eq!(place(alone, Files, Zone::Middle(Files)), alone);
    }

    #[test]
    fn the_quarters_of_a_view_stack_beside_its_place_and_keep_its_tabs() {
        use View::LocalFiles;
        let s = rs(browser_tabs(), true);
        let above = place(s, Bookmarks, Zone::Above(LocalFiles));
        let m = above.sides.left.expect("left");
        assert_eq!((m.first(), m.second()), (Bookmarks, Some(LocalFiles)));
        assert_eq!(m.tabs(LocalFiles), vec![LocalFiles, Files]);
        let below = place(s, QuickCommands, Zone::Below(LocalFiles));
        let m = below.sides.left.expect("left");
        assert_eq!((m.first(), m.second()), (LocalFiles, Some(QuickCommands)));
        assert_eq!(m.tabs(LocalFiles), vec![LocalFiles, Files]);
        // A tab let go on a quarter of its own place leaves it, stacked beside the rest.
        let out = place(s, LocalFiles, Zone::Below(LocalFiles));
        assert_eq!(out.sides.left, Some(PanelMode::pair(Files, LocalFiles)));
        let out = place(s, Files, Zone::Above(LocalFiles));
        assert_eq!(out.sides.left, Some(PanelMode::pair(Files, LocalFiles)));
        // A view alone in its place, on a quarter of itself: nothing changes (as before tabs).
        let alone = rs(PanelMode::FILES, true);
        assert_eq!(place(alone, Files, Zone::Above(Files)), alone);
        assert_eq!(place(alone, Files, Zone::Below(Files)), alone);
        // The edge strip adds beside the place, which keeps its tabs.
        let edge = place(s, Bookmarks, Zone::Edge(Side::Left));
        let m = edge.sides.left.expect("left");
        assert_eq!((m.first(), m.second()), (Bookmarks, Some(LocalFiles)));
        assert_eq!(m.tabs(LocalFiles), vec![LocalFiles, Files]);
        // A view already there (as a tab) on the edge: shown, nothing else moves.
        assert!(!edge_adds(s, Side::Left, Files));
        let e = place(s, Files, Zone::Edge(Side::Left));
        assert_eq!(e.sides.left, Some(browser_tabs().activate(Files)));
        for st in [above, below, out, edge, e] {
            whole(st);
        }
    }

    #[test]
    fn a_click_on_a_tab_icon_shows_it_and_on_the_active_one_hides_it() {
        use View::LocalFiles;
        let s = rs(browser_tabs(), true);
        // The icon of a tab that is not active: it becomes the active tab.
        let c = click(s, Files);
        assert_eq!(c.sides.left, Some(browser_tabs().activate(Files)));
        assert!(c.is_shown(Files) && !c.is_shown(LocalFiles) && c.present(LocalFiles));
        // The icon of the active tab: that view is hidden, the next one active; a place left
        // with one view draws no tab row.
        let h = click(s, LocalFiles);
        assert_eq!(h.sides.left, Some(PanelMode::FILES));
        assert!(h.open && !h.present(LocalFiles));
        assert!(PanelMode::FILES.tab_rows(Slot::Files).is_empty());
        // Collapsed sides: the icon of a tab opens them with it active.
        let closed = rs(browser_tabs(), false);
        let o = click(closed, Files);
        assert!(o.open);
        assert_eq!(o.sides.left, Some(browser_tabs().activate(Files)));
        let o = click(closed, LocalFiles);
        assert!(o.open && o.is_shown(LocalFiles));
        assert_eq!(o.sides.left, Some(browser_tabs()));
        // The tab row: a click selects, the x hides.
        assert_eq!(select_tab(s, Files), c);
        assert_eq!(select_tab(s, Bookmarks), s);
        let x = close_tab(s, Files);
        assert_eq!(x.sides.left, Some(PanelMode::LOCAL_FILES));
        assert!(!x.present(Files));
        // The menu: Hide is offered for a tab that is not active too.
        assert!(menu_choices(s, Files).contains(&Choice::Hide));
        // (The x also remembers a file view closed by the user for the Files icon; no menu offers
        // Hide for a file view.)
        assert_eq!(choose(s, Files, Choice::Hide).sides, x.sides);
        // The History shortcut on a History tab behind another: it comes forward; again, the
        // file views are hidden (all the side showed: it collapses and keeps them).
        let tt = rs(
            browser_tabs()
                .with_tab(LocalFiles, Transfers)
                .activate(Files),
            true,
        );
        let shown = history_toggle(tt);
        assert!(shown.is_shown(Transfers));
        let again = history_toggle(shown);
        assert!(!again.is_shown(Transfers) && !again.open);
        assert_eq!(again.sides, shown.sides);
        whole(c);
        whole(h);
        whole(x);
    }

    #[test]
    fn hiding_the_active_tab_makes_the_next_one_active() {
        use View::LocalFiles;
        let three = browser_tabs().with_tab(Files, Transfers).activate(Files);
        assert_eq!(three.tabs(Files), vec![LocalFiles, Files, Transfers]);
        // The tab to its right in tab order...
        let a = three.without(Files).expect("left");
        assert_eq!(a.first(), Transfers);
        assert_eq!(a.tabs(Transfers), vec![LocalFiles, Transfers]);
        // ...else the first.
        let b = a.without(Transfers).expect("left");
        assert_eq!(b, PanelMode::LOCAL_FILES);
        // A tab that is not active leaves; the active one stays.
        let c = three.without(LocalFiles).expect("left");
        assert_eq!(c.tabs(Files), vec![Files, Transfers]);
        assert_eq!(b.without(LocalFiles), None);
        // Through the rail: hide promotes, and the sides stay open.
        let s = rs(three, true);
        let h = s.hide(Files);
        assert!(h.open && h.is_shown(Transfers));
        // The only view on its sides: the sides collapse and keep it.
        let one = rs(PanelMode::FILES, true).hide(Files);
        assert!(!one.open && one.sides.holds(Files));
    }

    #[test]
    fn a_tab_goes_to_its_own_window_and_comes_back_as_a_tab() {
        use View::LocalFiles;
        let s = rs(browser_tabs(), true);
        // A tab that is not active: it leaves its place for its window.
        let w = place(s, Files, Zone::OwnWindow);
        assert!(w.floats.holds(Files));
        assert_eq!(w.sides.left, Some(PanelMode::LOCAL_FILES));
        one_place(w);
        // A click on its icon changes nothing (the window comes up).
        assert_eq!(click(w, Files), w);
        // Dropped back on the middle of This computer: a tab again, its window closed.
        let back = place(w, Files, Zone::Middle(LocalFiles));
        assert!(!back.floats.holds(Files));
        assert_eq!(back.sides.left, Some(browser_tabs().activate(Files)));
        // The active tab to its own window: the other tab is drawn.
        let w2 = s.own_window(LocalFiles);
        assert_eq!(w2.sides.left, Some(PanelMode::FILES));
        assert!(w2.open);
        // Its window closed: hidden, and a click docks it where it was last (alone there).
        let closed = w2.close_window(LocalFiles);
        assert!(!closed.present(LocalFiles));
        assert_eq!(closed.last.get(LocalFiles), Side::Left);
        for st in [w, back, w2, closed] {
            whole(st);
        }
    }

    #[test]
    fn bookmarks_and_recent_share_a_place_as_tabs() {
        let s = two(Some(PanelMode::BOOKMARKS), Some(PanelMode::FILES));
        let t = place(s, Recent, Zone::Middle(Bookmarks));
        let left = t.sides.left.expect("left");
        assert_eq!(left.tabs(Recent), vec![Bookmarks, Recent]);
        // The one list entity draws the active part only.
        assert_eq!(left.slots(), vec![Slot::Sidebar(SidebarPart::Recent)]);
        assert_eq!(
            left.activate(Bookmarks).slots(),
            vec![Slot::Sidebar(SidebarPart::Bookmarks)]
        );
        assert_eq!(
            left.tab_rows(Slot::Sidebar(SidebarPart::Recent)),
            vec![(Recent, vec![Bookmarks, Recent])]
        );
        // The bookmark shortcuts bring the list forward where it is.
        assert_eq!(
            with_bookmarks(t.sides, Side::Right),
            Some((Side::Left, left.activate(Bookmarks)))
        );
        // Recent dropped in place of a view on the other side: the list follows it there, as a
        // tab of the new place (never hidden by the move).
        let s2 = two(Some(PanelMode::FILES), Some(PanelMode::BOOKMARKS));
        let r = place(s2, Recent, Zone::Middle(Files));
        assert_eq!(
            r.sides.left,
            Some(
                PanelMode::alone(Recent)
                    .with_tab(Recent, Bookmarks)
                    .activate(Recent)
            )
        );
        assert_eq!(r.sides.right, None);
        assert!(r.present(Bookmarks) && r.is_shown(Recent));
        // The same from the other place of its own side.
        let s3 = rs(PanelMode::pair(Bookmarks, Files), true);
        let r3 = place(s3, Recent, Zone::Middle(Files));
        assert_eq!(
            r3.sides.left,
            Some(
                PanelMode::alone(Recent)
                    .with_tab(Recent, Bookmarks)
                    .activate(Recent)
            )
        );
        // The list's window takes both tabs.
        let w = t.own_window(Recent);
        assert!(w.floats.holds(Bookmarks) && w.floats.holds(Recent));
        assert_eq!(w.sides.left, None);
        for st in [t, r, w] {
            whole(st);
        }
    }

    #[test]
    fn browsers_as_tabs_draw_one_at_a_time() {
        use View::LocalFiles;
        let m = browser_tabs();
        // The files area shows the active browser only: never Both for tabs of one place.
        assert_eq!(m.browsers(), Some(Browsers::Local));
        assert_eq!(m.activate(Files).browsers(), Some(Browsers::Remote));
        assert_eq!(m.slots(), vec![Slot::Files]);
        assert_eq!(acting_side(m, Which::Remote), Which::Local);
        assert_eq!(Sides::left_only(m).browsers_side(), None);
        assert_eq!(
            m.tab_rows(Slot::Files),
            vec![(LocalFiles, vec![LocalFiles, Files])]
        );
        // Transfers active in that place: no browser is drawn.
        let t = m.with_tab(LocalFiles, Transfers);
        assert_eq!(t.browsers(), None);
        assert_eq!(t.slots(), vec![Slot::Transfers]);
        assert_eq!(t.tab_rows(Slot::Files), vec![]);
        assert_eq!(
            t.tab_rows(Slot::Transfers),
            vec![(Transfers, vec![LocalFiles, Files, Transfers])]
        );
        // The plan lays out one browser.
        let i = input((1200.0, 800.0), m);
        let p = plan(&i);
        assert!(p.local.is_shown() && !p.remote.is_shown(), "{p:?}");
        // A reveal of the Server view brings its tab forward, where it is.
        let d = Docking {
            sides: Sides::left_only(m),
            ..Docking::default()
        };
        let (r, _, _) = reveal_dock_files_state(d, Side::Right, true, false);
        assert_eq!(r.sides.left, Some(m.activate(Files)));
        assert_eq!(r.sides.right, None);
        // Arranging the two puts them in two places.
        let a = arrange_sides(Sides::left_only(m), Side::Left, Arrange::Stacked);
        assert_eq!(a.browsers_side(), Some(Side::Left));
    }

    #[test]
    fn tabs_are_saved_and_read_back_and_old_lists_read_as_before() {
        use View::LocalFiles;
        let m = PanelMode::pair(Files, Bookmarks).with_tab(Files, LocalFiles);
        assert_eq!(m.to_list(), "local_files+files,bookmarks");
        assert_eq!(PanelMode::parse_list(&m.to_list()), Some(m));
        let first_active = m.activate(Files);
        assert_eq!(first_active.to_list(), "local_files+files*,bookmarks");
        assert_eq!(
            PanelMode::parse_list(&first_active.to_list()),
            Some(first_active)
        );
        // Written in another order (as before This computer came first): the star still says
        // which is active, else the first word read.
        assert_eq!(
            PanelMode::parse_list("files+local_files*,bookmarks"),
            Some(m)
        );
        assert_eq!(
            PanelMode::parse_list("files+local_files,bookmarks"),
            Some(first_active)
        );
        // Old lists (no `+`) read exactly as before.
        assert_eq!(
            PanelMode::parse_list("bookmarks,files"),
            Some(PanelMode::BOOKMARKS_FILES)
        );
        assert_eq!(PanelMode::parse_list("files"), Some(PanelMode::FILES));
        assert_eq!(
            PanelMode::parse_list("files,files,recent,bookmarks"),
            Some(PanelMode::pair(Files, Recent))
        );
        assert_eq!(PanelMode::BOOKMARKS_FILES.to_list(), "bookmarks,files");
        // Unknown and repeated words are skipped; a view listed twice stays where read first.
        assert_eq!(
            PanelMode::parse_list(" files + nope + files + local_files* , files , bookmarks "),
            Some(m)
        );
        assert_eq!(
            PanelMode::parse_list("files+files*"),
            Some(PanelMode::FILES)
        );
        assert_eq!(PanelMode::parse_list("nope+*,+"), None);
        // A view of another family than its place's first is skipped there.
        assert_eq!(
            PanelMode::parse_list("files+bookmarks*,recent"),
            Some(PanelMode::pair(Files, Recent))
        );
        // Both sides through the settings, and a view on both sides stays left.
        // (A place of two families: `with_tab` does not check, the drop does; a hand-edited
        // settings file could still say so.)
        let d = Docking {
            sides: Sides {
                left: Some(m),
                right: Some(PanelMode::alone(Transfers).with_tab(Transfers, QuickCommands)),
                bottom: None,
            },
            ..Docking::default()
        };
        let back = read_back(&written(d));
        assert_eq!(back.sides.left, Some(m));
        // The right side's mixed place is read as its first family only.
        assert_eq!(back.sides.right, Some(PanelMode::alone(Transfers)));
        let ok = Docking {
            sides: Sides {
                left: Some(m),
                right: Some(PanelMode::alone(Transfers)),
                bottom: None,
            },
            ..Docking::default()
        };
        assert_eq!(read_back(&written(ok)).sides, ok.sides);
        let tabs_right = Docking {
            sides: Sides {
                left: Some(PanelMode::QUICK_COMMANDS),
                right: Some(PanelMode::BOOKMARKS.with_tab(Bookmarks, Recent)),
                bottom: None,
            },
            ..Docking::default()
        };
        assert_eq!(read_back(&written(tabs_right)).sides, tabs_right.sides);
        let both = Docking::from_settings(
            |k| match k {
                keys::VIEWS => Some("files+local_files".to_string()),
                keys::RIGHT_VIEWS => Some("local_files+transfers*".to_string()),
                _ => None,
            },
            |_| None,
        );
        assert_eq!(
            both.sides.left,
            Some(PanelMode::FILES.with_tab(Files, LocalFiles).activate(Files))
        );
        assert_eq!(both.sides.right, Some(PanelMode::alone(Transfers)));
    }

    /// The drop bands follow what is drawn when one browser of a shared files area is folded to
    /// the switch bar: the switch is under the toolbar, the shown browser's row under the switch,
    /// no divider; and with the Files view above a folded view, the Files place reaches the bar.
    #[test]
    fn a_folded_browser_puts_the_row_gap_under_the_switch_not_over_it() {
        use View::LocalFiles;
        let (row, bar, head) = (metrics::TAB_ROW, metrics::BAR, metrics::TOOLBAR);
        let full = 400.0;
        let gap_at = |spans: &[PlaceSpan]| -> Vec<(f32, f32)> {
            // (top, height) of each gap, from the bands.
            let mut top = 0.0;
            let mut out = Vec::new();
            for (z, h) in side_bands(spans) {
                if z.is_none() {
                    out.push((top, h));
                }
                top += h;
            }
            out
        };
        // This computer (a place with Transfers) above, Server folded below it.
        let spans = place_spans(
            LocalFiles,
            Some((Files, 0.0)),
            row,
            full,
            SpanLayout::FilesStacked {
                head,
                first: Part::Shown(200.0),
                second: Part::Bar,
            },
        );
        assert_eq!(gap_at(&spans), vec![(head + bar, row)]);
        assert_eq!(spans[0].height, full);
        // Server above folded, This computer (with Transfers) below: its row right under the
        // switch, no grip before it.
        let spans = place_spans(
            Files,
            Some((LocalFiles, row)),
            0.0,
            full,
            SpanLayout::FilesStacked {
                head,
                first: Part::Bar,
                second: Part::Shown(200.0),
            },
        );
        assert_eq!(gap_at(&spans), vec![(head + bar, row)]);
        assert_eq!(spans[1].height, full);
        // Both shown: the first row under the toolbar, the second after the first half and
        // the grip.
        let spans = place_spans(
            LocalFiles,
            Some((Files, row)),
            row,
            full,
            SpanLayout::FilesStacked {
                head,
                first: Part::Shown(150.0),
                second: Part::Shown(150.0),
            },
        );
        let first_h = head + row + 150.0;
        assert_eq!(
            gap_at(&spans),
            vec![(head, row), (first_h + metrics::GRIP, row)]
        );
        // The Files view (a place with tabs) above a view folded to a bar: the Files place ends
        // where the bar starts, whatever size the plan gave the Files view.
        let spans = place_spans(
            Files,
            Some((Bookmarks, 0.0)),
            row,
            full,
            SpanLayout::Slots {
                fixed: Part::Bar.size(),
                fixed_first: false,
                divider: false,
            },
        );
        assert_eq!(spans[0].height, full - bar);
        assert_eq!(spans[1].height, bar);
        assert_eq!(gap_at(&spans), vec![(0.0, row)]);
        // The other view first with its planned size: the second place (with a row) after the
        // grip.
        let spans = place_spans(
            Bookmarks,
            Some((Files, row)),
            0.0,
            full,
            SpanLayout::Slots {
                fixed: 120.0,
                fixed_first: true,
                divider: true,
            },
        );
        assert_eq!(spans[0].height, 120.0);
        assert_eq!(gap_at(&spans), vec![(120.0 + metrics::GRIP, row)]);
        // Never more than the side, never negative.
        for sp in [
            place_spans(Files, None, row, f32::NAN, SpanLayout::OneList),
            place_spans(
                Files,
                Some((Bookmarks, row)),
                row,
                10.0,
                SpanLayout::Slots {
                    fixed: 500.0,
                    fixed_first: false,
                    divider: true,
                },
            ),
        ] {
            let total: f32 = sp.iter().map(|s| s.height).sum();
            assert!(
                sp.iter().all(|s| s.height >= 0.0) && total <= 10.0 + 1e-3,
                "{sp:?}"
            );
        }
    }

    #[test]
    fn a_tab_let_go_on_its_own_row_lands_on_the_row_not_on_a_zone() {
        use View::LocalFiles;
        let one = side_bands(&[PlaceSpan {
            view: LocalFiles,
            height: 400.0,
            rows_at: 0.0,
            rows: metrics::TAB_ROW,
        }]);
        assert_eq!(
            one,
            vec![
                (None, 24.0),
                (Some(Zone::Above(LocalFiles)), 94.0),
                (Some(Zone::Middle(LocalFiles)), 188.0),
                (Some(Zone::Below(LocalFiles)), 94.0),
            ]
        );
        // A press, a 3 px jitter and a release on the tab: the row, which cancels.
        assert_eq!(band_at_share(&one, 12.0 / 400.0), Some(None));
        assert_eq!(band_at_share(&one, 15.0 / 400.0), Some(None));
        assert_eq!(
            band_at_share(&one, 30.0 / 400.0),
            Some(Some(Zone::Above(LocalFiles)))
        );
        // A row lower in its place (below a toolbar, or under a divider) cuts the zone it is in.
        let two = side_bands(&[
            PlaceSpan {
                view: Bookmarks,
                height: 200.0,
                rows_at: 0.0,
                rows: 0.0,
            },
            PlaceSpan {
                view: Files,
                height: 200.0,
                rows_at: metrics::GRIP,
                rows: metrics::TAB_ROW,
            },
        ]);
        let total: f32 = two.iter().map(|b| b.1).sum();
        assert!((total - 400.0).abs() < 1e-3);
        assert_eq!(
            two[3..],
            [
                (Some(Zone::Above(Files)), 6.0),
                (None, 24.0),
                (Some(Zone::Above(Files)), 38.0),
                (Some(Zone::Middle(Files)), 88.0),
                (Some(Zone::Below(Files)), 44.0),
            ]
        );
        assert_eq!(
            band_at_share(&two, (200.0 + 6.0 + 12.0) / 400.0),
            Some(None)
        );
        // Without rows the bands are the zones of `side_zones`.
        let plain = side_bands(&[PlaceSpan {
            view: Files,
            height: 100.0,
            rows_at: 0.0,
            rows: 0.0,
        }]);
        let zs: Vec<(Zone, f32)> = plain
            .iter()
            .map(|(z, h)| (z.expect("a zone"), h / 100.0))
            .collect();
        assert_eq!(zs, side_zones(Some(PanelMode::FILES), 1.0));
        // Nothing offered, or nonsense: no band.
        assert_eq!(band_at_share(&[], 0.5), None);
        assert!(
            side_bands(&[PlaceSpan {
                view: Files,
                height: f32::NAN,
                rows_at: f32::NAN,
                rows: f32::NAN,
            }])
            .iter()
            .all(|b| b.1 == 0.0)
        );
    }

    #[test]
    fn a_folded_place_draws_no_tab_row_and_gives_its_height_back() {
        use View::LocalFiles;
        let modes = [
            // Server above This computer with Transfers drawn: Transfers is the other half.
            PanelMode::pair(Files, LocalFiles).with_tab(LocalFiles, Transfers),
            // The bookmark list (Recent drawn) above Server.
            PanelMode::pair(Bookmarks, Files)
                .with_tab(Bookmarks, Recent)
                .activate(Recent),
            // Server and This computer as tabs, with the list.
            PanelMode::pair(Bookmarks, Files).with_tab(Files, LocalFiles),
        ];
        let mut folded_seen = 0;
        for mode in modes {
            let rows: Vec<View> = mode.views().filter(|v| mode.tabs(*v).len() > 1).collect();
            assert_eq!(rows.len(), 1, "{mode:?}");
            for h in (60..900).step_by(10) {
                let full = DockInput {
                    height: h as f32,
                    ..input((1200.0, 800.0), mode)
                };
                let (used, p, kept) = plan_with_tabs(&full);
                assert_eq!(p, plan(&used));
                for v in &kept {
                    assert!(
                        drawn_in(&p, mode, *v),
                        "{mode:?} {h}: a row over a folded {v:?}"
                    );
                }
                for v in rows.iter().filter(|v| !kept.contains(v)) {
                    assert!(!drawn_in(&p, mode, *v), "{mode:?} {h}: {v:?} drawn, no row");
                }
                let given = used.height == full.height - kept.len() as f32 * metrics::TAB_ROW;
                let all_off =
                    used.height == (full.height - rows.len() as f32 * metrics::TAB_ROW).max(0.0);
                assert!(given || all_off, "{mode:?} {h}: {}", used.height);
                if kept.len() < rows.len() {
                    folded_seen += 1;
                }
            }
        }
        assert!(folded_seen > 0, "a short side folds a place with tabs");
        // A tall side keeps every row.
        let m = modes[0];
        let (used, _, kept) = plan_with_tabs(&input((1200.0, 1000.0), m));
        assert_eq!(kept, vec![Transfers]);
        assert_eq!(
            used.height,
            input((1200.0, 1000.0), m).height - metrics::TAB_ROW
        );
        // Without a browser nothing folds: every row stays.
        let plain = PanelMode::pair(Bookmarks, QuickCommands).with_tab(Bookmarks, Recent);
        let (_, _, kept) = plan_with_tabs(&DockInput {
            height: 80.0,
            ..input((1200.0, 800.0), plain)
        });
        assert_eq!(kept, vec![Recent]);
    }

    #[test]
    fn arranging_the_browsers_keeps_the_other_tabs_of_their_place() {
        use View::LocalFiles;
        let three = browser_tabs()
            .with_tab(LocalFiles, Transfers)
            .activate(LocalFiles);
        let a = arrange_sides(Sides::left_only(three), Side::Right, Arrange::Stacked);
        assert_eq!(a.browsers_side(), Some(Side::Left));
        let m = a.left.expect("left");
        assert!(m.holds(Transfers), "{m:?}");
        assert_eq!(m.first(), LocalFiles);
        assert_eq!(m.tabs(Files), vec![Files, Transfers]);
        // Server's place keeps its tabs; This computer comes from the other side, above it.
        let s = Sides {
            left: Some(PanelMode::alone(Transfers).with_tab(Transfers, Files)),
            right: Some(PanelMode::LOCAL_FILES),
            bottom: None,
        };
        let a = arrange_sides(s, Side::Right, Arrange::Stacked);
        assert_eq!(a.right, None);
        let m = a.left.expect("left");
        assert_eq!(m.browsers(), Some(Browsers::Both { local_first: true }));
        assert_eq!(m.tabs(Files), vec![Files, Transfers]);
        // This computer's place, Server from nowhere: below it.
        let a = arrange_sides(
            Sides::left_only(PanelMode::LOCAL_FILES.with_tab(LocalFiles, Transfers)),
            Side::Right,
            Arrange::Stacked,
        );
        let m = a.left.expect("left");
        assert_eq!(m.browsers(), Some(Browsers::Both { local_first: true }));
        assert_eq!(m.tabs(LocalFiles), vec![LocalFiles, Transfers]);
        // Both on one side in places of their own, This computer's with a drawn Transfers tab:
        // both drawn, Transfers kept.
        let split = PanelMode::two(LocalFiles, Files)
            .with_tab(LocalFiles, Transfers)
            .activate(Transfers);
        assert!(
            split.holds(Transfers) && !split.shows(LocalFiles),
            "{split:?}"
        );
        let a = arrange_sides(Sides::left_only(split), Side::Right, Arrange::Stacked);
        let m = a.left.expect("left");
        assert_eq!(m.browsers(), Some(Browsers::Both { local_first: true }));
        assert!(m.holds(Transfers), "{m:?}");
        assert_eq!(m.tabs(LocalFiles), vec![LocalFiles, Transfers]);
        assert_eq!(a.right, None);
        whole(two(a.left, a.right));
        // Nothing of either: the pair where Server was last.
        let a = arrange_sides(
            Sides::left_only(PanelMode::BOOKMARKS),
            Side::Right,
            Arrange::Stacked,
        );
        assert_eq!(a.right, Some(PanelMode::BOTH_BROWSERS));
        whole(two(a.left, a.right));
    }

    #[test]
    fn the_quick_commands_shortcut_never_docks_a_view_that_went_to_its_window() {
        use View::LocalFiles;
        // The drawer replaced Server with This computer as tabs; Server then went to its window.
        let before = Some(browser_tabs());
        let s = rs(PanelMode::QUICK_COMMANDS, true).own_window(Files);
        let s = RailState {
            sides: Sides::left_only(PanelMode::QUICK_COMMANDS),
            open: true,
            ..s
        };
        let prev = QuickBack::of(before);
        let (next, _) = qt(s, prev);
        assert!(next.floats.holds(Files), "its window stays open");
        assert_eq!(next.sides.left, Some(PanelMode::LOCAL_FILES));
        one_place(next);
        assert_eq!(
            quick_saved_after_toggle(s, s.sides, prev).left,
            Some(PanelMode::LOCAL_FILES)
        );
        // Everything it replaced is in windows now: the drawer is hidden as by its icon.
        let s2 = RailState {
            floats: s.floats.with(LocalFiles),
            ..s
        };
        let (next, _) = qt(s2, prev);
        assert!(next.floats.holds(Files) && next.floats.holds(LocalFiles));
        assert!(!next.sides.holds(Files) && !next.sides.holds(LocalFiles));
        assert_eq!(
            QuickBack::of(before).off_windows(s2.floats),
            QuickBack::Empty
        );
    }

    #[test]
    fn every_view_is_in_one_place_over_tabs_whatever_is_dropped() {
        use View::LocalFiles;
        let zones = |s: RailState| {
            let mut z: Vec<Zone> = Side::ALL.into_iter().map(Zone::Edge).collect();
            z.push(Zone::OwnWindow);
            for v in s.sides.views() {
                z.push(Zone::Above(v));
                z.push(Zone::Middle(v));
                z.push(Zone::Below(v));
                z.push(Zone::Left(v));
                z.push(Zone::Right(v));
            }
            z
        };
        let sbs = |m: PanelMode| m.arranged(Arrange::SideBySide);
        let starts = [
            rs(browser_tabs(), true),
            two(
                Some(browser_tabs().with_tab(Files, Transfers)),
                Some(PanelMode::BOOKMARKS.with_tab(Bookmarks, Recent)),
            ),
            two(
                Some(PanelMode::BOOKMARKS),
                Some(sbs(PanelMode::pair(Files, QuickCommands))),
            ),
            rs(sbs(PanelMode::pair(LocalFiles, Files)), false),
            two(
                Some(sbs(PanelMode::BOOKMARKS.beside(Bookmarks, Transfers, false))),
                Some(PanelMode::LOCAL_FILES),
            ),
            // The bottom dock (step 5): a place there, alone or beside another.
            with_bottom(
                two(Some(PanelMode::BOOKMARKS), None),
                Some(sbs(PanelMode::pair(LocalFiles, Files))),
            ),
            with_bottom(
                two(None, Some(PanelMode::QUICK_COMMANDS)),
                Some(browser_tabs().with_tab(Files, Transfers)),
            ),
        ];
        let mut states: Vec<RailState> = starts.to_vec();
        for _ in 0..2 {
            let mut next = Vec::new();
            for st in &states {
                for v in View::RAIL {
                    for z in zones(*st) {
                        next.push(place(*st, v, z));
                    }
                    next.push(click(*st, v));
                    next.push(close_tab(*st, v));
                    for side in Side::ALL {
                        next.push(choose(*st, v, Choice::Dock(side)));
                    }
                }
                for z in zones(*st) {
                    next.push(files_place(*st, z));
                }
                next.push(files_click(*st));
            }
            next.sort_by_key(|s| format!("{s:?}"));
            next.dedup();
            states = next;
        }
        assert!(states.len() > 100, "{}", states.len());
        for st in states {
            whole(st);
            // Back through the settings: the same sides (the windows are their own list).
            let d = Docking {
                sides: st.sides,
                floats: st.floats,
                ..Docking::default()
            };
            let back = Docking::from_settings_using(
                |k| {
                    written(d)
                        .get(k)
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                },
                |_| None,
                |_| st.floats,
            );
            assert_eq!(back.sides, st.sides, "{st:?}");
        }
    }

    #[test]
    fn an_icon_let_go_from_the_floating_toolbar_lands_in_the_zone_drawn_there() {
        // The edge strips, inside the toolbar (the row from 38 to 1000 here).
        assert_eq!(edge_at(40.0, 38.0, 1000.0), Some(Side::Left));
        assert_eq!(
            edge_at(38.0 + EDGE_STRIP - 0.5, 38.0, 1000.0),
            Some(Side::Left)
        );
        assert_eq!(edge_at(500.0, 38.0, 1000.0), None);
        assert_eq!(edge_at(999.0, 38.0, 1000.0), Some(Side::Right));
        // On the toolbar or outside the row: no strip.
        assert_eq!(edge_at(10.0, 38.0, 1000.0), None);
        assert_eq!(edge_at(1000.0, 38.0, 1000.0), None);
        assert_eq!(edge_at(f32::NAN, 38.0, 1000.0), None);
        // The quarters and middles of the docked views, by their drawn shares.
        let zones = side_zones(Some(PanelMode::BOOKMARKS_FILES), 0.4);
        assert_eq!(
            zone_at_share(&zones, 0.05),
            Some(Zone::Above(View::Bookmarks))
        );
        assert_eq!(
            zone_at_share(&zones, 0.35),
            Some(Zone::Below(View::Bookmarks))
        );
        assert_eq!(
            zone_at_share(&zones, 0.2),
            Some(Zone::Middle(View::Bookmarks))
        );
        assert_eq!(zone_at_share(&zones, 0.5), Some(Zone::Above(View::Files)));
        assert_eq!(zone_at_share(&zones, 0.7), Some(Zone::Middle(View::Files)));
        assert_eq!(zone_at_share(&zones, 0.9), Some(Zone::Below(View::Files)));
        // Past the end (rounding): the last zone; a side that offers none: none.
        assert_eq!(zone_at_share(&zones, 1.0), Some(Zone::Below(View::Files)));
        assert_eq!(
            zone_at_share(&zones, f32::NAN),
            Some(Zone::Above(View::Bookmarks))
        );
        assert_eq!(zone_at_share(&[], 0.5), None);
    }

    // ------------------------------------------------ any two places side by side (step 4)

    fn sbs(m: PanelMode) -> PanelMode {
        m.arranged(Arrange::SideBySide)
    }

    /// The sides a change from `before` to `after` widens (and tells about): those that became
    /// two places side by side, or side by side with other places ([`sync_widths`]).
    fn newly_side_by_side(before: Sides, after: Sides) -> Vec<Side> {
        sync_widths(Widened::default(), Some(before), after, after, [0.0, 0.0]).announce
    }

    #[test]
    fn the_left_and_right_quarters_put_any_view_beside_any_other() {
        for o in View::RAIL {
            for v in View::RAIL.into_iter().filter(|v| *v != o) {
                // `o` alone on the right; `v` elsewhere (on the left, or nowhere).
                for left in [None, Some(PanelMode::alone(v))] {
                    let s = two(left, Some(PanelMode::alone(o)));
                    // Bookmarks and Recent come along with each other, so the left is left
                    // with nothing either way.
                    for (z, first, second) in [(Zone::Left(o), v, o), (Zone::Right(o), o, v)] {
                        let d = place(s, v, z);
                        whole(d);
                        let m = d.sides.right.expect("the right side");
                        assert_eq!(
                            (m.first(), m.second()),
                            (first, Some(second)),
                            "{v:?} {z:?}"
                        );
                        assert_eq!(
                            m.arrange(),
                            if draws_as_one(v, o) {
                                // One list: stacked (above for the left quarter).
                                Arrange::Stacked
                            } else {
                                Arrange::SideBySide
                            },
                            "{v:?} {z:?}"
                        );
                        assert_eq!(d.sides.left, None, "{v:?} left its side");
                        assert!(d.open);
                    }
                }
            }
        }
        // Two places stacked: the other place gives way (never a third).
        let s = two(Some(PanelMode::pair(Bookmarks, Files)), None);
        let d = place(s, QuickCommands, Zone::Left(Files));
        assert_eq!(
            d.sides.left,
            Some(sbs(PanelMode::pair(QuickCommands, Files)))
        );
        // The one dragged from a stacked pair beside the other: the same two, side by side.
        let d = place(s, Bookmarks, Zone::Right(Files));
        assert_eq!(d.sides.left, Some(sbs(PanelMode::pair(Files, Bookmarks))));
        // Side by side already: the one let go on the left of the other swaps them.
        let p = two(Some(sbs(PanelMode::pair(Bookmarks, Files))), None);
        assert_eq!(
            place(p, Files, Zone::Left(Bookmarks)).sides.left,
            Some(sbs(PanelMode::pair(Files, Bookmarks)))
        );
        // ... and on its own place, or on the side it is on already: nothing changes.
        assert_eq!(place(p, Files, Zone::Right(Bookmarks)).sides, p.sides);
        assert_eq!(place(p, Files, Zone::Left(Files)).sides, p.sides);
        // The lower quarter of one of a side-by-side pair: stacked below it, the other gives
        // way (two places at most).
        let d = place(p, Transfers, Zone::Below(Bookmarks));
        assert_eq!(
            d.sides.left,
            Some(PanelMode::pair(Bookmarks, Transfers)),
            "stacked"
        );
        let d = place(p, Transfers, Zone::Above(Files));
        assert_eq!(d.sides.left, Some(PanelMode::pair(Transfers, Files)));
        // A tab beside its own place: out of it, the place keeps its other tabs.
        let t = rs(browser_tabs(), true);
        let d = place(t, View::LocalFiles, Zone::Right(View::LocalFiles));
        assert_eq!(
            d.sides.left,
            Some(sbs(PanelMode::pair(Files, View::LocalFiles)))
        );
        // A view under a zone that is gone, or collapsed sides: nothing.
        let gone = place(p, Transfers, Zone::Left(QuickCommands));
        assert_eq!(gone, p);
        let shut = RailState { open: false, ..p };
        assert_eq!(place(shut, Transfers, Zone::Left(Files)), shut);
        // The two sides are widened where a drop made two places side by side.
        let d = place(s, QuickCommands, Zone::Left(Files));
        assert_eq!(newly_side_by_side(s.sides, d.sides), vec![Side::Left]);
        assert!(
            newly_side_by_side(p.sides, place(p, Files, Zone::Left(Bookmarks)).sides).is_empty()
        );
    }

    #[test]
    fn the_arrangement_follows_the_places_the_side_holds() {
        let p = sbs(PanelMode::pair(Bookmarks, Files));
        assert_eq!(p.arrange(), Arrange::SideBySide);
        // One place is never side by side, and Bookmarks with Recent is one list.
        assert_eq!(sbs(PanelMode::FILES).arrange(), Arrange::Stacked);
        assert_eq!(sbs(PanelMode::FILES), PanelMode::FILES);
        assert_eq!(
            sbs(PanelMode::pair(Bookmarks, Recent)).arrange(),
            Arrange::Stacked
        );
        // The same two places: still side by side (a tab joins, a tab is drawn, a place takes
        // another view).
        let tabbed = p.with_tab(Files, Transfers);
        assert_eq!(tabbed.arrange(), Arrange::SideBySide);
        assert_eq!(tabbed.activate(Files).arrange(), Arrange::SideBySide);
        assert_eq!(
            p.replacing_cell(Files, QuickCommands).arrange(),
            Arrange::SideBySide
        );
        assert_eq!(
            p.replacing(Files, View::LocalFiles).arrange(),
            Arrange::SideBySide
        );
        assert_eq!(
            tabbed.without(Transfers).map(PanelMode::arrange),
            Some(Arrange::SideBySide)
        );
        // One place left: stacked, whatever the view that left.
        assert_eq!(p.without(Files), Some(PanelMode::BOOKMARKS));
        assert_eq!(p.with_tab(Bookmarks, Recent).arrange(), Arrange::SideBySide);
        // Stacking (a quarter above or below) is stacked.
        assert_eq!(
            p.beside(Files, Transfers, false).arrange(),
            Arrange::Stacked
        );
        // The pair breaks: by hiding, a click, its tab's x, its own window, a move to the other
        // side, or a view that takes the other's place from the middle.
        let s = two(Some(p), None);
        for d in [
            s.hide(Files),
            click(s, Bookmarks),
            close_tab(s, Files),
            s.own_window(Files),
            place(s, Files, Zone::Edge(Side::Right)),
            place(s, Bookmarks, Zone::Middle(Files)),
            choose(s, Files, Choice::Dock(Side::Right)),
        ] {
            whole(d);
            for m in Side::BOTH.into_iter().filter_map(|sd| d.sides.get(sd)) {
                if m.second().is_none() {
                    assert_eq!(m.arrange(), Arrange::Stacked, "{d:?}");
                }
            }
            assert_eq!(
                d.sides.left.map(PanelMode::arrange).unwrap_or_default(),
                Arrange::Stacked,
                "{d:?}"
            );
        }
        // A view moved to the other side is never left pointed at: the side keeps the view it
        // still has, stacked.
        let moved = Sides {
            left: Some(p),
            right: None,
            bottom: None,
        }
        .put(Side::Right, PanelMode::FILES);
        assert_eq!(moved.left, Some(PanelMode::BOOKMARKS));
        // A drop on the middle of the other view of the same family keeps the two places.
        let fp = two(Some(sbs(PanelMode::pair(Transfers, Bookmarks))), None);
        let d = place(fp, Files, Zone::Middle(Transfers));
        assert_eq!(
            d.sides.left.map(PanelMode::arrange),
            Some(Arrange::SideBySide)
        );
        // The Server reveal and the bookmark shortcuts stack (they add a place).
        let reveal = reveal_dock_files_state(
            Docking {
                sides: Sides::left_only(sbs(PanelMode::pair(QuickCommands, Transfers))),
                ..Docking::default()
            },
            Side::Left,
            true,
            false,
        )
        .0;
        assert_eq!(
            reveal.sides.left.map(PanelMode::arrange),
            Some(Arrange::Stacked)
        );
    }

    #[test]
    fn side_by_side_needs_room_and_each_place_gets_the_whole_height() {
        let mut i = input((1333.0, 853.0), sbs(PanelMode::BOOKMARKS_FILES));
        // 260 px: too narrow for two lists; stacked, and said so on the files area's line.
        let p = plan(&i);
        assert_eq!(p.columns, None);
        assert!(p.side_by_side_refused && !p.side_by_side);
        assert!(p.bookmarks.size() + p.files.size() <= i.height + 0.01);
        // Wide enough: a column each, each the whole height.
        i.width = side_by_side_width();
        let p = plan(&i);
        let (a, b) = p.columns.expect("side by side");
        assert!((a - b).abs() < 0.01 && a >= metrics::MIN_LIST_W);
        assert_eq!(p.bookmarks, Part::Shown(i.height));
        assert_eq!(p.files, Part::Shown(i.height));
        assert!(p.remote.is_shown() && !p.side_by_side && !p.side_by_side_refused);
        // The side's own divider moves the split.
        i.state.beside_split = 0.7;
        let (a, b) = plan(&i).columns.expect("side by side");
        assert!(a > b);
        // Two views that are not browsers: the same.
        i.state.mode = sbs(PanelMode::pair(QuickCommands, Transfers));
        assert!(plan(&i).columns.is_some());
        // The browser pair keeps its own one files area (no columns of places).
        i.state.mode = sbs(PanelMode::BOTH_BROWSERS);
        let p = plan(&i);
        assert!(p.side_by_side && p.columns.is_none());
        // Tab rows side by side take one row's height off, not two.
        let tabs = sbs(PanelMode::BOOKMARKS
            .with_tab(Bookmarks, Recent)
            .beside(Bookmarks, Files, false))
        .with_tab(Files, Transfers);
        assert_eq!(tabs.arrange(), Arrange::SideBySide);
        i.state.mode = tabs;
        let (inp, p, kept) = plan_with_tabs(&i);
        assert_eq!(kept.len(), 2);
        assert!((inp.height - (i.height - metrics::TAB_ROW)).abs() < 0.01);
        assert!(p.columns.is_some());
        let row = i.height - metrics::TAB_ROW;
        assert_eq!(p.column_heights, Some((row, row)));
    }

    /// Review finding 10: side by side, each column loses only its own tab row; a column
    /// without one keeps the whole height (the plan's halves and the files area included).
    #[test]
    fn side_by_side_each_column_takes_off_only_its_own_tab_row() {
        let mut i = input((1333.0, 853.0), PanelMode::BOOKMARKS);
        i.width = side_by_side_width();
        let full = i.height;
        let row = full - metrics::TAB_ROW;
        // Tabs over the bookmark list (the first column) only: the Files view keeps it all.
        i.state.mode = sbs(PanelMode::BOOKMARKS
            .with_tab(Bookmarks, Recent)
            .beside(Bookmarks, Files, false));
        let (inp, p, kept) = plan_with_tabs(&i);
        assert_eq!(kept, vec![Recent]);
        assert_eq!(p.column_heights, Some((row, full)));
        assert_eq!(p.bookmarks, Part::Shown(row));
        assert_eq!(p.files, Part::Shown(full));
        assert!(
            (inp.height - full).abs() < 0.01,
            "the files area is laid out whole"
        );
        // Tabs over the Files view (the second column) only: the list keeps it all.
        i.state.mode = sbs(PanelMode::BOOKMARKS.beside(Bookmarks, Files, false))
            .with_tab(Files, Transfers)
            .activate(Files);
        let (inp, p, _) = plan_with_tabs(&i);
        assert_eq!(p.column_heights, Some((full, row)));
        assert_eq!(p.bookmarks, Part::Shown(full));
        assert_eq!(p.files, Part::Shown(row));
        assert!((inp.height - row).abs() < 0.01);
        // The Files view first, no tabs: both columns whole.
        i.state.mode = sbs(PanelMode::FILES.beside(Files, QuickCommands, false));
        assert_eq!(i.state.mode.slots().first(), Some(&Slot::Files));
        let (_, p, _) = plan_with_tabs(&i);
        assert_eq!(p.column_heights, Some((full, full)));
        // Stacked: every row comes off the one height, as before.
        i.state.mode = PanelMode::BOOKMARKS
            .with_tab(Bookmarks, Recent)
            .beside(Bookmarks, Files, false);
        let (inp, p, _) = plan_with_tabs(&i);
        assert_eq!(p.column_heights, None);
        assert!((inp.height - row).abs() < 0.01);
    }

    /// Side by side with another place, a file list's column keeps its transfer strip under
    /// it: the strips change neither column's height, and the list keeps its four rows above
    /// its strip in its own column.
    #[test]
    fn a_file_list_beside_another_place_keeps_its_strip_in_its_column() {
        use View::{Bookmarks, Files, LocalFiles};
        let mut i = input((1333.0, 853.0), PanelMode::BOOKMARKS);
        i.width = side_by_side_width();
        let full = i.height;
        for mode in [
            sbs(PanelMode::BOOKMARKS.beside(Bookmarks, LocalFiles, false)),
            sbs(PanelMode::BOOKMARKS.beside(Bookmarks, Files, false)),
            sbs(PanelMode::pair(Bookmarks, LocalFiles).with_tab(LocalFiles, Files)),
        ] {
            i.state.mode = mode;
            i.local_extra = 0.0;
            i.remote_extra = 0.0;
            let (_, bare, _) = plan_with_tabs(&i);
            assert!(bare.columns.is_some(), "{mode:?}");
            i.local_extra = 120.0;
            i.remote_extra = 60.0;
            let (_, p, _) = plan_with_tabs(&i);
            assert_eq!(p.columns, bare.columns, "{mode:?}");
            assert_eq!(p.column_heights, bare.column_heights, "{mode:?}");
            assert!(
                p.column_heights
                    .is_some_and(|(a, b)| a <= full && b <= full)
            );
            if let Part::Shown(h) = p.local {
                assert!(metrics::rows_in(h - 120.0) >= 4, "local {mode:?}");
            }
            if let Part::Shown(h) = p.remote {
                assert!(metrics::rows_in(h - 60.0) >= 4, "remote {mode:?}");
            }
            assert!(p.local.is_shown() || p.remote.is_shown(), "{mode:?}");
        }
    }

    #[test]
    fn the_zones_of_places_side_by_side_are_columns_with_quarters_beside() {
        // Two places side by side, Server's with a tab row at its top.
        let spans = place_spans(
            Bookmarks,
            Some((Files, metrics::TAB_ROW)),
            0.0,
            400.0,
            SpanLayout::Columns { rows_at: 0.0 },
        );
        assert!(spans.iter().all(|s| s.height == 400.0));
        let cols = band_columns(&spans, Some((180.0, 180.0)));
        assert_eq!(cols.len(), 2);
        let at = |fx, fy| zone_in_columns(&cols, fx, fy);
        // The first column, its left and right quarters and its middle.
        assert_eq!(at(0.05, 0.5), Some(Some(Zone::Left(Bookmarks))));
        assert_eq!(at(0.45, 0.5), Some(Some(Zone::Right(Bookmarks))));
        assert_eq!(at(0.25, 0.5), Some(Some(Zone::Middle(Bookmarks))));
        assert_eq!(at(0.25, 0.1), Some(Some(Zone::Above(Bookmarks))));
        assert_eq!(at(0.25, 0.9), Some(Some(Zone::Below(Bookmarks))));
        // The second, under its tab row: nothing; below it the zones of Server.
        assert_eq!(at(0.75, 10.0 / 400.0), Some(None));
        assert_eq!(at(0.55, 0.5), Some(Some(Zone::Left(Files))));
        assert_eq!(at(0.99, 0.5), Some(Some(Zone::Right(Files))));
        assert_eq!(at(0.75, 0.5), Some(Some(Zone::Middle(Files))));
        // Wild input: a zone, never a panic; nothing: none.
        assert!(at(f32::NAN, f32::NAN).is_some());
        assert_eq!(zone_in_columns(&[], 0.5, 0.5), None);
        // The strips as drawn: one band per place at each side, the tab row a gap in all three.
        let [l, m, r] = column_strips(&cols[1].1);
        assert_eq!(
            l,
            vec![(None, metrics::TAB_ROW), (Some(Zone::Left(Files)), 376.0)]
        );
        assert_eq!(r[1].0, Some(Zone::Right(Files)));
        assert_eq!(m.len(), 4);
        // Stacked places: one column, each place with its own beside bands.
        let stacked = band_columns(
            &place_spans(
                Bookmarks,
                Some((Files, 0.0)),
                0.0,
                400.0,
                SpanLayout::Slots {
                    fixed: 200.0,
                    fixed_first: true,
                    divider: false,
                },
            ),
            None,
        );
        assert_eq!(stacked.len(), 1);
        let [l, _, _] = column_strips(&stacked[0].1);
        assert_eq!(
            l,
            vec![
                (Some(Zone::Left(Bookmarks)), 200.0),
                (Some(Zone::Left(Files)), 200.0)
            ]
        );
        assert_eq!(
            zone_in_columns(&stacked, 0.9, 0.75),
            Some(Some(Zone::Right(Files)))
        );
        // Before a side is drawn: an even split in the arrangement it has.
        assert_eq!(even_columns(Some(sbs(PanelMode::BOOKMARKS_FILES))).len(), 2);
        assert_eq!(even_columns(Some(PanelMode::BOOKMARKS_FILES)).len(), 1);
        assert!(even_columns(None).is_empty());
    }

    fn right_pair_beside_bookmarks() -> RailState {
        let pair = PanelMode::pair(Files, View::LocalFiles).arranged(Arrange::SideBySide);
        two(Some(PanelMode::BOOKMARKS), Some(pair))
    }

    fn memory_of(last: LastSides, saved: Sides) -> String {
        PanelMemory {
            last,
            widened: Widened::default(),
            quick: QuickBack::default(),
        }
        .to_setting(saved)
    }

    #[test]
    fn files_back_survives_settings_round_trip() {
        let shown = right_pair_beside_bookmarks();
        let hidden = files_click(shown);
        assert!(!files_docked(hidden), "hidden: {hidden:?}");
        // Through the stored word into a fresh LastSides (a restart, or a new window).
        let word = memory_of(hidden.last, hidden.sides);
        let fresh = PanelMemory::parse(&word, hidden.sides).expect("its own word reads back");
        assert_eq!(fresh.last, hidden.last);
        let back = files_click(RailState {
            last: fresh.last,
            ..hidden
        });
        assert_eq!(back.sides, shown.sides, "the pair returns as it was");
        assert_eq!(back.sides.side_of(Bookmarks), Some(Side::Left));
        assert_eq!(
            back.sides.get(Side::Right).map(PanelMode::arrange),
            Some(Arrange::SideBySide)
        );
        // Closed views are remembered too.
        let closed = View::FILES.into_iter().fold(hidden, close_tab);
        let kept = PanelMemory::parse(&memory_of(closed.last, closed.sides), closed.sides).unwrap();
        assert_eq!(kept.last, closed.last);
    }

    #[test]
    fn a_widened_width_survives_settings_round_trip() {
        let (w, _) = Widened::default().widen(Side::Right, 260.0);
        let (w, _) = w.widen(Side::Left, 300.0);
        let m = PanelMemory {
            last: LastSides::default(),
            widened: w,
            quick: QuickBack::default(),
        };
        let saved = Sides::default();
        let got = PanelMemory::parse(&m.to_setting(saved), saved).expect("reads back");
        assert_eq!(got.widened, w);
        // After a restart the pair breaks: the width before comes back.
        let need = side_by_side_width();
        let (_, back) = got
            .widened
            .after(Sides::left_only(PanelMode::BOOKMARKS), [need, need]);
        assert_eq!(back, [Some(300.0), Some(260.0)]);
    }

    fn memory_with_quick(quick: QuickBack) -> PanelMemory {
        PanelMemory {
            quick,
            ..PanelMemory::default()
        }
    }

    #[test]
    fn quick_back_survives_settings_round_trip() {
        let saved = Sides::left_only(PanelMode::QUICK_COMMANDS);
        for quick in [
            QuickBack::Empty,
            QuickBack::Was(PanelMode::RECENT),
            QuickBack::Was(PanelMode::BOOKMARKS_FILES),
        ] {
            let m = memory_with_quick(quick);
            let got = PanelMemory::parse(&m.to_setting(saved), saved).expect("reads back");
            assert_eq!(got.quick, quick, "{}", m.to_setting(saved));
        }
        // Not known: nothing is written, and a word without it (written before) reads as unknown.
        let word = memory_with_quick(QuickBack::Unknown).to_setting(saved);
        assert!(!word.contains(";q="), "{word}");
        let got = PanelMemory::parse(&word, saved).expect("reads");
        assert_eq!(got.quick, QuickBack::Unknown);
        // A value this version does not know reads as unknown; the rest of the word is kept.
        let bad = format!("{word};q=zz!");
        let got = PanelMemory::parse(&bad, saved).expect("the rest of the word reads");
        assert_eq!(got.quick, QuickBack::Unknown);
    }

    #[test]
    fn quick_back_is_app_wide_a_change_in_one_window_reaches_the_others() {
        let base = AppPanel::default();
        let mine = AppPanel {
            memory: memory_with_quick(QuickBack::Was(PanelMode::RECENT)),
            ..base
        };
        // Another window holds the value; this one changed only the way back.
        let held = AppPanel::default().rebase(base, mine);
        assert_eq!(held.memory.quick, QuickBack::Was(PanelMode::RECENT));
        // A window that did not touch it never puts back an older one.
        let other = AppPanel {
            layout: Docking {
                split: 0.4,
                ..base.layout
            },
            ..base
        };
        let both = held.rebase(base, other);
        assert_eq!(both.memory.quick, QuickBack::Was(PanelMode::RECENT));
        assert_eq!(both.layout.split, 0.4);
    }

    #[test]
    fn a_reopen_of_the_saved_layout_writes_nothing_new() {
        // Nothing the user chose changed: no save, whatever the derived way back is.
        assert!(!show_sides_saves(true, false, false));
        assert!(show_sides_saves(true, true, false));
        assert!(show_sides_saves(true, false, true));
        assert!(!show_sides_saves(false, true, true));
    }

    #[test]
    fn the_way_back_comes_from_the_saved_layout_not_a_view_shown_for_now() {
        let saved = Sides::left_only(PanelMode::RECENT);
        assert_eq!(
            QuickBack::hidden_from(saved, Side::Left),
            QuickBack::Was(PanelMode::RECENT)
        );
        assert_eq!(QuickBack::hidden_from(saved, Side::Right), QuickBack::Empty);
    }

    #[test]
    fn quick_back_is_forgotten_for_another_layout_and_kept_for_the_same() {
        let a = Sides::left_only(PanelMode::QUICK_COMMANDS);
        let b = Sides::left_only(PanelMode::BOOKMARKS);
        let held = AppPanel::new(
            Docking {
                sides: a,
                ..Docking::default()
            },
            memory_with_quick(QuickBack::Was(PanelMode::RECENT)),
        );
        let kept = held.read(
            Docking {
                sides: a,
                ..Docking::default()
            },
            None,
        );
        assert_eq!(kept.memory.quick, QuickBack::Was(PanelMode::RECENT));
        let other = held.read(
            Docking {
                sides: b,
                ..Docking::default()
            },
            None,
        );
        assert_eq!(other.memory.quick, QuickBack::Unknown);
    }

    #[test]
    fn garbage_in_the_panel_memory_loads_as_default() {
        let s = right_pair_beside_bookmarks();
        let good = memory_of(s.last, s.sides);
        assert!(PanelMemory::parse(&good, s.sides).is_some());
        let with = |from: &str, to: &str| {
            assert!(good.contains(from), "{from} in {good}");
            good.replacen(from, to, 1)
        };
        for bad in [
            String::new(),
            "garbage".to_string(),
            with("v1;", "v2;"),
            with(";s=", ";s=L"),
            with(";c=0", ";c=99"),
            with(";c=0", ";c=1"),
            with(";h=0", ";h=1"),
            with(";k=", ";k=0:1,-,-,-,-,-,"),
            with(";w=-,-", ";w=NaN:900,-"),
            with(";w=-,-", ";w=-1:900,-"),
            with(";w=-,-", ";w=100:900,-"),
            with(";w=-,-", ";w=260:9999999,-"),
        ] {
            assert_eq!(PanelMemory::parse(&bad, s.sides), None, "{bad}");
        }
        // A word cut short never reads.
        assert_eq!(PanelMemory::parse(&good[..good.len() / 2], s.sides), None);
        // A word written for other sides (edited by hand since) is not about this layout.
        assert_eq!(
            PanelMemory::parse(&good, Sides::left_only(PanelMode::BOOKMARKS)),
            None
        );
    }

    #[test]
    fn a_layout_read_from_the_settings_brings_the_memory_saved_with_it() {
        let a = right_pair_beside_bookmarks();
        let hidden = files_click(a);
        let m = hidden.last;
        let (old, new) = (a.sides, Sides::left_only(PanelMode::BOOKMARKS));
        // Another layout (another window, an import) takes what was saved with it.
        assert_eq!(LastSides::default().after_load(old, new, Some(m)), m);
        // The panel's own write read back keeps what this window knows.
        assert_eq!(m.after_load(old, old, Some(LastSides::default())), m);
        // No memory with it: where the file views were hidden from is forgotten.
        assert_eq!(m.after_load(old, new, None).files, FilesBack::default());
    }

    #[test]
    fn a_side_widened_for_two_gets_its_width_back_when_the_pair_breaks() {
        let need = side_by_side_width();
        let sbs_left = Sides::left_only(sbs(PanelMode::BOOKMARKS_FILES));
        let at = |w: f32| [w, 300.0];
        let w = Widened::default();
        let (w, now) = w.widen(Side::Left, 260.0);
        assert_eq!(now, need);
        // Widened again while that wide: nothing changes (the first width is the one given back).
        let (w, again) = w.widen(Side::Left, now);
        assert_eq!(again, need);
        // Still side by side: nothing given back.
        let (w2, back) = w.after(sbs_left, at(need));
        assert_eq!(back, [None, None]);
        // Stacked, or one place: the width before.
        let (w3, back) = w2.after(Sides::left_only(PanelMode::BOOKMARKS_FILES), at(need));
        assert_eq!(back, [Some(260.0), None]);
        assert_eq!(
            w3.after(Sides::left_only(PanelMode::FILES), at(need)).1,
            [None, None]
        );
        let (_, back) = w2.after(Sides::left_only(PanelMode::FILES), at(need));
        assert_eq!(back, [Some(260.0), None]);
        // The user's own width in between: nothing given back over it.
        let (_, back) = w2
            .forget(Side::Left)
            .after(Sides::left_only(PanelMode::FILES), at(need));
        assert_eq!(back, [None, None]);
        // Wide enough already: nothing remembered.
        let (w4, same) = Widened::default().widen(Side::Right, 600.0);
        assert_eq!(same, 600.0);
        assert_eq!(w4, Widened::default());
        // A nonsense width is left alone.
        assert_eq!(
            Widened::default().widen(Side::Right, f32::NAN).0,
            Widened::default()
        );
    }

    /// Review finding 3: a width changed without a drag (a reload of the settings, another
    /// window, an import) is not overwritten when the pair breaks; the width goes back only
    /// while the side is still the width it was widened to (half a pixel either way).
    #[test]
    fn a_width_set_after_widening_by_any_path_is_never_overwritten() {
        let need = side_by_side_width();
        let (w, _) = Widened::default().widen(Side::Left, 260.0);
        let alone = Sides::left_only(PanelMode::FILES);
        assert_eq!(w.after(alone, [need + 0.4, 0.0]).1, [Some(260.0), None]);
        let (w2, back) = w.after(alone, [450.0, 0.0]);
        assert_eq!(back, [None, None], "an imported width stays");
        assert_eq!(w2, Widened::default(), "and nothing is remembered any more");
        assert_eq!(w.after(alone, [need - 1.0, 0.0]).1, [None, None]);
    }

    /// Review finding 1: the Quick commands shortcut takes the drawer out of a pair side by side
    /// and puts it back; the side gets its width back and is widened again (one sync for every
    /// path that changes the sides, not only drops and the arrangement toggle).
    #[test]
    fn the_quick_commands_round_trip_widens_the_pair_again() {
        let need = side_by_side_width();
        let pair = sbs(PanelMode::pair(View::Bookmarks, View::Files));
        let pair_sides = Sides::left_only(pair);
        let s = two(Some(pair), None);
        // Made side by side by a drop on a narrow side: widened.
        let first = sync_widths(
            Widened::default(),
            Some(Sides::left_only(PanelMode::BOOKMARKS)),
            pair_sides,
            pair_sides,
            [260.0, 300.0],
        );
        assert_eq!(first.widths, [need, 300.0]);
        assert_eq!(first.save, [true, false]);
        assert_eq!(first.announce, vec![Side::Left]);
        // The shortcut: the drawer comes up alone on its side, in the pair's place (as
        // `quick_toggle` decides); the side gets its width back.
        let (on, prev) = quick_toggle(s, pair_sides, QuickBack::Unknown);
        assert_eq!(on.sides.left, Some(PanelMode::QUICK_COMMANDS));
        let gone = sync_widths(
            first.widened,
            Some(pair_sides),
            on.sides,
            on.sides,
            first.widths,
        );
        assert_eq!(gone.widths, [260.0, 300.0], "the width it had");
        // And off again: the pair comes back, and so does the width.
        let (off, _) = quick_toggle(on, on.sides, prev);
        assert_eq!(off.sides.left, Some(pair));
        let back = sync_widths(
            gone.widened,
            Some(on.sides),
            off.sides,
            off.sides,
            gone.widths,
        );
        assert_eq!(back.widths, [need, 300.0], "widened again");
        assert_eq!(back.save, [true, false]);
        // A tab picked inside the same pair keeps the width the user left it at.
        let with_tabs = pair.with_tab(View::Files, View::Transfers);
        let tabbed = Sides::left_only(with_tabs.activate(View::Files));
        let narrow = sync_widths(
            Widened::default(),
            Some(Sides::left_only(with_tabs)),
            tabbed,
            tabbed,
            [270.0, 0.0],
        );
        assert_eq!(narrow.widths, [270.0, 0.0]);
        assert!(narrow.announce.is_empty());
    }

    /// Review finding 7: a new pair dropped onto a side already side by side (but drawn stacked,
    /// the side too narrow) is widened too.
    #[test]
    fn a_new_pair_on_a_side_already_side_by_side_is_widened() {
        let need = side_by_side_width();
        let old = Sides::left_only(sbs(PanelMode::pair(View::Bookmarks, View::QuickCommands)));
        let new = Sides::left_only(sbs(PanelMode::pair(View::Transfers, View::QuickCommands)));
        let s = sync_widths(Widened::default(), Some(old), new, new, [250.0, 0.0]);
        assert_eq!(s.widths[0], need);
        assert_eq!(s.announce, vec![Side::Left]);
        // The first sync after start (nothing before): a side saved side by side but narrower
        // than two lists is widened (review finding 2: it never loads refused).
        let s = sync_widths(Widened::default(), None, old, old, [250.0, 0.0]);
        assert_eq!(s.widths[0], need);
    }

    /// Review finding 2: a layout shown for now (Server revealed for a file drop, the bookmark
    /// list brought up by a shortcut) that breaks a saved pair side by side gives the width back
    /// on screen but does not save it: after a restart the saved pair loads at its width.
    #[test]
    fn a_layout_shown_for_now_never_saves_a_width_the_saved_layout_does_not_want() {
        let need = side_by_side_width();
        let saved = Sides::left_only(sbs(PanelMode::pair(View::Bookmarks, View::QuickCommands)));
        let (w, _) = Widened::default().widen(Side::Left, 260.0);
        // Server revealed beside the first place: the pair is gone for now.
        let shown = Sides::left_only(PanelMode::pair(View::Bookmarks, View::Files));
        let s = sync_widths(w, Some(saved), shown, saved, [need, 0.0]);
        assert_eq!(s.widths[0], 260.0, "narrow on screen");
        assert_eq!(s.save, [false, false], "not saved");
        // The saved layout itself stops being side by side: saved.
        let s = sync_widths(w, Some(saved), shown, shown, [need, 0.0]);
        assert_eq!(s.save, [true, false]);
        // A reveal that puts two places side by side for now: widened on screen, not saved.
        let plain = Sides::left_only(PanelMode::LOCAL_FILES);
        let both = Sides::left_only(sbs(PanelMode::BOTH_BROWSERS));
        let s = sync_widths(Widened::default(), Some(plain), both, plain, [260.0, 0.0]);
        assert_eq!(s.widths[0], need);
        assert_eq!(s.save, [false, false]);
    }

    #[test]
    fn an_old_saved_browser_arrangement_still_loads() {
        let read = |pairs: &[(&str, &str)]| {
            let map: std::collections::HashMap<String, String> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            Docking::from_settings(|k| map.get(k).cloned(), |_| None)
        };
        // Written before per-side arrangements: the pair's old key alone.
        let old = read(&[
            (keys::VIEWS, "local_files,files"),
            (keys::MODE, "files"),
            (keys::ARRANGE, "side_by_side"),
        ]);
        assert_eq!(
            old.sides.left,
            Some(sbs(PanelMode::pair(View::LocalFiles, Files)))
        );
        // On the right as well.
        let right = read(&[
            (keys::VIEWS, "bookmarks"),
            (keys::RIGHT_VIEWS, "files,local_files"),
            (keys::ARRANGE, "side_by_side"),
        ]);
        assert_eq!(
            right.sides.right.map(PanelMode::arrange),
            Some(Arrange::SideBySide)
        );
        assert_eq!(right.sides.left, Some(PanelMode::BOOKMARKS));
        // The old key is about the browser pair only.
        let other = read(&[
            (keys::VIEWS, "bookmarks,files"),
            (keys::ARRANGE, "side_by_side"),
        ]);
        assert_eq!(other.sides.left, Some(PanelMode::BOOKMARKS_FILES));
        // A side's own key, for any two places.
        let own = read(&[
            (keys::VIEWS, "bookmarks,files"),
            (keys::LEFT_ARRANGE, "side_by_side"),
            (keys::ARRANGE, "stacked"),
        ]);
        assert_eq!(own.sides.left, Some(sbs(PanelMode::BOOKMARKS_FILES)));
        // One place: never side by side, whatever is stored.
        let one = read(&[(keys::VIEWS, "files"), (keys::LEFT_ARRANGE, "side_by_side")]);
        assert_eq!(one.sides.left, Some(PanelMode::FILES));
        // An older version that changed the side's views leaves this version's key behind,
        // written for other places: it does not count, the pair's old key does.
        let older = read(&[
            (keys::VIEWS, "local_files,files"),
            (keys::LEFT_ARRANGE, "side_by_side:bookmarks,quick_commands"),
            (keys::ARRANGE, "stacked"),
        ]);
        assert_eq!(older.sides.left, Some(PanelMode::BOTH_BROWSERS));
        // What this version writes reads back as it was, also for an older version's key.
        for d in [old, right, own] {
            let w = written(d);
            assert_eq!(read_back(&w).sides, d.sides);
        }
        let w = written(old);
        assert_eq!(
            w.get(keys::ARRANGE).and_then(|v| v.as_str()),
            Some("side_by_side")
        );
        assert_eq!(
            w.get(keys::LEFT_ARRANGE).and_then(|v| v.as_str()),
            Some("side_by_side:local_files,files")
        );
        assert_eq!(
            w.get(keys::RIGHT_ARRANGE).and_then(|v| v.as_str()),
            Some("stacked")
        );
    }

    /// Review finding 6: a side's arrangement is stored with the places it was chosen for. It
    /// counts only for those places; the new key wins over the pair's old key when it counts
    /// (a hand edit of it is kept), and the old key is read only when it does not.
    #[test]
    fn a_side_arrangement_counts_only_for_the_places_it_was_chosen_for() {
        let read = |pairs: &[(&str, &str)]| {
            let map: std::collections::HashMap<String, String> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            Docking::from_settings(|k| map.get(k).cloned(), |_| None)
        };
        let both = PanelMode::BOTH_BROWSERS;
        // Written for these places: it counts, over the old key either way.
        for (own, old, want) in [
            (
                "side_by_side:local_files,files",
                "stacked",
                Arrange::SideBySide,
            ),
            (
                "stacked:local_files,files",
                "side_by_side",
                Arrange::Stacked,
            ),
            // A bare word (an edit by hand) counts for whatever the side holds.
            ("stacked", "side_by_side", Arrange::Stacked),
            ("side_by_side", "stacked", Arrange::SideBySide),
        ] {
            let d = read(&[
                (keys::VIEWS, "local_files,files"),
                (keys::LEFT_ARRANGE, own),
                (keys::ARRANGE, old),
            ]);
            assert_eq!(d.sides.left, Some(both.arranged(want)), "{own} / {old}");
            // And the pair's preference follows the pair (the next save writes it).
            assert_eq!(d.pair_arrange, want, "{own} / {old}");
            let w = written(d);
            assert_eq!(
                w.get(keys::ARRANGE).and_then(|v| v.as_str()),
                Some(want.as_str())
            );
        }
        // Written for other places (an older version changed the side): not counted.
        let stale = read(&[
            (keys::VIEWS, "bookmarks,quick_commands"),
            (keys::LEFT_ARRANGE, "side_by_side:transfers,quick_commands"),
        ]);
        assert_eq!(
            stale.sides.left,
            Some(PanelMode::pair(View::Bookmarks, View::QuickCommands))
        );
        // A word that is no arrangement is not counted either.
        assert_eq!(side_arrange("sideways:files", PanelMode::FILES), None);
        assert_eq!(
            side_arrange(" side_by_side : files", PanelMode::FILES),
            Some(Arrange::SideBySide)
        );
        // Any two places, tagged with their own list, read back as written.
        let m = sbs(PanelMode::pair(View::Transfers, View::QuickCommands)
            .with_tab(View::Transfers, View::LocalFiles));
        let d = Docking {
            sides: Sides::left_only(m),
            ..Docking::default()
        };
        assert_eq!(read_back(&written(d)).sides, d.sides);
    }

    /// Review finding 5: the browser pair keeps its own preference while the two are apart. A
    /// reveal of Server beside This computer and putting the two together use it, and a save
    /// while they are apart keeps it (the old key is not reset to stacked).
    #[test]
    fn the_browser_pair_keeps_its_arrangement_while_apart() {
        let read = |pairs: &[(&str, &str)]| {
            let map: std::collections::HashMap<String, String> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            Docking::from_settings(|k| map.get(k).cloned(), |_| None)
        };
        // This computer alone, the pair's old choice side by side.
        let d = read(&[
            (keys::VIEWS, "local_files"),
            (keys::ARRANGE, "side_by_side"),
        ]);
        assert_eq!(d.pair_arrange, Arrange::SideBySide);
        // A save while they are apart keeps it.
        assert_eq!(
            written(d).get(keys::ARRANGE).and_then(|v| v.as_str()),
            Some("side_by_side")
        );
        assert_eq!(read_back(&written(d)).pair_arrange, Arrange::SideBySide);
        // Server revealed beside This computer: side by side, as the pair was.
        let (r, _, _) = reveal_dock_files_state(d, Side::Left, true, false);
        assert_eq!(
            r.sides.left,
            Some(PanelMode::BOTH_BROWSERS.arranged(Arrange::SideBySide))
        );
        // Put together from the menu or the palette: the same.
        let a = arrange_sides(d.sides, Side::Left, d.pair_arrange);
        assert_eq!(a.left.map(PanelMode::arrange), Some(Arrange::SideBySide));
        // The user stacks the pair: that is the new preference, kept once they part again.
        let stacked = Sides::left_only(PanelMode::BOTH_BROWSERS);
        let d2 = d.with_pair_of(stacked);
        assert_eq!(d2.pair_arrange, Arrange::Stacked);
        let apart = Docking {
            sides: Sides::left_only(PanelMode::FILES),
            ..d2
        };
        assert_eq!(
            apart.with_pair_of(apart.sides).pair_arrange,
            Arrange::Stacked
        );
        assert_eq!(
            written(apart).get(keys::ARRANGE).and_then(|v| v.as_str()),
            Some("stacked")
        );
        // A saved layout without the pair changes nothing.
        assert_eq!(d.with_pair_of(Sides::left_only(PanelMode::FILES)), d);
    }

    /// One place holding This computer, Server and History as tabs, `active` drawn.
    fn files_place_of(active: View) -> PanelMode {
        PanelMode::alone(View::LocalFiles)
            .with_tab(View::LocalFiles, View::Files)
            .with_tab(View::LocalFiles, View::Transfers)
            .activate(active)
    }

    #[test]
    fn the_toolbar_has_one_files_icon_for_the_three_file_views() {
        use View::LocalFiles;
        assert_eq!(
            Icon::RAIL,
            [
                Icon::One(Bookmarks),
                Icon::Files,
                Icon::One(Recent),
                Icon::One(QuickCommands)
            ]
        );
        assert_eq!(View::FILES, [LocalFiles, Files, Transfers]);
        for v in View::RAIL {
            assert_eq!(v.family() == Family::Files, View::FILES.contains(&v));
        }
        // The tabs read This computer, Server, Transfer history; it keeps its stored word.
        assert_eq!(
            files_place_of(LocalFiles).tabs(LocalFiles),
            vec![LocalFiles, Files, Transfers]
        );
        assert_eq!(Transfers.label(), "Transfer history");
        // Two lists called alike were one of the ways "Files" and "History" confused: no rail or
        // tab label is the bare word History any more.
        for v in View::RAIL {
            assert_ne!(v.label(), "History");
        }
        assert_eq!(View::parse_key("transfers"), Some(Transfers));
        assert_eq!(Icon::Files.label(), "Files");
        assert_eq!(Icon::Files.key(), "files");
    }

    #[test]
    fn the_files_icon_over_an_ssh_tab_draws_the_server_the_first_time() {
        let s = rs(PanelMode::BOOKMARKS, true);
        let o = files_click_on(s, true);
        assert_eq!(o.sides, Sides::left_only(files_place_of(Files)));
        whole(o);
        // Not over an SSH tab: as before.
        assert_eq!(files_click_on(s, false), files_click(s));
        // Once shown, a click hides them, and what was drawn comes back over either kind of tab.
        let local = files_click(s);
        let hidden = files_click_on(local, true);
        assert!(!files_docked(hidden));
        assert_eq!(files_click_on(hidden, true).sides, local.sides);
        // Server in a window of its own: the other two come up as before.
        let floating = RailState {
            floats: s.floats.with(View::Files),
            ..s
        };
        assert_eq!(files_click_on(floating, true), files_click(floating));
    }

    #[test]
    fn the_files_icon_opens_the_three_as_tabs_in_one_place() {
        use View::LocalFiles;
        // The first time: one place on the left, This computer drawn (it takes the side, as a
        // click on one view's icon does).
        let s = rs(PanelMode::BOOKMARKS, true);
        assert!(!files_docked(s));
        let o = files_click(s);
        assert!(o.open && files_docked(o));
        assert_eq!(o.sides, Sides::left_only(files_place_of(LocalFiles)));
        assert_eq!(o.sides.left.map(|m| m.tabs(LocalFiles).len()), Some(3));
        whole(o);
        // Collapsed sides without file views: they open with the file views only.
        let c = files_click(rs(PanelMode::BOOKMARKS, false));
        assert!(c.open);
        assert_eq!(c.sides, Sides::left_only(files_place_of(LocalFiles)));
        // Collapsed sides that hold a file view: they open exactly as they were (the file views
        // in no place stay hidden).
        let kept = rs(PanelMode::pair(Bookmarks, Files), false);
        let k = files_click(kept);
        assert!(k.open);
        assert_eq!(k.sides.left, Some(PanelMode::pair(Bookmarks, Files)));
        whole(k);
        // Server docked on the right: the icon is drawn shown, a click hides it.
        let r = two(Some(PanelMode::BOOKMARKS), Some(PanelMode::FILES));
        assert!(files_docked(r));
        assert!(!files_docked(RailState { open: false, ..r }));
    }

    #[test]
    fn the_files_icon_hides_and_restores_the_same_arrangement() {
        use View::LocalFiles;
        let tabs = PanelMode::alone(LocalFiles)
            .with_tab(LocalFiles, Transfers)
            .activate(Transfers);
        for (left, right) in [
            // Server below the bookmarks, This computer and History as tabs on the right with
            // History drawn.
            (Some(PanelMode::pair(Bookmarks, Files)), Some(tabs)),
            // Server above This computer (History its tab) on the right, the bookmarks alone on
            // the left.
            (
                Some(PanelMode::BOOKMARKS),
                Some(
                    PanelMode::pair(Files, LocalFiles)
                        .with_tab(LocalFiles, Transfers)
                        .activate(LocalFiles),
                ),
            ),
            // The three as tabs above Quick commands, Server drawn.
            (
                Some(PanelMode::from_cells([
                    Cell {
                        active: Files,
                        members: Files.bit() | LocalFiles.bit() | Transfers.bit(),
                    },
                    Cell::alone(QuickCommands),
                ]))
                .flatten(),
                None,
            ),
        ] {
            let s = two(left, right);
            let h = files_click(s);
            assert!(h.open, "{s:?}");
            assert!(!files_docked(h));
            for v in View::FILES {
                assert!(!h.present(v), "{v:?} hidden: {h:?}");
            }
            // The other views keep their places.
            for v in [Bookmarks, QuickCommands] {
                assert_eq!(h.sides.side_of(v), s.sides.side_of(v));
            }
            let back = files_click(h);
            assert_eq!(back.sides, s.sides, "brought back as they were");
            assert!(back.open);
            whole(h);
            whole(back);
        }
        // With nothing else on the sides they collapse and keep the file views; the next
        // click opens them as they were.
        let only = two(None, Some(tabs));
        let h = files_click(only);
        assert!(!h.open);
        assert_eq!(h.sides, only.sides);
        let back = files_click(h);
        assert!(back.open);
        assert_eq!(
            back.sides.right,
            Some(tabs),
            "exactly as on screen: Server, in no place, stays hidden"
        );
        // A tab closed by its x (a side effect) comes back with the others.
        let s = two(Some(PanelMode::BOOKMARKS), Some(files_place_of(Files)));
        let x = close_tab(s, LocalFiles);
        let o = files_click(files_click(x));
        assert_eq!(o.sides.right, Some(files_place_of(Files)));
    }

    #[test]
    fn a_file_view_in_its_own_window_is_not_touched_by_the_files_icon() {
        use View::LocalFiles;
        let s = two(
            Some(PanelMode::BOOKMARKS),
            Some(PanelMode::alone(LocalFiles).with_tab(LocalFiles, Files)),
        )
        .own_window(Transfers);
        let h = files_click(s);
        assert!(h.floats.holds(Transfers), "its window stays");
        assert!(!h.sides.holds(LocalFiles) && !h.sides.holds(Files));
        let back = files_click(h);
        assert!(back.floats.holds(Transfers));
        assert!(!back.sides.holds(Transfers), "not docked with the others");
        assert_eq!(back.sides, s.sides);
        one_place(back);
        // Only in windows: nothing is docked, the icon is not drawn shown, a click changes
        // nothing; the History shortcut leaves its window be (the root brings it up).
        let all = View::FILES
            .into_iter()
            .fold(rs(PanelMode::BOOKMARKS, true), RailState::own_window);
        assert!(!files_docked(all));
        assert_eq!(files_click(all), all);
        assert_eq!(history_toggle(all), all);
        assert_eq!(files_place(all, Zone::Edge(Side::Right)), all);
        // A drag of the icon moves the docked ones only.
        let moved = files_place(s, Zone::Edge(Side::Left));
        assert!(moved.floats.holds(Transfers));
        assert_eq!(
            moved
                .sides
                .left
                .map(|m| m.cell_of(Files) == m.cell_of(LocalFiles)),
            Some(true)
        );
        one_place(moved);
    }

    #[test]
    fn dragging_the_files_icon_moves_the_family_as_one_place() {
        use View::LocalFiles;
        // Server below the bookmarks on the left, This computer alone on the right, History
        // hidden.
        let s = two(
            Some(PanelMode::pair(Bookmarks, Files)),
            Some(PanelMode::LOCAL_FILES),
        );
        // The right edge: the three as one place there, Server drawn (the drawn file view of
        // the first place); the bookmarks stay.
        let r = files_place(s, Zone::Edge(Side::Right));
        assert_eq!(r.sides.right, Some(files_place_of(Files)));
        assert_eq!(r.sides.left, Some(PanelMode::BOOKMARKS));
        // The left edge: added as the outer place, above the bookmarks.
        let l = files_place(s, Zone::Edge(Side::Left));
        assert_eq!(l.sides.left.map(|m| m.first()), Some(Files));
        assert_eq!(l.sides.left.map(|m| m.second()), Some(Some(Bookmarks)));
        assert_eq!(l.sides.left.map(|m| m.tabs(Files).len()), Some(3));
        assert_eq!(l.sides.right, None);
        // Above or below the bookmarks; their middle takes their place.
        let a = files_place(s, Zone::Above(Bookmarks));
        assert_eq!(
            a.sides.left.map(|m| (m.first(), m.second())),
            Some((Files, Some(Bookmarks)))
        );
        let b = files_place(s, Zone::Below(Bookmarks));
        assert_eq!(
            b.sides.left.map(|m| (m.first(), m.second())),
            Some((Bookmarks, Some(Files)))
        );
        let m = files_place(s, Zone::Middle(Bookmarks));
        assert_eq!(m.sides.left, Some(files_place_of(Files)));
        assert!(!m.present(Bookmarks));
        // A file view's middle gathers them all in its place; its quarters gather them above or
        // below the side's other place (alone when there is none).
        let g = files_place(s, Zone::Middle(LocalFiles));
        assert_eq!(g.sides.right.map(|m| m.tabs(m.first()).len()), Some(3));
        assert_eq!(g.sides.left, Some(PanelMode::BOOKMARKS));
        let below = files_place(s, Zone::Below(Files));
        assert_eq!(
            below.sides.left.map(|m| (m.first(), m.second())),
            Some((Bookmarks, Some(Files)))
        );
        assert_eq!(below.sides.right, None);
        let alone = files_place(s, Zone::Above(LocalFiles));
        assert_eq!(alone.sides.right, Some(files_place_of(Files)));
        assert_eq!(alone.sides.left, Some(PanelMode::BOOKMARKS));
        // Outside every zone: nothing happens ("Own windows" is in the menu).
        let w = files_place(s, Zone::OwnWindow);
        assert_eq!(w, s);
        // The menu: Dock right puts the place alone there.
        let d = files_choose(s, Choice::Dock(Side::Right));
        assert_eq!(d.sides.right, Some(files_place_of(Files)));
        assert!(files_menu_choices(s).contains(&Choice::Hide));
        assert!(!files_menu_choices(r).contains(&Choice::Dock(Side::Right)));
        // One tab dragged out stands alone; dropped back on the place's middle it rejoins.
        let out = place(r, LocalFiles, Zone::Edge(Side::Left));
        assert!(out.sides.left.is_some_and(|m| m.holds(LocalFiles)));
        assert!(!out.sides.right.is_some_and(|m| m.holds(LocalFiles)));
        let back = place(out, LocalFiles, Zone::Middle(Files));
        assert_eq!(back.sides.right.map(|m| m.tabs(m.first()).len()), Some(3));
        for st in [r, l, a, b, m, g, below, alone, d, out, back] {
            whole(st);
        }
    }

    #[test]
    fn the_history_action_opens_the_files_place_with_history_drawn() {
        // Server shown: History joins it, drawn (This computer, not on screen, stays hidden).
        let s = rs(PanelMode::FILES, true);
        let h = history_toggle(s);
        assert!(h.open && h.is_shown(Transfers));
        assert_eq!(
            h.sides,
            Sides::left_only(
                PanelMode::FILES
                    .with_tab(Files, Transfers)
                    .activate(Transfers)
            )
        );
        // No file view: the place of three opens, History drawn.
        let n = history_toggle(rs(PanelMode::BOOKMARKS, true));
        assert_eq!(n.sides, Sides::left_only(files_place_of(Transfers)));
        // Collapsed with it in the panel: the panel opens as it was, History drawn, and This
        // computer (in no place) stays hidden, as the Files icon leaves it.
        let kept = rs(PanelMode::pair(Files, Transfers), false);
        let k = history_toggle(kept);
        assert!(k.open && k.is_shown(Transfers));
        assert_eq!(k.sides.left.map(|m| m.tabs(Files).len()), Some(1));
        assert_eq!(
            k.sides
                .left
                .map(|m| m.cell_of(Transfers) != m.cell_of(Files)),
            Some(true)
        );
        whole(k);
        // Drawn: the file views of its place are hidden as by the Files icon (the bookmarks stay), and the
        // next press brings them back with History drawn.
        let both = two(Some(PanelMode::pair(Bookmarks, Transfers)), None);
        let hid = history_toggle(both);
        assert!(hid.open);
        assert_eq!(hid.sides, Sides::left_only(PanelMode::BOOKMARKS));
        let again = history_toggle(hid);
        assert!(again.is_shown(Transfers));
        assert_eq!(again.sides.left.map(|m| m.first()), Some(Bookmarks));
        assert_eq!(again.sides.left.map(|m| m.tabs(Transfers).len()), Some(1));
        // Alone on the sides: they collapse and keep it.
        let only = rs(PanelMode::alone(Transfers), true);
        let c = history_toggle(only);
        assert!(!c.open);
        assert_eq!(c.sides, only.sides);
    }

    #[test]
    fn an_old_layout_with_separate_file_icons_keeps_its_places() {
        use View::LocalFiles;
        // Server and This computer stacked on the left, History alone on the right: each keeps
        // its own place (they are only tabs-capable now).
        let d = Docking::from_settings(
            |k| match k {
                keys::VIEWS => Some("files,local_files".to_string()),
                keys::RIGHT_VIEWS => Some("transfers".to_string()),
                _ => None,
            },
            |_| None,
        );
        assert_eq!(d.sides.left, Some(PanelMode::pair(Files, LocalFiles)));
        assert_eq!(d.sides.right, Some(PanelMode::alone(Transfers)));
        // Written back unchanged (the stored words stay), whatever the tab order now is.
        assert_eq!(read_back(&written(d)).sides, d.sides);
        // A place with tabs saved before: its drawn view is kept.
        let t = Docking::from_settings(
            |k| match k {
                keys::VIEWS => Some("files+local_files,bookmarks".to_string()),
                _ => None,
            },
            |_| None,
        );
        let left = t.sides.left.expect("left");
        assert!(left.shows(Files) && left.holds(LocalFiles) && left.shows(Bookmarks));
        assert_eq!(read_back(&written(t)).sides, t.sides);
        // The Files icon on such a layout hides both places and brings them back.
        let s = two(d.sides.left, d.sides.right);
        let back = files_click(files_click(s));
        assert_eq!(back.sides, s.sides);
    }

    #[test]
    fn the_files_icon_forgets_where_it_hid_them_once_they_move() {
        use View::LocalFiles;
        // The three on the left, the bookmarks on the right: hidden and shown by the icon,
        // then dragged to the right edge and closed tab by tab. The next click brings them
        // where they were last (the right), not where the icon once hid them.
        let s = two(Some(files_place_of(LocalFiles)), Some(PanelMode::BOOKMARKS));
        let shown = files_click(files_click(s));
        assert_eq!(shown.sides.side_of(LocalFiles), Some(Side::Left));
        let moved = files_place(shown, Zone::Edge(Side::Right));
        assert_eq!(moved.sides.side_of(LocalFiles), Some(Side::Right));
        let closed = View::FILES.into_iter().fold(moved, close_tab);
        assert!(View::FILES.into_iter().all(|v| !closed.present(v)));
        let back = files_click(closed);
        for v in View::FILES {
            assert_eq!(back.sides.side_of(v), Some(Side::Right), "{v:?}: {back:?}");
        }
        whole(back);
        // A layout read from the settings that is not the panel's own write: forgotten too.
        let hidden = files_click(s);
        assert_ne!(hidden.last.files, FilesBack::default());
        assert_eq!(
            hidden.last.after_load(hidden.sides, hidden.sides, None),
            hidden.last,
            "its own write read back keeps it"
        );
        let other = Sides::left_only(PanelMode::BOOKMARKS);
        let fresh = hidden.last.after_load(hidden.sides, other, None);
        assert_eq!(fresh.files, FilesBack::default());
        assert_eq!(fresh.get(LocalFiles), hidden.last.get(LocalFiles));
    }

    #[test]
    fn a_files_drag_on_a_file_views_quarter_stacks_them_beside_the_other_place() {
        use View::LocalFiles;
        // This computer above the bookmarks on the left, Server on the right.
        let s = two(
            Some(PanelMode::pair(LocalFiles, Bookmarks)),
            Some(PanelMode::FILES),
        );
        let a = files_place(s, Zone::Above(LocalFiles));
        assert_eq!(
            a.sides.left.map(|m| (m.first(), m.second())),
            Some((LocalFiles, Some(Bookmarks)))
        );
        assert_eq!(a.sides.left.map(|m| m.tabs(LocalFiles).len()), Some(3));
        assert_eq!(a.sides.right, None);
        let b = files_place(s, Zone::Below(LocalFiles));
        assert_eq!(
            b.sides.left.map(|m| (m.first(), m.second())),
            Some((Bookmarks, Some(LocalFiles)))
        );
        assert_eq!(b.sides.right, None);
        // Server's side has no other place: they gather there alone.
        for z in [Zone::Above(Files), Zone::Below(Files)] {
            let g = files_place(s, z);
            assert_eq!(g.sides.right.map(|m| m.second()), Some(None));
            assert_eq!(g.sides.right.map(|m| m.tabs(m.first()).len()), Some(3));
            assert_eq!(g.sides.left, Some(PanelMode::BOOKMARKS));
        }
        // What the bands name: the place stacked against, none when they gather alone.
        assert_eq!(files_stack_partner(s, LocalFiles), Some(Bookmarks));
        assert_eq!(files_stack_partner(s, Files), None);
        assert_eq!(files_stack_partner(s, Bookmarks), None);
        for st in [a, b] {
            assert!(!st.same(s));
            whole(st);
        }
    }

    /// The Files icon on a left or right quarter (the merge of step 3a with step 4): the file
    /// views as one place beside that view's place, on that side of it, widened as any pair
    /// side by side; on a file view's quarter, beside the side's other place.
    #[test]
    fn the_files_icon_on_a_side_quarter_puts_the_file_views_beside() {
        use View::LocalFiles;
        // The bookmarks alone on the right, the file views hidden.
        let s = two(None, Some(PanelMode::BOOKMARKS));
        for (z, files_first) in [
            (Zone::Left(Bookmarks), true),
            (Zone::Right(Bookmarks), false),
        ] {
            let d = files_place(s, z);
            whole(d);
            let m = d.sides.right.expect("right side");
            assert_eq!(m.arrange(), Arrange::SideBySide, "{z:?}");
            let (files_at, other_at) = if files_first { (0, 1) } else { (1, 0) };
            for v in [LocalFiles, Files, Transfers] {
                assert_eq!(m.cell_of(v), Some(files_at), "{z:?} {v:?}");
            }
            assert_eq!(m.cell_of(Bookmarks), Some(other_at), "{z:?}");
            // The side is widened for the pair.
            assert_eq!(
                newly_side_by_side(s.sides, d.sides),
                vec![Side::Right],
                "{z:?}"
            );
        }
        // A file view's quarter: beside the side's other place (the band names it), the file
        // views gathered from the other side; alone when there is no other place.
        let s = two(
            Some(PanelMode::pair(LocalFiles, Bookmarks)),
            Some(PanelMode::FILES),
        );
        let l = files_place(s, Zone::Left(LocalFiles));
        let m = l.sides.left.expect("left side");
        assert_eq!(m.arrange(), Arrange::SideBySide);
        assert_eq!((m.first(), m.second()), (LocalFiles, Some(Bookmarks)));
        assert_eq!(m.tabs(LocalFiles).len(), 3);
        assert_eq!(l.sides.right, None);
        let r = files_place(s, Zone::Right(LocalFiles));
        let m = r.sides.left.expect("left side");
        assert_eq!((m.first(), m.second()), (Bookmarks, Some(LocalFiles)));
        assert_eq!(m.arrange(), Arrange::SideBySide);
        let alone = files_place(s, Zone::Right(Files));
        assert_eq!(alone.sides.right.map(|m| m.second()), Some(None));
        assert_eq!(
            alone.sides.right.map(PanelMode::arrange),
            Some(Arrange::Stacked)
        );
        for st in [l, r, alone] {
            whole(st);
        }
        // The upper and lower quarters still stack, and a middle drop keeps how the two sat.
        let p = two(Some(sbs(PanelMode::pair(Bookmarks, QuickCommands))), None);
        let below = files_place(p, Zone::Below(Bookmarks));
        assert_eq!(
            below.sides.left.map(PanelMode::arrange),
            Some(Arrange::Stacked)
        );
        let middle = files_place(p, Zone::Middle(QuickCommands));
        let m = middle.sides.left.expect("left side");
        assert_eq!((m.first(), m.cell_of(Files)), (Bookmarks, Some(1)));
        assert_eq!(m.arrange(), Arrange::SideBySide);
    }

    /// The Files icon hides file views from a pair side by side and brings them back side by
    /// side (FilesBack keeps the arrangement); the side is widened again as for any new pair.
    #[test]
    fn the_files_icon_brings_a_pair_side_by_side_back_side_by_side() {
        use View::LocalFiles;
        let need = side_by_side_width();
        let pair = sbs(PanelMode::from_cells([
            Cell {
                active: LocalFiles,
                members: Files.bit() | LocalFiles.bit() | Transfers.bit(),
            },
            Cell::alone(Bookmarks),
        ])
        .expect("two places"));
        let s = two(Some(pair), None);
        let hidden = files_click(s);
        assert_eq!(hidden.sides.left, Some(PanelMode::BOOKMARKS));
        let shown = files_click(hidden);
        assert_eq!(shown.sides.left, Some(pair), "side by side again");
        // The widths: back when the pair broke, widened when it came back.
        let w0 = sync_widths(
            Widened::default(),
            Some(Sides::left_only(PanelMode::BOOKMARKS)),
            s.sides,
            s.sides,
            [260.0, 0.0],
        );
        let w1 = sync_widths(
            w0.widened,
            Some(s.sides),
            hidden.sides,
            hidden.sides,
            w0.widths,
        );
        assert_eq!(w1.widths[0], 260.0);
        let w2 = sync_widths(
            w1.widened,
            Some(hidden.sides),
            shown.sides,
            shown.sides,
            w1.widths,
        );
        assert_eq!(w2.widths[0], need);
        // Stacked before: stacked again.
        let stacked = two(Some(pair.arranged(Arrange::Stacked)), None);
        let again = files_click(files_click(stacked));
        assert_eq!(
            again.sides.left.map(PanelMode::arrange),
            Some(Arrange::Stacked)
        );
    }

    #[test]
    fn letting_the_files_icon_go_outside_every_zone_opens_no_window() {
        use View::LocalFiles;
        // Server below the bookmarks, This computer on the right, History hidden.
        let s = two(
            Some(PanelMode::pair(Bookmarks, Files)),
            Some(PanelMode::LOCAL_FILES),
        );
        let w = files_place(s, Zone::OwnWindow);
        assert_eq!(w, s);
        assert_eq!(w.floats, Floats::NONE);
        // "Own windows" in its menu: the docked ones only (History stays hidden).
        let m = files_choose(s, Choice::OwnWindow);
        assert!(m.floats.holds(Files) && m.floats.holds(LocalFiles));
        assert!(!m.present(Transfers), "{m:?}");
        assert_eq!(m.sides.left, Some(PanelMode::BOOKMARKS));
        // All hidden: nothing to put in a window, not offered.
        let h = files_click(s);
        assert_eq!(files_choose(h, Choice::OwnWindow), h);
        assert!(!files_menu_choices(h).contains(&Choice::OwnWindow));
    }

    #[test]
    fn the_history_action_hides_only_its_place_and_the_count_never_hides() {
        // History drawn on the left, Server on the right: only History's place goes.
        let s = two(
            Some(PanelMode::pair(Bookmarks, Transfers)),
            Some(PanelMode::FILES),
        );
        let h = history_toggle(s);
        assert!(h.open);
        assert_eq!(h.sides.left, Some(PanelMode::BOOKMARKS));
        assert_eq!(h.sides.right, Some(PanelMode::FILES), "Server stays");
        // The status bar's count: brings History up, never hides it.
        assert_eq!(history_show(s), s);
        let shown = history_show(h);
        assert!(shown.is_shown(Transfers));
        assert_eq!(history_show(shown), shown);
        // History a tab that is not drawn: it is drawn (nothing else was hidden).
        let tab = two(
            Some(PanelMode::BOOKMARKS),
            Some(PanelMode::FILES.with_tab(Files, Transfers).activate(Files)),
        );
        assert!(!tab.is_shown(Transfers));
        for f in [history_toggle, history_show] {
            let o = f(tab);
            assert!(o.is_shown(Transfers), "{o:?}");
            assert_eq!(o.sides.right.map(|m| m.tabs(Transfers).len()), Some(2));
            assert_eq!(o.sides.left, Some(PanelMode::BOOKMARKS));
            whole(o);
        }
    }

    #[test]
    fn the_files_icon_and_history_leave_the_windows_of_file_views_open() {
        let s = two(Some(PanelMode::BOOKMARKS), Some(PanelMode::FILES))
            .own_window(View::LocalFiles)
            .own_window(Transfers);
        let h = files_click(s);
        let b = files_click(h);
        for st in [
            h,
            b,
            history_toggle(b),
            history_show(h),
            files_place(s, Zone::Edge(Side::Left)),
            files_place(s, Zone::OwnWindow),
        ] {
            assert_eq!(st.floats, s.floats, "{st:?}");
        }
    }

    // ------------------------------------------------------------ the bottom dock (step 5)

    /// `s` with `bottom` along the bottom (made whole, as a layout read back is), remembered
    /// where it is.
    fn with_bottom(s: RailState, bottom: Option<PanelMode>) -> RailState {
        let sides = Sides { bottom, ..s.sides }.normalized();
        RailState {
            sides,
            last: s.last.record(sides),
            ..s
        }
    }

    #[test]
    fn any_view_docks_along_the_bottom_from_every_source() {
        use View::LocalFiles;
        let starts = [
            two(Some(PanelMode::BOOKMARKS), None),
            two(Some(browser_tabs()), Some(PanelMode::QUICK_COMMANDS)),
            rs(PanelMode::BOOKMARKS_FILES, false),
            two(Some(PanelMode::BOOKMARKS), None).own_window(Transfers),
            with_bottom(
                two(Some(PanelMode::BOOKMARKS), None),
                Some(PanelMode::QUICK_COMMANDS),
            ),
        ];
        for s in starts {
            for v in View::RAIL {
                // The band along the bottom: a rail icon, a panel tab (the same drag) or a view
                // in its own window.
                let d = place(s, v, Zone::Edge(Side::Bottom));
                whole(d);
                assert_eq!(d.sides.side_of(v), Some(Side::Bottom), "{v:?} {s:?}");
                assert!(d.is_shown(v) && d.open, "{v:?} drawn");
                assert!(!d.floats.holds(v), "{v:?} left its window");
                // The view's own menu: Dock bottom, alone there.
                let m = choose(s, v, Choice::Dock(Side::Bottom));
                whole(m);
                assert_eq!(m.sides.bottom.map(PanelMode::first), Some(v), "{v:?}");
                assert_eq!(m.sides.bottom.and_then(PanelMode::second), None, "{v:?}");
                if !m.same(s) {
                    assert!(menu_choices(s, v).contains(&Choice::Dock(Side::Bottom)));
                }
            }
            // The Files icon: the file views as one place along the bottom (drag or menu).
            for f in [
                files_place(s, Zone::Edge(Side::Bottom)),
                files_choose(s, Choice::Dock(Side::Bottom)),
            ] {
                whole(f);
                for v in [LocalFiles, Files, Transfers] {
                    if !s.floats.holds(v) {
                        assert_eq!(f.sides.side_of(v), Some(Side::Bottom), "{v:?} {s:?}");
                    }
                }
                assert!(f.open);
            }
        }
        // Already alone along the bottom: the menu does not offer it again.
        let s = with_bottom(two(None, None), Some(PanelMode::QUICK_COMMANDS));
        assert!(!menu_choices(s, QuickCommands).contains(&Choice::Dock(Side::Bottom)));
        assert!(files_menu_choices(two(None, None)).contains(&Choice::Dock(Side::Bottom)));
    }

    #[test]
    fn the_bottom_band_adds_a_second_place_beside_and_never_a_third() {
        let s = with_bottom(two(None, None), Some(PanelMode::BOOKMARKS));
        assert!(edge_adds(s, Side::Bottom, QuickCommands));
        let d = place(s, QuickCommands, Zone::Edge(Side::Bottom));
        let m = d.sides.bottom.expect("bottom");
        // Added at the right end, the two side by side.
        assert_eq!((m.first(), m.second()), (Bookmarks, Some(QuickCommands)));
        assert_eq!(m.arrange(), Arrange::SideBySide);
        // A third view: the second place gives way (two at most).
        let t = place(d, Transfers, Zone::Edge(Side::Bottom));
        whole(t);
        let m = t.sides.bottom.expect("bottom");
        assert_eq!((m.first(), m.second()), (Bookmarks, Some(Transfers)));
        assert_eq!(t.sides.side_of(QuickCommands), None, "gave way: hidden");
        // The quarters of a place there: beside it, on that side, the other place giving way.
        for (z, want) in [
            (Zone::Left(Bookmarks), (Files, Bookmarks)),
            (Zone::Right(Bookmarks), (Bookmarks, Files)),
            (Zone::Left(QuickCommands), (Files, QuickCommands)),
            (Zone::Right(QuickCommands), (QuickCommands, Files)),
        ] {
            let p = place(d, Files, z);
            whole(p);
            let m = p.sides.bottom.expect("bottom");
            assert_eq!((m.first(), m.second()), (want.0, Some(want.1)), "{z:?}");
            assert_eq!(m.arrange(), Arrange::SideBySide, "{z:?}");
        }
        // The upper and lower quarters are not offered there (`bottom_columns`); a stack asked
        // for anyway (the menu's Stack with) still sits side by side.
        let p = place(d, Files, Zone::Below(Bookmarks));
        whole(p);
        assert_eq!(
            p.sides.bottom.map(PanelMode::arrange),
            Some(Arrange::SideBySide)
        );
        // The middle: a tab within the family, else in that place instead.
        let tab = place(d, Recent, Zone::Middle(Bookmarks));
        whole(tab);
        let m = tab.sides.bottom.expect("bottom");
        assert_eq!(m.tabs(Recent), vec![Bookmarks, Recent]);
        assert_eq!(
            m.arrange(),
            Arrange::SideBySide,
            "the two places stay beside"
        );
        let rep = place(d, Transfers, Zone::Middle(QuickCommands));
        whole(rep);
        let m = rep.sides.bottom.expect("bottom");
        assert_eq!((m.first(), m.second()), (Bookmarks, Some(Transfers)));
        assert!(!rep.sides.holds(QuickCommands));
    }

    #[test]
    fn the_bottom_dock_offers_no_stacking_quarters() {
        let m = PanelMode::pair(Bookmarks, QuickCommands).arranged(Arrange::SideBySide);
        let cols = bottom_columns(even_columns(Some(m)));
        assert_eq!(cols.len(), 2, "a column per place");
        for (_, bands) in &cols {
            assert!(
                bands
                    .iter()
                    .all(|(z, _)| !matches!(z, Some(Zone::Above(_) | Zone::Below(_)))),
                "{bands:?}"
            );
            // One band for the whole middle of the place.
            assert_eq!(bands.len(), 1, "{bands:?}");
        }
        // Left and right quarters still put a view beside; the middle is the place itself.
        assert_eq!(
            zone_in_columns(&cols, 0.05, 0.1),
            Some(Some(Zone::Left(Bookmarks)))
        );
        assert_eq!(
            zone_in_columns(&cols, 0.25, 0.05),
            Some(Some(Zone::Middle(Bookmarks)))
        );
        assert_eq!(
            zone_in_columns(&cols, 0.75, 0.95),
            Some(Some(Zone::Middle(QuickCommands)))
        );
        assert_eq!(
            zone_in_columns(&cols, 0.99, 0.5),
            Some(Some(Zone::Right(QuickCommands)))
        );
        // A tab row stays a gap that takes no drop.
        let gap = vec![(0.5, vec![(None, 24.0), (Some(Zone::Above(Files)), 10.0)])];
        assert_eq!(
            bottom_columns(gap),
            vec![(0.5, vec![(None, 24.0), (Some(Zone::Middle(Files)), 10.0)])]
        );
    }

    #[test]
    fn a_click_hides_and_brings_back_a_view_along_the_bottom() {
        let s = with_bottom(
            two(Some(PanelMode::BOOKMARKS), None),
            Some(PanelMode::QUICK_COMMANDS),
        );
        // Alone along the bottom: a click hides it, the left side stays.
        let h = click(s, QuickCommands);
        whole(h);
        assert_eq!(h.sides.bottom, None);
        assert_eq!(h.sides.left, Some(PanelMode::BOOKMARKS));
        assert!(h.open);
        // The next click brings it back where it was last: along the bottom.
        let b = click(h, QuickCommands);
        assert_eq!(b.sides.bottom, Some(PanelMode::QUICK_COMMANDS));
        assert_eq!(b.sides.left, Some(PanelMode::BOOKMARKS));
        // The only view on screen: the sides (the bottom with them) collapse and keep it.
        let only = with_bottom(two(None, None), Some(PanelMode::QUICK_COMMANDS));
        let c = click(only, QuickCommands);
        assert!(!c.open);
        assert_eq!(c.sides.bottom, Some(PanelMode::QUICK_COMMANDS));
        // Its icon opens them again as they were.
        let o = click(c, QuickCommands);
        assert!(o.open);
        assert_eq!(o.sides.bottom, Some(PanelMode::QUICK_COMMANDS));
        // Hide from the menu, and the tab's x: the same.
        assert_eq!(choose(s, QuickCommands, Choice::Hide).sides.bottom, None);
        // A view moved from the bottom to a side leaves the bottom; and back.
        let l = place(s, QuickCommands, Zone::Edge(Side::Right));
        whole(l);
        assert_eq!(l.sides.bottom, None);
        assert_eq!(l.sides.right, Some(PanelMode::QUICK_COMMANDS));
        assert_eq!(l.last.get(QuickCommands), Side::Right);
        let back = place(l, QuickCommands, Zone::Edge(Side::Bottom));
        assert_eq!(back.sides.right, None);
        assert_eq!(back.sides.bottom, Some(PanelMode::QUICK_COMMANDS));
        // Bookmarks and Recent never sit apart, also along the bottom (as on the sides).
        let s = two(Some(PanelMode::pair(Bookmarks, Recent)), None);
        let d = place(s, Recent, Zone::Edge(Side::Bottom));
        whole(d);
        assert_eq!(d.sides.bottom, Some(PanelMode::RECENT));
        assert_eq!(d.sides.left, None);
    }

    #[test]
    fn the_files_icon_goes_to_the_bottom_and_comes_back_there() {
        use View::LocalFiles;
        let s = two(Some(PanelMode::BOOKMARKS), None);
        let d = files_place(s, Zone::Edge(Side::Bottom));
        whole(d);
        let m = d.sides.bottom.expect("bottom");
        assert_eq!(m.tabs(m.first()), vec![LocalFiles, Files, Transfers]);
        assert_eq!(d.sides.left, Some(PanelMode::BOOKMARKS));
        assert!(files_docked(d));
        // A click hides them (Bookmarks stays) and the next brings them back along the bottom,
        // with the tab that was drawn.
        let d = select_tab(d, Transfers);
        let h = files_click(d);
        whole(h);
        assert_eq!(h.sides.bottom, None);
        assert!(h.open);
        let back = files_click(h);
        whole(back);
        assert_eq!(back.sides.bottom, d.sides.bottom);
        assert!(back.sides.bottom.is_some_and(|m| m.shows(Transfers)));
        // The History action brings them back the same way.
        assert_eq!(history_show(h).sides.bottom, d.sides.bottom);
        // Two file places along the bottom, side by side: they come back side by side.
        let two_places = with_bottom(
            two(Some(PanelMode::BOOKMARKS), None),
            Some(PanelMode::pair(LocalFiles, Files).arranged(Arrange::SideBySide)),
        );
        let back = files_click(files_click(two_places));
        whole(back);
        let m = back.sides.bottom.expect("bottom");
        assert_eq!(
            (m.first(), m.second(), m.arrange()),
            (LocalFiles, Some(Files), Arrange::SideBySide)
        );
        // History, in no place before, stays hidden: exactly what was on screen.
        assert_eq!(m.tabs(LocalFiles), vec![LocalFiles]);
        // Moved to the left side: off the bottom (and a later click brings them back there).
        let l = files_place(d, Zone::Edge(Side::Left));
        whole(l);
        assert_eq!(l.sides.bottom, None);
        assert!(l.sides.left.is_some_and(|m| m.holds(LocalFiles)));
        let again = files_click(files_click(l));
        assert_eq!(again.sides, l.sides);
        // A middle drop on a place along the bottom gathers them there.
        let q = with_bottom(two(None, None), Some(PanelMode::QUICK_COMMANDS));
        let g = files_place(q, Zone::Right(QuickCommands));
        whole(g);
        let m = g.sides.bottom.expect("bottom");
        assert_eq!(m.first(), QuickCommands);
        assert!(m.second().is_some_and(|v| v.family() == Family::Files));
        assert_eq!(m.arrange(), Arrange::SideBySide);
        // The band adds them at the right end; an empty bottom takes them alone.
        assert!(files_edge_adds(q, Side::Bottom));
        assert!(!files_edge_adds(two(None, None), Side::Bottom));
    }

    #[test]
    fn the_bottom_dock_is_saved_and_older_layouts_load_with_nothing_there() {
        use View::LocalFiles;
        // Round trip: the bottom's places, tabs and split.
        let sides = Sides {
            left: Some(PanelMode::BOOKMARKS),
            right: None,
            bottom: Some(
                browser_tabs()
                    .beside(Files, QuickCommands, false)
                    .arranged(Arrange::SideBySide),
            ),
        };
        let d = Docking {
            sides,
            bottom_beside_split: 0.3,
            ..Docking::default()
        };
        let w = written(d);
        assert!(w.contains_key(keys::BOTTOM_VIEWS));
        let back = read_back(&w);
        assert_eq!(back.sides, sides);
        assert!((back.bottom_beside_split - 0.3).abs() < 1e-6);
        // Nothing along the bottom is written as an empty list and read back as nothing.
        let none = read_back(&written(Docking::default()));
        assert_eq!(none.sides.bottom, None);
        // An older layout (no bottom keys at all): nothing along the bottom, the rest as before.
        let old = Docking::from_settings(
            |k| match k {
                k if k == keys::VIEWS => Some("bookmarks,files".to_string()),
                k if k == keys::RIGHT_VIEWS => Some("quick_commands".to_string()),
                _ => None,
            },
            |_| None,
        );
        assert_eq!(old.sides.bottom, None);
        assert_eq!(old.sides.left, Some(PanelMode::BOOKMARKS_FILES));
        assert_eq!(old.sides.right, Some(PanelMode::QUICK_COMMANDS));
        // A view listed on a side and along the bottom (an edit by hand) stays on the side;
        // Recent goes with Bookmarks; two places there are side by side whatever was written.
        let read = |bottom: &str| {
            Docking::from_settings(
                |k| match k {
                    k if k == keys::VIEWS => Some("bookmarks".to_string()),
                    k if k == keys::RIGHT_VIEWS => Some("files".to_string()),
                    k if k == keys::BOTTOM_VIEWS => Some(bottom.to_string()),
                    _ => None,
                },
                |_| None,
            )
            .sides
            .bottom
        };
        assert_eq!(
            read("files,quick_commands"),
            Some(PanelMode::QUICK_COMMANDS)
        );
        assert_eq!(read("recent"), None);
        assert_eq!(read("zzz"), None);
        assert_eq!(
            read("local_files,quick_commands").map(PanelMode::arrange),
            Some(Arrange::SideBySide)
        );
        // A view in its own window is not along the bottom.
        let f = Docking::from_settings(
            |k| match k {
                k if k == keys::BOTTOM_VIEWS => Some("local_files".to_string()),
                k if k == keys::VIEW_WINDOWS => Some("local_files".to_string()),
                _ => None,
            },
            |_| None,
        );
        assert_eq!(f.sides.bottom, None);
        assert!(f.floats.holds(LocalFiles));
        // The pair's preference for the sides is not taken from the bottom (always beside).
        let pair = Docking {
            sides: Sides {
                bottom: Some(PanelMode::BOTH_BROWSERS.arranged(Arrange::SideBySide)),
                ..Sides::EMPTY
            },
            pair_arrange: Arrange::Stacked,
            ..Docking::default()
        };
        assert_eq!(pair.with_pair_of(pair.sides).pair_arrange, Arrange::Stacked);
    }

    #[test]
    fn the_bottom_height_fits_the_window_and_is_kept_for_a_taller_one() {
        // The user's height while it fits.
        assert_eq!(bottom_height(300.0, 800.0), 300.0);
        // Never under the least height while the window has room...
        assert_eq!(bottom_height(50.0, 800.0), BOTTOM_MIN_H);
        // ...and never more than leaves the terminal its share above.
        assert_eq!(bottom_height(700.0, 800.0), 800.0 - BOTTOM_KEEP_ABOVE);
        // A window too short for both: what is left, down to nothing.
        assert_eq!(bottom_height(240.0, 200.0), 40.0);
        assert_eq!(bottom_height(240.0, 100.0), 0.0);
        assert_eq!(bottom_height(f32::NAN, 800.0), BOTTOM_DEFAULT_H);
        assert_eq!(bottom_height(240.0, f32::NAN), 0.0);
        // The stored value is not changed by drawing: a taller window gets it back.
        let stored = 500.0;
        assert!(bottom_height(stored, 400.0) < stored);
        assert_eq!(bottom_height(stored, 1200.0), stored);
        // The grip: what is below the pointer, between the least height and the cap.
        assert_eq!(bottom_height_at(500.0, 800.0, 760.0), 300.0);
        assert_eq!(bottom_height_at(790.0, 800.0, 760.0), BOTTOM_MIN_H);
        assert_eq!(
            bottom_height_at(0.0, 800.0, 760.0),
            760.0 - BOTTOM_KEEP_ABOVE
        );
        assert_eq!(bottom_height_at(0.0, 800.0, 100.0), BOTTOM_MIN_H);
        assert_eq!(bottom_height_at(f32::NAN, 800.0, 760.0), BOTTOM_DEFAULT_H);
        // Read from the settings: a number, at least the least height.
        assert_eq!(stored_bottom_height(300.0), Some(300.0));
        assert_eq!(stored_bottom_height(10.0), Some(BOTTOM_MIN_H));
        assert_eq!(stored_bottom_height(f64::NAN), None);
        assert_eq!(stored_bottom_height(-5.0), None);
    }

    /// The owner's layout: a toolbar attached left or right runs the body's whole height, and
    /// the bottom dock sits between it and the other edge. With the toolbar at the top or the
    /// bottom, or floating, the dock keeps the whole width. Its height no longer depends on the
    /// toolbar's length (it is not above the dock).
    #[test]
    fn the_bottom_dock_runs_between_a_side_toolbar_and_the_other_edge() {
        use crate::rail_place::{Edge, Place, insets};
        let w = 1000.0;
        for labels in [false, true] {
            let t = crate::rail_place::thickness(crate::rail_place::Orientation::Vertical, labels);
            let l = insets(Place::Attached(Edge::Left), labels);
            assert_eq!(
                bottom_span(w, l.left, l.right),
                (t, w),
                "left, labels {labels}"
            );
            let r = insets(Place::Attached(Edge::Right), labels);
            assert_eq!(
                bottom_span(w, r.left, r.right),
                (0.0, w - t),
                "right, labels {labels}"
            );
            for place in [
                Place::Attached(Edge::Top),
                Place::Attached(Edge::Bottom),
                Place::Floating,
            ] {
                let i = insets(place, labels);
                assert_eq!(bottom_span(w, i.left, i.right), (0.0, w), "{place:?}");
            }
        }
        // A window narrower than the toolbar, or nonsense: never inverted.
        assert_eq!(bottom_span(20.0, 38.0, 0.0), (20.0, 20.0));
        assert_eq!(bottom_span(100.0, 60.0, 60.0), (60.0, 60.0));
        assert_eq!(bottom_span(f32::NAN, 38.0, 0.0), (0.0, 0.0));
        assert_eq!(bottom_span(1000.0, f32::NAN, -5.0), (0.0, 1000.0));
        // The labelled toolbar is longer than what the dock leaves above it: the dock's height
        // still only keeps the terminal's share (the toolbar is beside it, not above).
        let labelled = crate::rail_place::length(
            crate::rail_place::Orientation::Vertical,
            true,
            &crate::rail_window::names(),
        );
        assert!(labelled > BOTTOM_KEEP_ABOVE, "{labelled}");
        assert_eq!(bottom_height(700.0, 800.0), 800.0 - BOTTOM_KEEP_ABOVE);
        assert_eq!(
            bottom_height_at(0.0, 800.0, 760.0),
            760.0 - BOTTOM_KEEP_ABOVE
        );
    }

    /// Review hardening: before a side is first drawn its plan used the window's height less
    /// the tab bar, the toolbars and the dock's body, so it counted the status bar and the
    /// dock's grip as the side's. Now: the body (the status bar already left out) less a top or
    /// bottom toolbar and the dock with its grip.
    #[test]
    fn a_side_is_planned_at_the_body_less_the_toolbar_and_the_dock_with_its_grip() {
        let grip = crate::ui::split::GRIP_WIDTH;
        // No dock, no toolbar across: the whole body.
        assert_eq!(side_height(560.0, 0.0, 0.0), 560.0);
        // A toolbar attached at the top or the bottom (38 px) and a 240 px dock with its grip.
        assert_eq!(
            side_height(560.0, 38.0, 240.0 + grip),
            560.0 - 38.0 - 240.0 - grip
        );
        // Never below 0, and nonsense counts as 0.
        assert_eq!(side_height(100.0, 38.0, 240.0), 0.0);
        assert_eq!(side_height(f32::NAN, 0.0, 0.0), 0.0);
        assert_eq!(side_height(560.0, f32::NAN, -5.0), 560.0);
    }

    #[test]
    fn the_bottom_band_runs_between_the_side_strips_along_the_body_bottom() {
        // A body row from x 38 to 1000, ending at y 700; no side drawn.
        let span = bottom_band_span(38.0, 1000.0, 0.0, 0.0);
        assert_eq!(span, Some((38.0 + EDGE_STRIP, 1000.0 - EDGE_STRIP)));
        assert!(bottom_band_at(500.0, 690.0, span, 700.0));
        assert!(bottom_band_at(500.0, 700.0 - BOTTOM_BAND, span, 700.0));
        assert!(!bottom_band_at(
            500.0,
            700.0 - BOTTOM_BAND - 1.0,
            span,
            700.0
        ));
        assert!(!bottom_band_at(500.0, 700.0, span, 700.0));
        // The corners are the side strips'.
        assert!(!bottom_band_at(40.0, 690.0, span, 700.0));
        assert!(!bottom_band_at(990.0, 690.0, span, 700.0));
        assert!(!bottom_band_at(f32::NAN, 690.0, span, 700.0));
        // Review finding: the band covered the bottom 56 px of both sides. With the sides drawn
        // it runs under the terminal area only, and is thin.
        let span = bottom_band_span(38.0, 1000.0, 260.0, 300.0);
        assert_eq!(span, Some((298.0, 700.0)));
        assert!(
            !bottom_band_at(200.0, 690.0, span, 700.0),
            "the left side's"
        );
        assert!(
            !bottom_band_at(800.0, 690.0, span, 700.0),
            "the right side's"
        );
        assert!(bottom_band_at(500.0, 690.0, span, 700.0));
        const { assert!(BOTTOM_BAND <= 24.0) };
        // No terminal area left between the sides: no band.
        assert_eq!(bottom_band_span(38.0, 590.0, 260.0, 300.0), None);
        assert!(!bottom_band_at(400.0, 690.0, None, 700.0));
    }

    /// Review finding: along the bottom a pair drawn stacked in a narrow window was told to widen
    /// the side, and the arrangement action said they always sit side by side.
    #[test]
    fn the_bottom_tells_to_widen_the_window_when_its_pair_is_stacked() {
        assert!(stacked_note(Side::Bottom).1.contains("widen the window"));
        assert!(!stacked_note(Side::Bottom).1.contains("inner edge"));
        for side in Side::BOTH {
            assert_eq!(stacked_note(side), notes::STACKED);
        }
        assert!(bottom_arrange_toast(true).contains("Until then they are stacked"));
        assert!(bottom_arrange_toast(false).contains("always"));
        // A narrow bottom pair is drawn stacked, as the note says.
        let pair = Sides {
            bottom: Some(PanelMode::pair(View::LocalFiles, Files)),
            ..Sides::EMPTY
        }
        .normalized()
        .bottom
        .expect("bottom");
        let p = plan(&DockInput {
            width: 300.0,
            height: BOTTOM_DEFAULT_H,
            ..input((300.0, 720.0), pair)
        });
        assert!(p.side_by_side_refused);
    }

    #[test]
    fn one_strip_runs_under_the_two_lists_only_when_they_sit_side_by_side() {
        use View::LocalFiles;
        let pair = PanelMode::pair(LocalFiles, Files);
        let plan_of = |mode: PanelMode, width: f32, height: f32| {
            plan(&DockInput {
                width,
                height,
                ..input((1280.0, 720.0), mode)
            })
        };
        // On a side, side by side as the browser pair: one strip under both.
        let sbs = plan_of(pair.arranged(Arrange::SideBySide), 400.0, 690.0);
        assert!(sbs.side_by_side);
        assert_eq!(strips_for(&sbs), StripsAt::Merged);
        // Along the bottom (always side by side, the whole window wide): one strip.
        let bottom = Sides {
            bottom: Some(pair),
            ..Sides::EMPTY
        }
        .normalized()
        .bottom
        .expect("bottom");
        assert_eq!(
            strips_for(&plan_of(bottom, 1280.0, BOTTOM_DEFAULT_H)),
            StripsAt::Merged
        );
        // Stacked: a strip under each list.
        assert_eq!(strips_for(&plan_of(pair, 260.0, 690.0)), StripsAt::Each);
        // Side by side chosen on a side too narrow for it (drawn stacked): each its own.
        let narrow = plan_of(pair.arranged(Arrange::SideBySide), 260.0, 690.0);
        assert!(narrow.side_by_side_refused);
        assert_eq!(strips_for(&narrow), StripsAt::Each);
        // Stacked in a side too short for both (one at a time): the one shown has its own.
        assert_eq!(strips_for(&plan_of(pair, 260.0, 200.0)), StripsAt::Each);
        // One list alone, or the two apart (each on its own side): each its own.
        assert_eq!(
            strips_for(&plan_of(PanelMode::LOCAL_FILES, 260.0, 690.0)),
            StripsAt::Each
        );
        assert_eq!(
            strips_for(&plan_of(PanelMode::FILES, 1280.0, BOTTOM_DEFAULT_H)),
            StripsAt::Each
        );
        // As tabs of one place, one drawn at a time: each its own.
        assert_eq!(
            strips_for(&plan_of(browser_tabs(), 400.0, 690.0)),
            StripsAt::Each
        );
    }

    /// The shortcuts and reveals know the bottom: Quick commands comes and goes along the
    /// bottom when that is where it was last, the bookmark shortcut brings the list up beside the
    /// bottom's browser, and the Server reveal joins This computer there side by side (never
    /// stacked, whatever the pair's own preference).
    #[test]
    fn the_shortcuts_and_reveals_use_the_bottom_dock() {
        use View::LocalFiles;
        // Quick commands, last along the bottom, hidden: the shortcut brings it back there.
        let s = with_bottom(
            two(Some(PanelMode::BOOKMARKS), None),
            Some(PanelMode::QUICK_COMMANDS),
        )
        .hide(View::QuickCommands);
        whole(s);
        assert_eq!(s.sides.bottom, None);
        let (up, prev) = quick_toggle(s, s.sides, QuickBack::Empty);
        whole(up);
        assert_eq!(up.sides.bottom, Some(PanelMode::QUICK_COMMANDS));
        assert_eq!(up.sides.left, Some(PanelMode::BOOKMARKS));
        let (down, _) = quick_toggle(up, s.sides, prev);
        whole(down);
        assert_eq!(down.sides.bottom, None, "and hides it again");
        assert_eq!(down.sides.left, Some(PanelMode::BOOKMARKS));

        // The bookmark list, hidden, last along the bottom where Server is: it comes up beside
        // Server there (last on the left: alone on the left, as before).
        let sides = Sides {
            bottom: Some(PanelMode::FILES),
            ..Sides::EMPTY
        }
        .normalized();
        let (side, mode) = with_bookmarks(sides, Side::Bottom).expect("not shown");
        assert_eq!(side, Side::Bottom);
        let after = sides.put(side, mode);
        let b = after.bottom.expect("bottom");
        assert!(b.shows(View::Bookmarks) && b.shows(Files), "{b:?}");
        assert_eq!(b.arrange(), Arrange::SideBySide);
        assert_eq!(after.left, None);
        assert_eq!(
            with_bookmarks(sides, Side::Left),
            Some((Side::Left, PanelMode::BOOKMARKS))
        );

        // The Server reveal, Server last along the bottom where This computer is: the two side
        // by side there, even with the pair's preference stacked.
        let mut d = dk(Sides {
            bottom: Some(PanelMode::LOCAL_FILES),
            ..Sides::EMPTY
        }
        .normalized());
        d.pair_arrange = Arrange::Stacked;
        let (next, _, _) = reveal_dock_files_state(d, Side::Bottom, true, false);
        let b = next.sides.bottom.expect("bottom");
        assert!(b.shows(LocalFiles) && b.shows(Files), "{b:?}");
        assert_eq!(b.arrange(), Arrange::SideBySide);
        assert_eq!(next.sides.left, None);
        assert_eq!(next.sides.right, None);

        // The status bar's running count: Server, a tab behind History along the bottom, comes
        // up there as the drawn tab (nothing moves to a side).
        let s = with_bottom(
            two(Some(PanelMode::BOOKMARKS), None),
            Some(
                PanelMode::FILES
                    .with_tab(Files, Transfers)
                    .activate(Transfers),
            ),
        );
        let o = file_view_show(s, Files);
        whole(o);
        assert!(o.is_shown(Files), "{o:?}");
        assert_eq!(o.sides.side_of(Files), Some(Side::Bottom));
        assert_eq!(o.sides.left, Some(PanelMode::BOOKMARKS));
        // Hidden while last along the bottom: it comes back there.
        let h = s.hide(Files).hide(Transfers);
        let o = file_view_show(h, Files);
        whole(o);
        assert_eq!(o.sides.side_of(Files), Some(Side::Bottom), "{o:?}");
    }

    /// Review finding: the status bar's running count brought up History, which hid the list
    /// whose strip shows the running transfer (History and Server tabs of one place). The count
    /// brings up that list: here Server is drawn after it.
    #[test]
    fn the_running_count_brings_up_the_list_that_shows_the_transfer() {
        let s = two(
            Some(PanelMode::BOOKMARKS),
            Some(
                PanelMode::FILES
                    .with_tab(Files, Transfers)
                    .activate(Transfers),
            ),
        );
        assert!(s.is_shown(Transfers) && !s.is_shown(Files));
        let o = file_view_show(s, Files);
        assert!(o.is_shown(Files), "{o:?}");
        assert!(!o.is_shown(Transfers));
        assert_eq!(o.sides.left, Some(PanelMode::BOOKMARKS));
        whole(o);
        // Shown already: nothing changes; in its own window: stays there.
        assert_eq!(file_view_show(o, Files), o);
        let w = s.own_window(Files);
        assert_eq!(file_view_show(w, Files), w);
        // This computer the same way.
        let l = file_view_show(s, View::LocalFiles);
        assert!(l.is_shown(View::LocalFiles), "{l:?}");
    }

    #[test]
    fn dock_focus_order_walks_left_bottom_right_and_skips_floated_folded_and_unfocusable() {
        let sides = Sides {
            left: Some(PanelMode::pair(View::Bookmarks, View::LocalFiles)),
            bottom: Some(PanelMode::alone(View::Transfers)),
            right: Some(PanelMode::pair(View::QuickCommands, View::Files)),
        };
        let mut inp = DockNavInput {
            sides,
            floats: Floats::NONE,
            sidebar_visible: true,
            bottom_drawn: true,
            left_plan: None,
            bottom_plan: None,
            right_plan: None,
            local_focusable: true,
            remote_focusable: true,
            transfers_focusable: true,
            ai_panel_visible: true,
            widgets_panel_visible: false,
            fleet_diff_visible: false,
        };
        let order = dock_focus_order(&inp);
        assert_eq!(
            order,
            vec![
                DockTarget::Terminal,
                DockTarget::View(Side::Left, View::Bookmarks),
                DockTarget::View(Side::Left, View::LocalFiles),
                DockTarget::View(Side::Bottom, View::Transfers),
                DockTarget::View(Side::Right, View::QuickCommands),
                DockTarget::View(Side::Right, View::Files),
                DockTarget::AiPanel,
            ]
        );

        // Next / prev wrap cleanly around the ring.
        assert_eq!(
            next_dock_target(&order, Some(DockTarget::Terminal), true),
            Some(DockTarget::View(Side::Left, View::Bookmarks))
        );
        assert_eq!(
            next_dock_target(&order, Some(DockTarget::AiPanel), true),
            Some(DockTarget::Terminal)
        );
        assert_eq!(
            next_dock_target(&order, Some(DockTarget::Terminal), false),
            Some(DockTarget::AiPanel)
        );
        assert_eq!(
            next_dock_target(&order, None, true),
            Some(DockTarget::Terminal)
        );
        assert_eq!(
            next_dock_target(&order, None, false),
            Some(DockTarget::AiPanel)
        );

        // Floated view, hidden bottom dock, and unfocusable remote browser are all skipped.
        inp.floats = Floats::NONE.with(View::QuickCommands);
        inp.bottom_drawn = false;
        inp.remote_focusable = false;
        assert_eq!(
            dock_focus_order(&inp),
            vec![
                DockTarget::Terminal,
                DockTarget::View(Side::Left, View::Bookmarks),
                DockTarget::View(Side::Left, View::LocalFiles),
                DockTarget::AiPanel,
            ]
        );

        // A folded Part::Bar half is excluded from focus order.
        let folded_left = DockPlan {
            bookmarks: Part::Bar,
            files: Part::Shown(300.0),
            local: Part::Shown(260.0),
            remote: Part::Hidden,
            local_first: true,
            side_by_side: false,
            side_by_side_refused: false,
            files_body: 260.0,
            columns: None,
            column_heights: None,
        };
        inp.left_plan = Some(folded_left);
        assert_eq!(
            dock_focus_order(&inp),
            vec![
                DockTarget::Terminal,
                DockTarget::View(Side::Left, View::LocalFiles),
                DockTarget::AiPanel,
            ]
        );

        // Bookmarks + Recent drawn together deduplicate to one sidebar stop.
        let both_bm = DockNavInput {
            sides: Sides::left_only(PanelMode::pair(View::Bookmarks, View::Recent)),
            floats: Floats::NONE,
            sidebar_visible: true,
            bottom_drawn: false,
            left_plan: None,
            bottom_plan: None,
            right_plan: None,
            local_focusable: false,
            remote_focusable: false,
            transfers_focusable: false,
            ai_panel_visible: false,
            widgets_panel_visible: false,
            fleet_diff_visible: false,
        };
        assert_eq!(
            dock_focus_order(&both_bm),
            vec![
                DockTarget::Terminal,
                DockTarget::View(Side::Left, View::Bookmarks),
            ]
        );
    }

    #[test]
    fn cycle_place_tab_rotates_tabs_within_a_place_and_ignores_singletons() {
        let tabbed_files = PanelMode::alone(View::LocalFiles)
            .with_tab(View::LocalFiles, View::Files)
            .with_tab(View::LocalFiles, View::Transfers)
            .activate(View::LocalFiles);
        let sides = Sides {
            left: Some(PanelMode::alone(View::Bookmarks)),
            right: Some(tabbed_files),
            bottom: None,
        };

        // Singleton place cannot cycle.
        assert_eq!(cycle_place_tab(sides, View::Bookmarks, true), None);

        // Forward cycle: LocalFiles -> Files -> Transfers -> LocalFiles.
        let (s1, v1) = cycle_place_tab(sides, View::LocalFiles, true).expect("to Files");
        assert_eq!(v1, View::Files);
        assert!(s1.shows(View::Files));
        let (s2, v2) = cycle_place_tab(s1, View::Files, true).expect("to Transfers");
        assert_eq!(v2, View::Transfers);
        assert!(s2.shows(View::Transfers));
        let (s3, v3) = cycle_place_tab(s2, View::Transfers, true).expect("wrap to LocalFiles");
        assert_eq!(v3, View::LocalFiles);
        assert!(s3.shows(View::LocalFiles));

        // Backward cycle wraps in reverse.
        let (sb, vb) = cycle_place_tab(sides, View::LocalFiles, false).expect("back to Transfers");
        assert_eq!(vb, View::Transfers);
        assert!(sb.shows(View::Transfers));
    }

    #[test]
    fn dock_views_on_side_normalizes_recent_before_bookmarks_pair_to_bookmarks() {
        // Regression test: when `Recent` precedes `Bookmarks` in `PanelMode::pair`, both render in
        // `Sidebar` and `Root::current_dock_target` reports `View::Bookmarks`; `dock_views_on_side`
        // must emit `View::Bookmarks` so `next_dock_target` advances instead of restarting.
        let inp = DockNavInput {
            sides: Sides {
                left: Some(PanelMode::pair(View::Recent, View::Bookmarks)),
                bottom: None,
                right: Some(PanelMode::alone(View::QuickCommands)),
            },
            floats: Floats::NONE,
            sidebar_visible: true,
            bottom_drawn: true,
            left_plan: None,
            bottom_plan: None,
            right_plan: None,
            local_focusable: false,
            remote_focusable: false,
            transfers_focusable: false,
            ai_panel_visible: false,
            widgets_panel_visible: false,
            fleet_diff_visible: false,
        };
        let order = dock_focus_order(&inp);
        assert_eq!(
            order,
            vec![
                DockTarget::Terminal,
                DockTarget::View(Side::Left, View::Bookmarks),
                DockTarget::View(Side::Right, View::QuickCommands),
            ]
        );
        assert_eq!(
            next_dock_target(
                &order,
                Some(DockTarget::View(Side::Left, View::Bookmarks)),
                true
            ),
            Some(DockTarget::View(Side::Right, View::QuickCommands))
        );
    }

    #[test]
    fn transfers_is_folded_reflects_current_sides_without_stale_cache() {
        let folded_plan = plan(&DockInput {
            width: 260.0,
            height: 200.0,
            state: PanelState {
                mode: PanelMode::pair(View::Transfers, View::LocalFiles),
                ..PanelState::default()
            },
            bookmarks_content: 240.0,
            prefer_bookmarks: false,
            active: Which::Local,
            remote_extra: 0.0,
            local_extra: 0.0,
        });
        assert_eq!(folded_plan.bookmarks, Part::Bar);
        // Transfers paired with LocalFiles and folded to a bar: folded = true.
        let paired = Sides {
            left: Some(PanelMode::pair(View::Transfers, View::LocalFiles)),
            right: None,
            bottom: None,
        };
        assert!(transfers_is_folded(paired, Some(folded_plan)));
        // After switching tabs so Transfers is alone (no Files in mode): folded is immediately
        // false even if the previous DockPlan still had `bookmarks == Part::Bar`.
        let solo = Sides {
            left: Some(PanelMode::alone(View::Transfers)),
            right: None,
            bottom: None,
        };
        assert!(!transfers_is_folded(solo, Some(folded_plan)));
        // When Transfers is no longer drawn on any side: folded = false.
        let hidden = Sides {
            left: Some(PanelMode::alone(View::Bookmarks)),
            right: None,
            bottom: None,
        };
        assert!(!transfers_is_folded(hidden, Some(folded_plan)));
    }

    #[test]
    fn cycle_focusable_place_tab_skips_unfocusable_remote_files_tab() {
        let tabbed_files = PanelMode::alone(View::LocalFiles)
            .with_tab(View::LocalFiles, View::Files)
            .with_tab(View::LocalFiles, View::Transfers)
            .activate(View::LocalFiles);
        let sides = Sides {
            left: None,
            right: Some(tabbed_files),
            bottom: None,
        };
        let can_focus = |v: View| v != View::Files;
        // Forward from LocalFiles skips unfocusable Files and lands on Transfers.
        let (s1, v1) =
            cycle_focusable_place_tab(sides, View::LocalFiles, true, can_focus).expect("skip");
        assert_eq!(v1, View::Transfers);
        assert!(s1.shows(View::Transfers));
        // Backward from Transfers skips unfocusable Files and returns to LocalFiles.
        let (s2, v2) =
            cycle_focusable_place_tab(s1, View::Transfers, false, can_focus).expect("back");
        assert_eq!(v2, View::LocalFiles);
        assert!(s2.shows(View::LocalFiles));
        // When no other tab in the place is focusable, returns None (stay put instead of ejecting).
        let two_tabs = Sides {
            left: None,
            right: Some(
                PanelMode::alone(View::LocalFiles)
                    .with_tab(View::LocalFiles, View::Files)
                    .activate(View::LocalFiles),
            ),
            bottom: None,
        };
        assert_eq!(
            cycle_focusable_place_tab(two_tabs, View::LocalFiles, true, can_focus),
            None
        );
    }

    #[test]
    fn bottom_dock_focus_tracks_live_bottom_height_not_stale_render_flag() {
        let sides = Sides {
            left: None,
            bottom: Some(PanelMode::alone(View::QuickCommands)),
            right: None,
        };
        let short_room = BOTTOM_KEEP_ABOVE;
        let tall_room = BOTTOM_KEEP_ABOVE + BOTTOM_DEFAULT_H;
        let mk = |room: f32| DockNavInput {
            sides,
            floats: Floats::NONE,
            sidebar_visible: true,
            bottom_drawn: bottom_height(BOTTOM_DEFAULT_H, room) > 0.0,
            left_plan: None,
            bottom_plan: None,
            right_plan: None,
            local_focusable: false,
            remote_focusable: false,
            transfers_focusable: false,
            ai_panel_visible: false,
            widgets_panel_visible: false,
            fleet_diff_visible: false,
        };
        assert!(dock_views_on_side(&mk(short_room), Side::Bottom).is_empty());
        assert_eq!(
            dock_views_on_side(&mk(tall_room), Side::Bottom),
            vec![View::QuickCommands]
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
        let alone = Sides::left_only(PanelMode::alone(Transfers));
        let pair = Sides::left_only(PanelMode::pair(Files, Transfers));
        let right = Sides {
            left: Some(PanelMode::FILES),
            right: Some(PanelMode::alone(Transfers)),
            bottom: None,
        };
        // Needed: the panel is open, a side shows it, and it is not folded to a bar.
        assert!(transfers_panel_needed(true, alone, false));
        assert!(transfers_panel_needed(true, pair, false));
        assert!(transfers_panel_needed(true, right, false));
        // Collapsed panel, folded half, or another view: not needed (its refresh stops).
        assert!(!transfers_panel_needed(false, alone, false));
        assert!(!transfers_panel_needed(true, pair, true));
        let files = Sides::left_only(PanelMode::FILES);
        assert!(!transfers_panel_needed(true, files, false));
        assert!(!transfers_panel_needed(true, Sides::default(), false));
    }
}

#[cfg(test)]
mod side_by_side_kept_tests {
    //! The owner's report (rc.9): This computer and Server side by side on the right, the rail
    //! clicked around; the pair came back as one place with the two as tabs. File views taken
    //! off the sides by anything but the Files icon (another icon taking their side, an icon
    //! opening collapsed sides afresh, the History shortcut hiding part of them, a tab's x) were
    //! not remembered, and a settings reload of collapsed sides forgot what was: the Files icon
    //! then built its first-time place of tabs.
    use super::*;
    use View::{Bookmarks, Files, LocalFiles, QuickCommands, Recent, Transfers};

    #[derive(Clone, Copy, Debug)]
    enum Act {
        Icon(View),
        FilesIcon,
        /// The panel's own write read back (`Root::load_panel`).
        Reload,
        /// Ctrl+Shift+B: the sides collapse or open, keeping their views.
        Toggle,
        CloseTab(View),
        History,
        /// Server revealed for a file drop on a terminal (`Root::reveal_dock_files`): put on a
        /// side for now, nothing remembered or saved.
        Reveal,
    }

    fn reload(s: RailState) -> RailState {
        let d = Docking {
            sides: s.sides,
            ..Docking::default()
        };
        let w: std::collections::HashMap<&'static str, serde_json::Value> = d
            .to_settings()
            .into_iter()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect();
        let back = Docking::from_settings(
            |k| w.get(k).and_then(|v| v.as_str()).map(str::to_string),
            |k| w.get(k).and_then(|v| v.as_f64()),
        );
        RailState {
            sides: back.sides,
            last: s
                .last
                .after_load(s.sides, back.sides, None)
                .record(back.sides),
            ..s
        }
    }

    /// What `Root::apply_rail` makes of a rail transition: the state decided, `next.last`
    /// included (`Root::show_sides` runs `LastSides::moved` again, and `apply_rail` puts
    /// `next.last` back after it: a placement on purpose is recorded once).
    fn root_apply(_: RailState, next: RailState) -> RailState {
        next
    }

    /// A change recorded twice, as `Root::show_sides` does after a change that recorded itself:
    /// [`LastSides::moved`] again from the sides it had. Comes out the same.
    fn twice(s: RailState, next: RailState) -> RailState {
        if !next.open {
            return next;
        }
        RailState {
            last: next.last.moved(s.sides, next.sides, next.floats),
            ..next
        }
    }

    fn reveal(s: RailState) -> RailState {
        let panel = Docking {
            sides: s.sides,
            floats: s.floats,
            // The pair's own preference: the owner put them side by side.
            pair_arrange: Arrange::SideBySide,
            ..Docking::default()
        };
        let (next, _, _) = reveal_dock_files_state(panel, s.last.get(Files), s.open, false);
        RailState {
            sides: next.sides,
            open: true,
            last: s.last.moved(s.sides, next.sides, next.floats),
            floats: next.floats,
        }
    }

    fn step(s: RailState, a: Act) -> RailState {
        match a {
            Act::Icon(v) => twice(s, click(s, v)),
            Act::FilesIcon => twice(s, files_click(s)),
            Act::Reload => reload(s),
            Act::Toggle => RailState { open: !s.open, ..s },
            Act::CloseTab(v) => twice(s, close_tab(s, v)),
            Act::History => twice(s, history_toggle(s)),
            Act::Reveal => reveal(s),
        }
    }

    /// This computer and Server side by side on the right, History with This computer or on
    /// the left, the left side holding nothing or a view of each kind.
    fn starts() -> Vec<RailState> {
        let mut out = Vec::new();
        for left in [
            None,
            Some(PanelMode::BOOKMARKS),
            Some(PanelMode::RECENT),
            Some(PanelMode::alone(Transfers)),
            Some(PanelMode::pair(Bookmarks, Transfers)),
        ] {
            for history_right in [false, true] {
                let a = PanelMode::alone(LocalFiles);
                let a = if history_right {
                    a.with_tab(LocalFiles, Transfers).activate(LocalFiles)
                } else {
                    a
                };
                let right = a.next_to(LocalFiles, Files, false, Arrange::SideBySide);
                let left = if history_right {
                    left.and_then(|m| m.without(Transfers))
                } else {
                    left
                };
                let sides = Sides {
                    left,
                    right: Some(right),
                    bottom: None,
                };
                out.push(RailState {
                    sides,
                    open: true,
                    last: LastSides::default().record(sides),
                    floats: Floats::NONE,
                });
            }
        }
        // As the owner built it: the Files icon, then This computer's tab dragged to the right
        // edge, then Server's on its right quarter.
        let base = RailState {
            sides: Sides::default(),
            open: true,
            last: LastSides::default(),
            floats: Floats::NONE,
        };
        let s = files_click(base);
        let s = place(s, LocalFiles, Zone::Edge(Side::Right));
        out.push(place(s, Files, Zone::Right(LocalFiles)));
        out
    }

    /// Where the right side holds both browsers, they are two places side by side.
    fn pair_kept(s: RailState) -> bool {
        s.sides.right.is_none_or(|m| {
            !(m.holds(Files) && m.holds(LocalFiles))
                || (m.arrange() == Arrange::SideBySide && m.cell_of(Files) != m.cell_of(LocalFiles))
        })
    }

    /// The shortest sequence of `acts` (up to `depth`) after which the pair is lost.
    ///
    /// Breadth first over the states, each state expanded once: a step is a function of the
    /// state alone, so a state met again by a longer path has the successors it had when the
    /// shortest path reached it (with the most steps left), and expanding it again only repeats
    /// checks already made. Every state any sequence of up to `depth` steps can reach is still
    /// visited and checked, exactly the set that walking every sequence visits.
    fn first_loss(acts: &[Act], depth: usize) -> Option<String> {
        for s0 in starts() {
            assert_eq!(
                s0.sides.right.map(PanelMode::arrange),
                Some(Arrange::SideBySide),
                "{s0:?}"
            );
            let mut seen = std::collections::HashSet::from([s0]);
            let mut level = vec![(s0, Vec::<Act>::new())];
            for _ in 0..=depth {
                let mut next = Vec::new();
                for (s, path) in level {
                    whole(s);
                    if !pair_kept(s) {
                        return Some(format!("{path:?}\nstart {s0:?}\nnow {s:?}"));
                    }
                    for a in acts {
                        let n = step(s, *a);
                        if seen.insert(n) {
                            let mut p = path.clone();
                            p.push(*a);
                            next.push((n, p));
                        }
                    }
                }
                level = next;
            }
        }
        None
    }

    #[test]
    fn a_pair_side_by_side_survives_every_sequence_of_rail_clicks_and_reloads() {
        use Act::*;
        let sets: [(&str, &[Act], usize); 4] = [
            (
                "the bookmark icons, Quick commands, the Files icon, reloads, Ctrl+Shift+B",
                &[
                    Icon(Bookmarks),
                    Icon(Recent),
                    Icon(QuickCommands),
                    FilesIcon,
                    Reload,
                    Toggle,
                ],
                6,
            ),
            (
                "with History's tab closed and the History shortcut",
                &[
                    Icon(Bookmarks),
                    Icon(Recent),
                    FilesIcon,
                    Reload,
                    Toggle,
                    CloseTab(Transfers),
                    History,
                ],
                5,
            ),
            (
                "with the browsers' tabs closed",
                &[
                    Icon(Bookmarks),
                    FilesIcon,
                    Reload,
                    CloseTab(LocalFiles),
                    CloseTab(Files),
                    History,
                ],
                5,
            ),
            (
                "with Server revealed for a file drop",
                &[
                    Icon(Bookmarks),
                    FilesIcon,
                    Reveal,
                    History,
                    Reload,
                    CloseTab(LocalFiles),
                ],
                5,
            ),
        ];
        for (name, acts, depth) in sets {
            if let Some(lost) = first_loss(acts, depth) {
                panic!("{name}: lost after {lost}");
            }
        }
    }

    /// The right side holds This computer and Server in places of their own, side by side,
    /// This computer on the left (History, which the Files icon always brings, may be a tab).
    fn pair_beside(s: RailState) -> bool {
        s.sides.right.is_some_and(|m| {
            m.arrange() == Arrange::SideBySide
                && m.cell_of(LocalFiles) == Some(0)
                && m.cell_of(Files) == Some(1)
        })
    }

    fn pair_right(left: Option<PanelMode>) -> RailState {
        let right = PanelMode::pair(LocalFiles, Files).arranged(Arrange::SideBySide);
        let sides = Sides {
            left,
            right: Some(right),
            bottom: None,
        };
        RailState {
            sides,
            open: true,
            last: LastSides::default().record(sides),
            floats: Floats::NONE,
        }
    }

    #[test]
    fn the_files_icon_hiding_the_only_views_then_a_reload_keeps_their_places() {
        // The Files icon hides the only views on screen: the sides collapse and keep them. The
        // reload of that write records the collapsed sides; the Bookmarks icon opens the list
        // alone; the Files icon brings the pair back side by side, beside the list.
        let s = pair_right(None);
        let hidden = files_click(s);
        assert!(!hidden.open);
        let s = reload(hidden);
        let s = click(s, Bookmarks);
        assert_eq!(s.sides.right, None, "{s:?}");
        let back = files_click(s);
        assert!(pair_beside(back), "{back:?}");
        assert_eq!(back.sides.left, Some(PanelMode::BOOKMARKS));
    }

    #[test]
    fn an_icon_opening_collapsed_sides_afresh_keeps_the_file_places() {
        // Ctrl+Shift+B, then Recent's icon: Recent opens alone (what the collapsed sides kept
        // does not come back with it); the Files icon brings the pair back as it sat.
        let s = RailState {
            open: false,
            ..pair_right(Some(PanelMode::BOOKMARKS))
        };
        let s = click(s, Recent);
        assert_eq!(s.sides.left, Some(PanelMode::RECENT));
        assert_eq!(s.sides.right, None);
        let back = files_click(s);
        assert!(pair_beside(back), "{back:?}");
    }

    #[test]
    fn an_icon_taking_the_side_of_the_pair_keeps_its_places() {
        // Bookmarks docked on the right last: its icon takes the right side; the Files icon
        // brings the pair back beside each other (the list gives way).
        let s = pair_right(None);
        let s = RailState {
            last: s.last.record(Sides {
                left: None,
                right: Some(PanelMode::BOOKMARKS),
                bottom: None,
            }),
            ..s
        };
        let s = click(s, Bookmarks);
        assert_eq!(s.sides.right, Some(PanelMode::BOOKMARKS));
        let back = files_click(s);
        assert!(pair_beside(back), "{back:?}");
    }

    #[test]
    fn history_hiding_its_place_keeps_the_pair_for_the_next_history() {
        // History joins This computer's place (drawn), the shortcut hides that place (Server
        // stays), the next shortcut brings it back beside Server, side by side.
        let s = pair_right(None);
        let shown = history_toggle(s);
        let m = shown.sides.right.expect("right");
        assert!(
            m.shows(Transfers) && m.arrange() == Arrange::SideBySide,
            "{m:?}"
        );
        let hidden = history_toggle(shown);
        assert_eq!(hidden.sides.right, Some(PanelMode::alone(Files)));
        let back = history_toggle(hidden);
        assert_eq!(back.sides, shown.sides, "{back:?}");
        // The Files icon after it: hides Server too, then brings all of them back.
        let all = files_click(files_click(hidden));
        assert_eq!(
            all.sides.right.map(PanelMode::arrange),
            Some(Arrange::SideBySide)
        );
        assert_ne!(
            all.sides.right.and_then(|m| m.cell_of(Files)),
            all.sides.right.and_then(|m| m.cell_of(LocalFiles))
        );
    }

    #[test]
    fn a_closed_browser_tab_comes_back_to_its_own_place() {
        // This computer's x, then the Files icon twice (Server hidden, then all of them back):
        // This computer comes back in its own place beside Server, not as Server's tab.
        let s = close_tab(pair_right(None), LocalFiles);
        assert_eq!(s.sides.right, Some(PanelMode::alone(Files)));
        let back = files_click(files_click(s));
        let m = back.sides.right.expect("right");
        assert_eq!(m.arrange(), Arrange::SideBySide, "{m:?}");
        assert_ne!(m.cell_of(Files), m.cell_of(LocalFiles), "{m:?}");
    }

    /// Review finding: the app runs `LastSides::moved` twice for one rail change
    /// (`RailState::with`, then `Root::show_sides` from the sides it had). With Bookmarks on the
    /// left (the sides never collapse), This computer's x, then the Files icon: the second pass
    /// remembered Server alone, and the next click brought This computer back as Server's tab.
    #[test]
    fn the_memory_is_the_same_when_the_app_records_a_change_twice() {
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = twice(s, close_tab(s, LocalFiles));
        let hidden = twice(s, files_click(s));
        assert_eq!(hidden.sides.left, Some(PanelMode::BOOKMARKS));
        assert_eq!(hidden.sides.right, None);
        let once = files_click(s).last;
        assert_eq!(hidden.last, once, "recorded twice is recorded once");
        let back = twice(hidden, files_click(hidden));
        assert!(pair_beside(back), "{back:?}");
        // The same through History: its place hidden, then Server by the Files icon.
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = twice(s, history_toggle(s));
        let s = twice(s, history_toggle(s));
        let s = twice(s, files_click(s));
        let back = twice(s, files_click(s));
        assert!(pair_beside(back), "{back:?}");
    }

    /// Review finding: Server revealed for a file drop is put on a side without a record, so a
    /// remembered hidden Server is docked; the Files icon's next hide forgot This computer's
    /// place and the pair came back as tabs.
    #[test]
    fn server_revealed_while_hidden_keeps_the_pair() {
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = root_apply(s, files_click(s));
        assert_eq!(s.sides.right, None);
        let s = reveal(s);
        assert_eq!(s.sides.right, Some(PanelMode::FILES));
        let s = root_apply(s, files_click(s));
        let back = root_apply(s, files_click(s));
        assert!(pair_beside(back), "{back:?}");
        whole(back);
    }

    /// Second review finding: Server revealed while remembered hidden, then docked on the left
    /// (its tab dragged to the left edge): the memory still put it on the right, and the Files icon (hide, then show)
    /// took it off the left again to rebuild the old pair. A view moved on purpose wins.
    #[test]
    fn a_revealed_server_moved_on_purpose_stays_where_it_was_put() {
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = root_apply(s, files_click(s));
        let s = reveal(s);
        assert_eq!(s.sides.right, Some(PanelMode::FILES));
        let s = root_apply(s, place(s, Files, Zone::Edge(Side::Left)));
        assert_eq!(s.sides.side_of(Files), Some(Side::Left), "{s:?}");
        let s = root_apply(s, files_click(s));
        let back = root_apply(s, files_click(s));
        assert_eq!(back.sides.side_of(Files), Some(Side::Left), "{back:?}");
        whole(back);
    }

    /// One change that brings a hidden view back and takes another file view off ("Show local
    /// files" while This computer is remembered hidden): recorded twice, as the app does, it
    /// comes out the same as once.
    #[test]
    fn a_change_that_brings_one_back_and_hides_another_records_the_same_twice() {
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = root_apply(s, close_tab(s, LocalFiles));
        assert!(s.last.files.is_set());
        let once = local_instead(s);
        assert!(
            once.sides.holds(LocalFiles) && !once.sides.holds(Files),
            "{once:?}"
        );
        // The same sides changed by a side effect: recorded twice, the same as once.
        let by_side_effect = s.last.moved(s.sides, once.sides, once.floats);
        assert_eq!(
            by_side_effect.moved(s.sides, once.sides, once.floats),
            by_side_effect
        );
        // "Show local files" itself is a placement on purpose: what is on screen is the truth.
        assert!(!once.last.files.is_set(), "{once:?}");
        // And a reveal of Server while This computer is hidden, then This computer's x again.
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = root_apply(s, files_click(s));
        let s = reveal(s);
        let next = files_click(s);
        assert_eq!(twice(s, next).last, next.last);
    }

    /// A view put in its own window is not hidden: the Files icon leaves it there, and what it
    /// brings back never docks it again.
    #[test]
    fn a_file_view_in_its_own_window_stays_there() {
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = s.own_window(Files);
        let s = root_apply(s, files_click(s));
        assert!(!s.sides.holds(LocalFiles) && s.floats.holds(Files), "{s:?}");
        let back = root_apply(s, files_click(s));
        assert!(
            back.floats.holds(Files) && !back.sides.holds(Files),
            "{back:?}"
        );
        assert_eq!(
            back.sides.side_of(LocalFiles),
            Some(Side::Right),
            "{back:?}"
        );
        whole(back);
    }

    /// No view twice, Bookmarks and Recent on one side (as the rail tests check).
    fn whole(st: RailState) {
        for v in View::RAIL {
            let on = Side::ALL
                .into_iter()
                .filter(|sd| st.sides.get(*sd).is_some_and(|m| m.holds(v)))
                .count();
            assert!(on <= 1, "{v:?} twice: {st:?}");
            assert!(!(st.sides.holds(v) && st.floats.holds(v)), "{st:?}");
        }
    }

    // ------------------------------------------------ what was on screen comes back exactly
    //
    // The owner's decision: the Files icon's hide, then its show, brings back exactly what was
    // on screen at the hide (side by side as side by side, tabs as tabs with the same drawn
    // tab, only the file views that were docked). A file view placed on purpose ("Show local
    // files", a drag, a menu's Dock or Own window) makes what is on screen the truth: views
    // hidden before it are not merged in. Views hidden by side effects (an icon taking their
    // side, collapsed sides opened afresh, a tab's x, the History shortcut) still are.

    fn hide_then_show(s: RailState) -> (RailState, RailState) {
        assert!(files_docked(s), "{s:?}");
        let hid = root_apply(s, files_click(s));
        (hid, root_apply(hid, files_click(hid)))
    }

    fn with_sides(left: Option<PanelMode>, right: PanelMode) -> RailState {
        let sides = Sides {
            left,
            right: Some(right),
            bottom: None,
        };
        RailState {
            sides,
            open: true,
            last: LastSides::default().record(sides),
            floats: Floats::NONE,
        }
    }

    /// The coordinator's deviation: "Show local files" replaced Server; the Files icon's hide
    /// and show brought back the pair remembered from before, not This computer alone.
    #[test]
    fn show_local_files_then_the_files_icon_brings_back_this_computer_alone() {
        // The pair side by side, Server's menu "Show local files": This computer leaves its
        // place and takes Server's.
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = root_apply(s, local_instead(s));
        assert_eq!(s.sides.right, Some(PanelMode::LOCAL_FILES), "{s:?}");
        let (_, back) = hide_then_show(s);
        assert_eq!(back.sides, s.sides, "{back:?}");
        // This computer's x first, then "Show local files" on Server alone.
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = root_apply(s, close_tab(s, LocalFiles));
        let s = root_apply(s, local_instead(s));
        assert_eq!(s.sides.right, Some(PanelMode::LOCAL_FILES), "{s:?}");
        let (_, back) = hide_then_show(s);
        assert_eq!(back.sides, s.sides, "{back:?}");
    }

    #[test]
    fn only_the_file_views_that_were_docked_come_back() {
        let s = with_sides(Some(PanelMode::BOOKMARKS), PanelMode::FILES);
        let (_, back) = hide_then_show(s);
        assert_eq!(back.sides, s.sides, "{back:?}");
        // Collapsed: Server was all the sides showed.
        let s = with_sides(None, PanelMode::FILES);
        let (hid, back) = hide_then_show(s);
        assert!(!hid.open);
        assert_eq!(back.sides, s.sides, "{back:?}");
    }

    #[test]
    fn tabs_come_back_as_tabs_with_the_same_drawn_tab() {
        let tabs = PanelMode::alone(LocalFiles)
            .with_tab(LocalFiles, Files)
            .with_tab(LocalFiles, Transfers)
            .activate(Files);
        let s = with_sides(Some(PanelMode::BOOKMARKS), tabs);
        let (_, back) = hide_then_show(s);
        assert_eq!(back.sides, s.sides, "{back:?}");
    }

    #[test]
    fn a_file_view_placed_on_purpose_comes_back_as_it_was_put() {
        // Server's tab dragged to the left edge (beside the bookmarks): it comes back there,
        // This computer on the right; not the pair remembered before.
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = root_apply(s, place(s, Files, Zone::Edge(Side::Left)));
        let (_, back) = hide_then_show(s);
        assert_eq!(back.sides, s.sides, "{back:?}");
    }

    #[test]
    fn the_arrangement_on_screen_at_the_hide_comes_back() {
        // Stacked, History's x (remembered: stacked), then side by side from the "..." menu
        // (`Root::toggle_arrangement`, recorded as any change): side by side comes back, with
        // History in its place again (hidden by a side effect).
        let stacked = PanelMode::alone(LocalFiles)
            .with_tab(LocalFiles, Transfers)
            .activate(LocalFiles)
            .next_to(LocalFiles, Files, false, Arrange::Stacked);
        let s = with_sides(Some(PanelMode::BOOKMARKS), stacked);
        let s = root_apply(s, close_tab(s, Transfers));
        let s = flip(s);
        assert_eq!(
            s.sides.right.map(PanelMode::arrange),
            Some(Arrange::SideBySide)
        );
        let (_, back) = hide_then_show(s);
        let m = back.sides.right.expect("right");
        assert_eq!(m.arrange(), Arrange::SideBySide, "{m:?}");
        assert_eq!(m.cell_of(Transfers), m.cell_of(LocalFiles), "{m:?}");
        assert_eq!(back.sides.right.map(|m| m.shows(LocalFiles)), Some(true));
    }

    /// The "..." menu's side by side / stacked (`Root::toggle_arrangement`) with the pair on one
    /// side: recorded as any change of the sides. It shows the sides (`Root::show_sides`), collapsed or not.
    fn flip(s: RailState) -> RailState {
        let Some(side) = s.sides.browsers_side() else {
            return s;
        };
        let Some(m) = s.sides.get(side) else {
            return s;
        };
        let sides = s.sides.put(side, m.arranged(m.arrange().toggled()));
        RailState {
            sides,
            open: true,
            last: s.last.moved(s.sides, sides, s.floats),
            ..s
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Do {
        Was(Act),
        /// "Show local files" on Server.
        LocalInstead,
        /// A view's icon or tab dropped on a zone (a file view's tab to its own window too).
        Drag(View, Zone),
        /// The Files icon's menu: Dock on that side.
        FilesDock(Side),
        /// The window of a view closed by the user (`view_window::close_by_user`).
        CloseWindow(View),
        /// The "..." menu's side by side / stacked.
        Flip,
    }

    fn act(s: RailState, d: Do) -> RailState {
        match d {
            Do::Was(a) => step(s, a),
            Do::LocalInstead => root_apply(s, local_instead(s)),
            Do::Drag(v, z) => root_apply(s, place(s, v, z)),
            Do::FilesDock(side) => root_apply(s, files_choose(s, Choice::Dock(side))),
            Do::CloseWindow(v) => s.close_window(v),
            Do::Flip => flip(s),
        }
    }

    /// A file view placed on purpose: what is on screen is the truth from then on.
    fn deliberate(d: Do) -> bool {
        match d {
            Do::LocalInstead | Do::FilesDock(_) => true,
            Do::Drag(v, _) => v.family() == Family::Files,
            Do::Was(_) | Do::CloseWindow(_) | Do::Flip => false,
        }
    }

    /// Where a file view hidden by a side effect was: its side, the file views of the side's
    /// other place, and how the side sat when that other place was a file place too.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    struct WasAt {
        side: Side,
        other: u8,
        arrange: Arrange,
    }

    /// What the model expects the Files icon to bring back: the sides at its last hide, the
    /// file views hidden by side effects since (they join, in their places) and the ones closed
    /// by the user (a tab's x, a window closed: they come back as tabs, until a placement on
    /// purpose: what is on screen then is the truth).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    struct Expect {
        at_hide: Option<Sides>,
        side_effects: u8,
        was: [Option<WasAt>; 3],
        closed: u8,
    }

    const FILE_BITS: u8 = 0b1_0110;

    fn floated(s: RailState) -> u8 {
        View::FILES
            .into_iter()
            .filter(|v| s.floats.holds(*v))
            .fold(0, |b, v| b | v.bit())
    }

    /// The file places of `sides` with only the views of `keep`: per side, each place's views
    /// and drawn tab.
    fn file_places(sides: Sides, keep: u8) -> [Vec<(u8, Option<View>)>; 3] {
        Side::ALL.map(|side| {
            sides
                .get(side)
                .into_iter()
                .flat_map(PanelMode::cells)
                .filter(|c| c.members & keep != 0)
                .map(|c| {
                    let active = (c.active.bit() & keep != 0).then_some(c.active);
                    (c.members & keep, active)
                })
                .collect()
        })
    }

    type Stand = ([Vec<u8>; 3], [Option<Arrange>; 3]);

    /// Where the file views stand: their places and how the sides holding them sit.
    fn stand(x: Sides) -> Stand {
        let places = file_places(x, FILE_BITS).map(|p| p.into_iter().map(|c| c.0).collect());
        let arranged = Side::ALL.map(|side| {
            x.get(side)
                .filter(|m| m.members().any(|v| v.family() == Family::Files))
                .map(PanelMode::arrange)
        });
        (places, arranged)
    }

    /// Where each file view of `gone` was on `sides`.
    fn was_at(sides: Sides, gone: u8, mut was: [Option<WasAt>; 3]) -> [Option<WasAt>; 3] {
        for (k, v) in View::FILES.into_iter().enumerate() {
            if gone & v.bit() == 0 {
                continue;
            }
            let Some(side) = sides.side_of(v) else {
                continue;
            };
            let Some(m) = sides.get(side) else {
                continue;
            };
            let other = m
                .cells()
                .filter(|c| c.members & v.bit() == 0)
                .fold(0, |b, c| b | (c.members & FILE_BITS));
            was[k] = Some(WasAt {
                side,
                other,
                arrange: m.arrange(),
            });
        }
        was
    }

    /// A pair seen again on screen (two file places on a side, one holding the other place of a
    /// view hidden earlier): that view comes back as the pair sits now.
    fn seen_arranged(st: RailState, mut was: [Option<WasAt>; 3]) -> [Option<WasAt>; 3] {
        for w in was.iter_mut().flatten() {
            let Some(m) = st.sides.get(w.side).filter(|_| st.open) else {
                continue;
            };
            let files = m.second().is_some() && m.cells().all(|c| c.members & FILE_BITS != 0);
            if files && m.cells().any(|c| c.members & w.other != 0) {
                w.arrange = m.arrange();
            }
        }
        was
    }

    /// `next` came from `s` by `d`; the model follows, and a show of the Files icon is checked
    /// against it.
    fn expect_after(s: RailState, d: Do, next: RailState, e: Expect) -> Result<Expect, String> {
        let e = Expect {
            was: seen_arranged(s, e.was),
            ..e
        };
        // On screen: docked on a side of the open panel (a folded panel shows none of them).
        let on = |st: RailState| if st.open { file_views_in(st.sides) } else { 0 };
        let gone = on(s) & !on(next) & !floated(next);
        let closed_now = match d {
            // The x of the only view on the sides folds them, keeping it: not closed.
            Do::Was(Act::CloseTab(v)) if gone & v.bit() != 0 && !next.sides.holds(v) => v.bit(),
            Do::CloseWindow(v) if s.floats.holds(v) && !next.floats.holds(v) => v.bit(),
            _ => 0,
        };
        let closed = (e.closed | closed_now) & !on(next) & !floated(next);
        // Placed on purpose where the file views stand otherwise (a drop that moves no file
        // view changes nothing).
        // Views closed before it are forgotten too.
        if deliberate(d) && stand(s.sides) != stand(next.sides) {
            return Ok(Expect::default());
        }
        let hidden_by_effect = |e: Expect, gone: u8| {
            let mut was = was_at(s.sides, gone & !e.side_effects, e.was);
            let side_effects = (e.side_effects | gone) & !on(next);
            for (k, v) in View::FILES.into_iter().enumerate() {
                if side_effects & v.bit() == 0 {
                    was[k] = None;
                }
            }
            Expect {
                side_effects,
                was,
                closed,
                ..e
            }
        };
        match d {
            // Ctrl+Shift+B folding away docked file views hides them too (the next Files icon
            // brings them back as they were).
            Do::Was(Act::FilesIcon) | Do::Was(Act::Toggle) if files_docked(s) => {
                let earlier = e.at_hide.map_or(0, file_views_in) & !on(s);
                let e = hidden_by_effect(e, gone | earlier);
                Ok(Expect {
                    at_hide: Some(s.sides),
                    ..e
                })
            }
            Do::Was(Act::FilesIcon) => {
                check_show(next, e)?;
                Ok(Expect::default())
            }
            Do::Was(Act::History) if gone == 0 && on(next) != on(s) => Ok(Expect::default()),
            _ => {
                let mut e = hidden_by_effect(e, gone);
                // Views of the last hide on screen again by another way: that hide is over (a
                // later one is what comes back); the rest of it stays hidden, joined as before.
                if let Some(h) = e.at_hide
                    && file_views_in(h) & on(next) != 0
                {
                    let rest = file_views_in(h) & !on(next) & !floated(next);
                    e = hidden_by_effect(e, rest);
                    e.at_hide = None;
                }
                Ok(e)
            }
        }
    }

    /// A show of the Files icon: what was on screen at its last hide comes back as it was; the
    /// views hidden by side effects since come back in their places (a pair side by side, side
    /// by side); the views closed by the user come back; nothing else.
    fn check_show(next: RailState, e: Expect) -> Result<(), String> {
        // On screen: docked on a side of the open panel (a folded panel shows none of them).
        let on = |st: RailState| if st.open { file_views_in(st.sides) } else { 0 };
        let free = !floated(next);
        let keep = e.at_hide.map_or(0, file_views_in) & free;
        let all = keep | (e.side_effects & free) | (e.closed & free);
        if all == 0 {
            // All of them in windows of their own since, or nothing hidden: as the first time.
            return Ok(());
        }
        let need = keep | (e.closed & free);
        if on(next) & need != need {
            return Err(format!("not all back: {need:b} {:b}", on(next)));
        }
        if keep | (e.side_effects & free) == 0 {
            // Nothing remembered: as the first time (all of them), the closed ones among them.
            return Ok(());
        }
        if on(next) & !all != 0 {
            return Err(format!(
                "more than was on screen: {:b}, at the hide {keep:b}, hidden since {:b}, closed {:b}",
                on(next),
                e.side_effects,
                e.closed
            ));
        }
        if let Some(h) = e.at_hide {
            let was = file_places(h, keep);
            // A drawn tab since put in its own window: the next tab is drawn.
            let mut now = file_places(next.sides, keep);
            for (w, n) in was.iter().zip(now.iter_mut()) {
                for (wc, nc) in w.iter().zip(n.iter_mut()) {
                    if wc.1.is_none() {
                        nc.1 = None;
                    }
                }
            }
            if was != now {
                return Err(format!("other places: {was:?} -> {now:?}"));
            }
            // How a side sat when both its places were file places on screen at the hide (a
            // file place beside another view's place is not the pair's arrangement).
            for side in Side::ALL {
                let two_files = |x: Sides| {
                    x.get(side).filter(|m| {
                        m.cells().count() == 2 && m.cells().all(|c| c.members & keep != 0)
                    })
                };
                if let (Some(a), Some(b)) = (two_files(h), two_files(next.sides))
                    && a.arrange() != b.arrange()
                {
                    return Err(format!("{side:?} arranged {a:?} -> {b:?}"));
                }
            }
        }
        // Hidden by side effects, back: on their side, and a pair side by side or stacked as it
        // sat.
        let back = e.side_effects & on(next);
        for (k, v) in View::FILES.into_iter().enumerate() {
            let Some(w) = e.was[k] else { continue };
            if back & v.bit() == 0 {
                continue;
            }
            if next.sides.side_of(v) != Some(w.side) {
                return Err(format!("{v:?} back on another side: {w:?}"));
            }
            let Some(m) = next.sides.get(w.side) else {
                continue;
            };
            // Two file places on that side at the hide: the arrangement on screen then wins.
            let at_hide_pair = e.at_hide.and_then(|h| h.get(w.side)).is_some_and(|hm| {
                hm.second().is_some() && hm.cells().all(|c| c.members & FILE_BITS != 0)
            });
            if at_hide_pair {
                continue;
            }
            let other_back = m
                .cells()
                .filter(|c| c.members & v.bit() == 0)
                .any(|c| c.members & w.other & (back | keep) != 0);
            if w.other != 0 && other_back && m.arrange() != w.arrange {
                return Err(format!("{v:?} back arranged {:?}, was {w:?}", m.arrange()));
            }
        }
        Ok(())
    }

    fn first_inexact(acts: &[Do], depth: usize) -> Option<String> {
        let mut starts = starts();
        starts.push(with_sides(Some(PanelMode::BOOKMARKS), PanelMode::FILES));
        starts.push(with_sides(
            Some(PanelMode::BOOKMARKS),
            PanelMode::alone(LocalFiles)
                .with_tab(LocalFiles, Files)
                .with_tab(LocalFiles, Transfers)
                .activate(Files),
        ));
        starts.push(with_sides(
            None,
            PanelMode::pair(LocalFiles, Files).arranged(Arrange::Stacked),
        ));
        let left_pair = Sides {
            left: Some(PanelMode::pair(LocalFiles, Files).arranged(Arrange::SideBySide)),
            right: None,
            bottom: None,
        };
        starts.push(RailState {
            sides: left_pair,
            open: true,
            last: LastSides::default().record(left_pair),
            floats: Floats::NONE,
        });
        // Breadth first, each (state, model) expanded once: what a step and its check make of
        // them depends on nothing else, so meeting them again by a longer path repeats checks
        // already made (see `first_loss`). Every pair any sequence reaches is still checked.
        for s0 in starts {
            let mut seen = std::collections::HashSet::from([(s0, Expect::default())]);
            let mut level = vec![(s0, Expect::default(), Vec::<Do>::new())];
            for _ in 0..depth {
                let mut next = Vec::new();
                for (s, e, path) in level {
                    for d in acts {
                        let n = act(s, *d);
                        whole(n);
                        match expect_after(s, *d, n, e) {
                            Ok(e) => {
                                if seen.insert((n, e)) {
                                    let mut p = path.clone();
                                    p.push(*d);
                                    next.push((n, e, p));
                                }
                            }
                            Err(why) => {
                                let mut p = path.clone();
                                p.push(*d);
                                return Some(format!("{why}\n{p:?}\nstart {s0:?}\nnow {n:?}"));
                            }
                        }
                    }
                }
                level = next;
            }
        }
        None
    }

    #[test]
    fn what_the_files_icon_brings_back_is_what_was_on_screen_at_its_hide() {
        use Act::*;
        let sets: [(&str, &[Do], usize); 5] = [
            (
                "Show local files, the Files icon's Dock, own windows, side by side",
                &[
                    Do::Was(FilesIcon),
                    Do::Was(CloseTab(LocalFiles)),
                    Do::LocalInstead,
                    Do::Drag(Files, Zone::OwnWindow),
                    Do::CloseWindow(Files),
                    Do::FilesDock(Side::Bottom),
                    Do::Flip,
                    Do::Was(Icon(Bookmarks)),
                ],
                5,
            ),
            (
                "tab and icon drags, History",
                &[
                    Do::Was(FilesIcon),
                    Do::Was(CloseTab(Transfers)),
                    Do::Was(History),
                    Do::Drag(LocalFiles, Zone::Middle(Files)),
                    Do::Drag(Files, Zone::Right(LocalFiles)),
                    Do::Drag(Files, Zone::Edge(Side::Left)),
                    Do::Drag(Transfers, Zone::Below(Files)),
                    Do::Was(Icon(Recent)),
                ],
                5,
            ),
            (
                "reloads, Ctrl+Shift+B, a reveal of Server",
                &[
                    Do::Was(FilesIcon),
                    Do::Was(Reload),
                    Do::Was(Toggle),
                    Do::Was(Reveal),
                    Do::Was(CloseTab(Files)),
                    Do::LocalInstead,
                    Do::Was(Icon(Bookmarks)),
                ],
                5,
            ),
            (
                "the bookmark list dragged to an edge and clicked, a reveal (side effects only)",
                &[
                    Do::Was(FilesIcon),
                    Do::Drag(Recent, Zone::Edge(Side::Right)),
                    Do::Drag(Bookmarks, Zone::Edge(Side::Left)),
                    Do::Was(Icon(Recent)),
                    Do::Was(Icon(Bookmarks)),
                    Do::Was(CloseTab(LocalFiles)),
                    Do::Was(Reveal),
                ],
                5,
            ),
            (
                "own windows closed, then placed on purpose",
                &[
                    Do::Was(FilesIcon),
                    Do::Was(CloseTab(LocalFiles)),
                    Do::Drag(Files, Zone::OwnWindow),
                    Do::CloseWindow(Files),
                    Do::Drag(Files, Zone::Edge(Side::Left)),
                    Do::LocalInstead,
                ],
                5,
            ),
        ];
        for (name, acts, depth) in sets {
            if let Some(why) = first_inexact(acts, depth) {
                panic!("{name}: {why}");
            }
        }
    }

    /// `Root::apply_rail` keeps the state the rail decided: `show_sides` runs `LastSides::moved`
    /// again from the sides it had, which would merge back what a placement on purpose forgot.
    #[test]
    fn the_app_records_a_placement_on_purpose_once() {
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = twice(s, close_tab(s, LocalFiles));
        let once = local_instead(s);
        assert!(!once.last.files.is_set(), "{once:?}");
        assert_ne!(twice(s, once).last, once.last, "recorded again, it merges");
        assert_eq!(root_apply(s, once).last, once.last);
    }

    /// Review finding: a pair hidden only by side effects (Recent dragged to its side, then
    /// Recent's icon; or Server revealed beside Bookmarks, then Bookmarks' icon) came back
    /// stacked: the arrangement of a file place beside another view's place was taken for the
    /// pair's.
    #[test]
    fn a_pair_hidden_by_side_effects_comes_back_side_by_side() {
        let start = pair_right(Some(PanelMode::BOOKMARKS));
        let s = twice(start, place(start, Recent, Zone::Edge(Side::Right)));
        assert!(!s.sides.holds(Files), "{s:?}");
        let s = twice(s, click(s, Recent));
        assert!(!s.sides.holds(LocalFiles), "{s:?}");
        let back = twice(s, files_click(s));
        assert!(pair_beside(back), "{back:?}");
        // This computer's x first.
        let s = twice(start, close_tab(start, LocalFiles));
        let s = twice(s, place(s, Recent, Zone::Edge(Side::Right)));
        let s = twice(s, click(s, Recent));
        let back = twice(s, files_click(s));
        assert!(pair_beside(back), "{back:?}");
        // The pair alone on the left: the Files icon, Bookmarks, Server revealed (stacked with
        // the list), Bookmarks again (Server gives way), the Files icon.
        let left = Sides {
            left: Some(PanelMode::pair(LocalFiles, Files).arranged(Arrange::SideBySide)),
            right: None,
            bottom: None,
        };
        let s = RailState {
            sides: left,
            open: true,
            last: LastSides::default().record(left),
            floats: Floats::NONE,
        };
        let s = twice(s, files_click(s));
        let s = twice(s, click(s, Bookmarks));
        let s = reveal(s);
        assert!(s.sides.holds(Files), "{s:?}");
        let s = twice(s, click(s, Bookmarks));
        let back = twice(s, files_click(s));
        let m = back.sides.left.expect("left");
        assert_eq!(
            (m.arrange(), m.cell_of(LocalFiles), m.cell_of(Files)),
            (Arrange::SideBySide, Some(0), Some(1)),
            "{back:?}"
        );
    }

    /// Review finding: a file view whose own window was closed (back to the rail, hidden) never
    /// came back with the Files icon. A view closed by its x comes back too, until a placement
    /// on purpose: then what is on screen is what comes back (round 2: History closed by its x,
    /// then "Show local files", came back as a tab of This computer).
    #[test]
    fn a_file_view_closed_by_the_user_comes_back_with_the_files_icon() {
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = root_apply(s, place(s, Files, Zone::OwnWindow));
        let s = s.close_window(Files);
        assert!(!s.present(Files), "{s:?}");
        let (_, back) = hide_then_show(s);
        assert!(back.sides.holds(Files), "{back:?}");
        let (_, again) = hide_then_show(back);
        assert_eq!(again.sides, back.sides);
        // This computer's x, with nothing placed since: it comes back.
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = root_apply(s, close_tab(s, LocalFiles));
        let (_, back) = hide_then_show(s);
        assert!(back.sides.holds(LocalFiles), "{back:?}");
        // This computer's x, then Server dragged to the left edge: Server alone comes back.
        let s = pair_right(Some(PanelMode::BOOKMARKS));
        let s = root_apply(s, close_tab(s, LocalFiles));
        let s = root_apply(s, place(s, Files, Zone::Edge(Side::Left)));
        let (_, back) = hide_then_show(s);
        assert!(back.sides.left.is_some_and(|m| m.holds(Files)), "{back:?}");
        assert!(!back.sides.holds(LocalFiles), "{back:?}");
        // The round 2 repro: History's x, then "Show local files": This computer alone.
        let tabs = PanelMode::alone(LocalFiles)
            .with_tab(LocalFiles, Transfers)
            .activate(LocalFiles)
            .next_to(LocalFiles, Files, false, Arrange::SideBySide);
        let s = with_sides(Some(PanelMode::BOOKMARKS), tabs);
        let s = root_apply(s, close_tab(s, Transfers));
        let s = root_apply(s, local_instead(s));
        let shown = s.sides;
        assert!(shown.holds(LocalFiles) && !shown.holds(Transfers), "{s:?}");
        let (_, back) = hide_then_show(s);
        assert_eq!(back.sides, shown, "{back:?}");
    }

    #[test]
    fn what_is_remembered_is_forgotten_once_a_file_view_moves() {
        // Hidden by History, then Server dragged to the left: the right side's old places are
        // no longer true; the next History brings This computer and History where they were
        // last, with Server (no pair to restore on the right).
        let s = history_toggle(history_toggle(pair_right(Some(PanelMode::BOOKMARKS))));
        assert!(s.last.files.is_set());
        let moved = place(s, Files, Zone::Edge(Side::Left));
        assert!(!moved.last.files.is_set(), "{moved:?}");
        // Brought back by another way (a tab's x, then the History shortcut): forgotten too.
        let s = history_toggle(history_toggle(pair_right(None)));
        let again = history_toggle(s);
        assert!(!again.last.files.is_set(), "{again:?}");
    }
}

/// The app-wide panel value (`PanelHub`, `AppPanel`): review findings of item 14.
#[cfg(test)]
mod panel_hub_tests {
    use super::*;

    fn dk(sides: Sides) -> Docking {
        Docking {
            sides,
            ..Docking::default()
        }
    }

    fn stored() -> (Docking, PanelMemory) {
        let sides = Sides {
            left: Some(PanelMode::BOOKMARKS),
            right: Some(PanelMode::BOTH_BROWSERS),
            bottom: None,
        };
        let memory = PanelMemory {
            last: LastSides::default().record(sides).closed(View::Transfers),
            widened: Widened::default().widen(Side::Right, 200.0).0,
            quick: QuickBack::default(),
        };
        (
            Docking {
                split: 0.3,
                ..dk(sides)
            },
            memory,
        )
    }

    /// A read hub: the stored layout taken, nothing waiting.
    fn read_hub() -> PanelHub {
        let (layout, memory) = stored();
        let mut h = PanelHub::default();
        h.on_read(layout, Some(memory), Some(1));
        assert!(h.start_write().is_none(), "nothing waits after a read");
        h
    }

    /// Review finding 3: after writes failed, every later read was refused (an import too)
    /// and the next change wrote the stale value. A read while a change waits is taken, with
    /// the change kept on top.
    #[test]
    fn a_read_while_a_failed_change_waits_is_taken_with_the_change_on_top() {
        let mut h = read_hub();
        let (base, _) = h.value().unwrap();
        let mut after = base;
        after.layout.split = 0.9;
        h.change(base, after, [None, None]);
        for _ in 0..3 {
            let w = h.start_write().expect("a write starts");
            h.write_done(&w, false, 1);
            h.retry_due();
        }
        // An import changes the right side.
        let (mut layout, memory) = stored();
        layout.sides.right = Some(PanelMode::BOOKMARKS_FILES);
        layout.sides.left = None;
        assert!(h.on_read(layout, Some(memory), Some(7)));
        let (v, _) = h.value().unwrap();
        assert_eq!(v.layout.sides, layout.sides, "the import is taken");
        assert!(
            (v.layout.split - 0.9).abs() < 1e-6,
            "the waiting change stays"
        );
        assert!(h.start_write().is_some(), "and is written again");
    }

    /// Review finding 3: at quit the latest value is written even while an older write is in
    /// flight; nothing waiting and nothing in flight writes nothing.
    #[test]
    fn the_quit_writes_the_latest_value() {
        let mut h = read_hub();
        assert_eq!(h.take_for_quit(), None);
        let (base, _) = h.value().unwrap();
        let mut one = base;
        one.layout.split = 0.6;
        h.change(base, one, [None, None]);
        let _ = h.start_write().unwrap();
        let mut two = one;
        two.layout.split = 0.65;
        h.change(one, two, [Some(300.0), None]);
        let w = h.take_for_quit().expect("written at quit");
        assert_eq!(w.value, two);
        assert_eq!(w.widths, [Some(300.0), None]);
    }

    /// A divider dragged before the first settings read (the store still opening) is applied on
    /// top of what was read, and nothing else of the window's default copy is; the changes kept
    /// are bounded (the last ones).
    #[test]
    fn a_divider_dragged_before_the_first_read_is_applied_on_top_of_it() {
        let mut h = PanelHub::default();
        for i in 0..(PANEL_EARLY_MAX + 5) {
            let mut b = AppPanel::default();
            b.layout.right_split = 0.1 + f32::from(u8::try_from(i).unwrap_or(0)) / 1000.0;
            let mut a = b;
            a.layout.files_split = 0.2;
            h.change(b, a, [None, None]);
        }
        assert_eq!(h.early.len(), PANEL_EARLY_MAX, "bounded");
        assert!(h.start_write().is_none(), "never a write before the read");
        let (layout, memory) = stored();
        assert!(h.on_read(layout, Some(memory), Some(1)));
        let (v, _) = h.value().expect("read");
        assert_eq!(v.layout.sides, layout.sides, "the saved sides stay");
        assert_eq!(v.memory, memory, "the saved memory stays");
        assert!(
            (v.layout.files_split - 0.2).abs() < 1e-6,
            "the drag is applied"
        );
        assert!(h.start_write().is_some(), "and written");
    }

    /// Second review: the quit's write of the latest value is not undone by an older write
    /// that lands after it.
    #[test]
    fn an_older_write_landing_after_the_quits_write_changes_nothing() {
        let mut h = read_hub();
        let (base, _) = h.value().unwrap();
        let mut one = base;
        one.layout.split = 0.6;
        h.change(base, one, [None, None]);
        let w1 = h.start_write().unwrap();
        let mut two = one;
        two.layout.split = 0.65;
        h.change(one, two, [None, None]);
        let q = h.take_for_quit().expect("written at quit");
        assert!(q.seq > w1.seq, "numbered after the write in flight");
        h.write_done(&w1, true, 3);
        assert_eq!(h.value().map(|(v, _)| v), Some(two));
        h.write_done(&q, true, 4);
        assert!(!h.unsaved(), "the quit wrote the latest value");
    }

    /// Second review, finding 3: while writes fail, changes wait and start no write of their
    /// own; each failure asks for exactly one retry, and nothing starts before it is due.
    #[test]
    fn changes_during_a_failure_streak_cause_one_retry() {
        let mut h = read_hub();
        let (mut cur, _) = h.value().unwrap();
        let next = |cur: &mut AppPanel, h: &mut PanelHub| {
            let mut a = *cur;
            a.layout.split += 0.01;
            h.change(*cur, a, [None, None]);
            *cur = a;
        };
        next(&mut cur, &mut h);
        let w = h.start_write().expect("a write starts");
        let done = h.write_done(&w, false, 0);
        assert_eq!(done.retry_in, Some(std::time::Duration::from_secs(2)));
        let mut retries = usize::from(done.retry_in.is_some());
        for _ in 0..5 {
            next(&mut cur, &mut h);
            assert!(
                h.start_write().is_none(),
                "no write per change while failed"
            );
        }
        h.retry_due();
        let w = h.start_write().expect("the retry writes");
        assert_eq!(w.value, cur, "the latest value");
        retries += usize::from(h.write_done(&w, true, 9).retry_in.is_some());
        assert_eq!(retries, 1);
        assert!(!h.unsaved());
    }

    /// Third review of item 14, finding 3: a failed write of a layout read in an old form (the
    /// value itself unchanged) is tried again; it was dropped, as nothing seemed to wait.
    #[test]
    fn a_failed_write_again_is_tried_again() {
        let mut h = read_hub();
        h.write_again();
        let w = h.start_write().expect("written in the new form");
        let done = h.write_done(&w, false, 0);
        assert!(done.retry_in.is_some());
        assert!(h.unsaved(), "it still waits");
        h.retry_due();
        let w = h.start_write().expect("tried again");
        h.write_done(&w, true, 2);
        assert!(!h.unsaved());
    }

    /// Second review: the failure count, the one time the user is told and the retry delays.
    #[test]
    fn failures_are_counted_told_once_and_retried_slower() {
        let mut h = read_hub();
        let (base, _) = h.value().unwrap();
        let mut a = base;
        a.layout.split = 0.55;
        h.change(base, a, [None, None]);
        let mut seen = Vec::new();
        for _ in 0..5 {
            h.retry_due();
            let w = h.start_write().expect("tried again");
            let d = h.write_done(&w, false, 0);
            seen.push((d.failures, d.tell, d.retry_in.map(|t| t.as_secs())));
        }
        assert_eq!(
            seen,
            vec![
                (1, false, Some(2)),
                (2, false, Some(2)),
                (3, true, Some(30)),
                (4, false, Some(30)),
                (5, false, Some(30)),
            ]
        );
        h.retry_due();
        let w = h.start_write().unwrap();
        assert_eq!(
            h.write_done(&w, true, 1).failures,
            0,
            "a landed write resets it"
        );
    }

    /// Second review, finding 2: a write applies only what it changes onto what the settings
    /// hold: a part an import changed meanwhile (here the right side and the memory) stays.
    #[test]
    fn a_write_changes_only_its_own_parts_of_what_is_stored() {
        let mut h = read_hub();
        let (base, _) = h.value().unwrap();
        let mut mine = base;
        mine.layout.split = 0.45;
        h.change(base, mine, [None, None]);
        let w = h.start_write().unwrap();
        // What the settings hold when the write runs: an import changed other parts.
        let mut held = base;
        held.layout.sides.right = Some(PanelMode::alone(View::Transfers));
        held.memory.widened = Widened::default();
        let out = w.onto(held);
        assert!((out.layout.split - 0.45).abs() < 1e-6, "the write's change");
        assert_eq!(
            out.layout.sides, held.layout.sides,
            "the import's sides stay"
        );
        assert_eq!(out.memory, held.memory, "the import's memory stays");
    }

    /// Review finding 4: a read requested after the write landed carries it, whatever the
    /// generation was when the write's callback ran.
    #[test]
    fn the_read_requested_after_a_write_is_taken() {
        let mut h = read_hub();
        let (base, _) = h.value().unwrap();
        let mut after = base;
        after.layout.split = 0.8;
        h.change(base, after, [None, None]);
        let w = h.start_write().unwrap();
        // The write landed; the hub asked for read 5.
        h.write_done(&w, true, 5);
        let (mut layout, memory) = stored();
        layout.split = 0.2;
        assert!(
            !h.on_read(layout, Some(memory), Some(4)),
            "older than the write"
        );
        assert!(
            h.on_read(layout, Some(memory), Some(5)),
            "the read asked for after it"
        );
    }

    /// Review finding 5: windows changing different parts before either followed both survive
    /// (per side, per divider, per view of the memory), and a part a window did not change is
    /// never sent back.
    #[test]
    fn two_windows_changing_different_parts_both_survive() {
        let mut h = read_hub();
        let (base, _) = h.value().unwrap();
        let mut a = base;
        a.layout.sides.right = Some(PanelMode::alone(View::Transfers));
        a.memory.last = a.memory.last.record(a.layout.sides);
        let mut b = base;
        b.layout.sides.bottom = Some(PanelMode::alone(View::QuickCommands));
        b.memory.widened = b.memory.widened.forget(Side::Right);
        h.change(base, a, [None, None]);
        h.change(base, b, [None, None]);
        let (v, _) = h.value().unwrap();
        assert_eq!(v.layout.sides.right, a.layout.sides.right);
        assert_eq!(v.layout.sides.bottom, b.layout.sides.bottom);
        assert_eq!(v.layout.sides.left, base.layout.sides.left);
        assert_eq!(v.memory.widened, b.memory.widened);
        assert_eq!(v.memory.last, a.memory.last);
        assert_ne!(
            a.memory.last, base.memory.last,
            "window 1 changed the memory"
        );
    }
}
