//! Command palette (Ctrl+Shift+P): every action with its current shortcut, filtered as
//! you type, Up/Down/Enter/Esc. Saved quick commands are listed after the actions as
//! "Run quick command: <name>", found by name and by description.
//!
//! The quick-command entries are a snapshot read when the palette opens (the root fills them in a
//! moment later, off the UI thread). Settings is a modal dialog and closes the palette, so the list
//! cannot be edited while the palette is open; and an entry only carries an id: running it reads
//! the command from the store at that moment, so an entry that is out of date runs the current
//! command, or says it no longer exists.

use crate::actions::{Action, Keymap, listed};
use crate::app::{AppRequest, DialogKind, KeymapGlobal, SettingsSection};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{T_BODY, T_CAPTION, srem};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::FloatFrame;
use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollDelta, ScrollWheelEvent,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

/// The score of an action: its title, or (after every title match) its search aliases.
pub fn action_score(query: &str, a: &Action) -> Option<usize> {
    match_score(query, &a.title()).or_else(|| {
        let aliases = a.search_aliases();
        if aliases.is_empty() {
            return None;
        }
        // Whole words only: a loose subsequence match on the alias text would find too much.
        let q = query.trim().to_lowercase();
        let hit = !q.is_empty()
            && aliases
                .split_whitespace()
                .any(|w| w.starts_with(q.as_str()));
        hit.then_some(2000)
    })
}

/// Match score: `None` when `query` does not match `title`; lower is better. A title with a
/// word that *starts with* the query comes first (earlier words first: typing "quit" finds
/// "Quit NekoTerm" before "SSH quick connect", which only contains q, u, i, t in order); after
/// those, subsequence matches, earlier and tighter ones first.
pub fn match_score(query: &str, title: &str) -> Option<usize> {
    let q: Vec<char> = query
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if q.is_empty() {
        return Some(0);
    }
    let qs: String = q.iter().collect();
    let words = title.to_lowercase();
    if let Some(w) = words.split_whitespace().position(|w| w.starts_with(&qs)) {
        return Some(w);
    }
    subsequence_score(&q, title).map(|s| s + 1000)
}

fn subsequence_score(q: &[char], title: &str) -> Option<usize> {
    let t: Vec<char> = title.to_lowercase().chars().collect();
    let mut qi = 0;
    let (mut first, mut last) = (None, 0);
    for (i, c) in t.iter().enumerate() {
        if qi < q.len() && *c == q[qi] {
            first.get_or_insert(i);
            last = i;
            qi += 1;
        }
    }
    if qi < q.len() {
        return None;
    }
    let first = first.unwrap_or(0);
    Some(first * 4 + (last - first))
}

/// Actions matching `query`, best first (stable for equal scores, so the list order is
/// the registry order when the query is empty).
#[cfg(test)]
pub fn filter_actions(query: &str) -> Vec<Action> {
    let mut v: Vec<(usize, usize, Action)> = listed()
        .into_iter()
        .enumerate()
        .filter_map(|(i, a)| action_score(query, &a).map(|s| (s, i, a)))
        .collect();
    v.sort_by_key(|(s, i, _)| (*s, *i));
    v.into_iter().map(|(_, _, a)| a).collect()
}

/// A saved quick command as the palette lists it (the text is not here: it is read when run).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickEntry {
    pub id: String,
    pub name: String,
    pub description: String,
}

impl QuickEntry {
    /// The title shown (the name is untrusted text: sanitised, one line).
    pub fn title(&self) -> String {
        format!(
            "Run quick command: {}",
            crate::ui::display::display_text(&self.name, 60)
        )
    }

    pub fn action(&self) -> Action {
        Action::RunQuickCommand {
            id: self.id.clone(),
        }
    }
}

/// A saved workspace layout as the palette lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayoutEntry {
    pub id: String,
    pub name: String,
    pub panes: usize,
}

impl LayoutEntry {
    /// The title shown (the name is untrusted text: sanitised, one line).
    pub fn title(&self) -> String {
        format!(
            "Layout: {}",
            crate::ui::display::display_text(&self.name, 60)
        )
    }

    pub fn action(&self) -> Action {
        Action::OpenLayout {
            id: self.id.clone(),
        }
    }
}

/// An open tab indexed for quick switching in the palette when a query is typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabEntry {
    pub tab_id: u64,
    /// The number key the tab has in the main row (`tmux_rows::numbers_by_tab_index`); None for a
    /// tab the row leaves out (a tmux window) and the middle tabs of a long row.
    pub number: Option<u8>,
    pub title: String,
    pub protocol: String,
    /// True when the tab belongs to a Private tab (never recorded in MRU).
    pub private: bool,
}

impl TabEntry {
    pub fn clean_title(&self) -> String {
        crate::ui::display::display_text(&self.title, 60)
    }

    pub fn title(&self) -> String {
        format!("Switch to tab: {}", self.clean_title())
    }

    pub fn hint(&self) -> String {
        let proto = crate::ui::display::display_text(&self.protocol, 24);
        let mut parts: Vec<String> = Vec::with_capacity(3);
        if let Some(n) = self.number {
            parts.push(format!("#{n}"));
        }
        if self.private {
            parts.push("Private".to_string());
        }
        if !proto.is_empty() {
            parts.push(proto);
        } else if self.private {
            parts.push("Tab".to_string());
        }
        parts.join(" \u{b7} ")
    }
}

/// A saved bookmark indexed for quick connecting in the palette when a query is typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookmarkEntry {
    pub id: String,
    pub title: String,
    pub destination: String,
}

impl BookmarkEntry {
    pub fn clean_title(&self) -> String {
        crate::ui::display::display_text(&self.title, 60)
    }

    pub fn title(&self) -> String {
        format!("Connect: {}", self.clean_title())
    }

    pub fn hint(&self) -> String {
        crate::ui::display::display_text(&self.destination, 48)
    }

    pub fn action(&self) -> Action {
        Action::OpenBookmark {
            id: self.id.clone(),
        }
    }
}

/// A Settings page indexed in the palette (`Settings: <Page>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsEntry {
    pub section: SettingsSection,
    pub title: &'static str,
}

impl SettingsEntry {
    pub fn title(&self) -> String {
        format!("Settings: {}", self.title)
    }

    pub fn hint(&self) -> &'static str {
        "Settings"
    }

    pub fn request(&self) -> AppRequest {
        AppRequest::Open(DialogKind::Settings(self.section))
    }
}

/// All Settings pages from [`crate::settings_ui::SECTIONS`].
pub fn settings_entries() -> Vec<SettingsEntry> {
    crate::settings_ui::SECTIONS
        .iter()
        .map(|&(section, title)| SettingsEntry { section, title })
        .collect()
}

/// A recent quick-connect entry indexed in the palette (never Private, only when history is on).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentEntry {
    pub raw_text: String,
}

impl RecentEntry {
    pub fn clean_text(&self) -> String {
        crate::ui::display::display_text(&self.raw_text, 60)
    }

    pub fn title(&self) -> String {
        format!("Recent: {}", self.clean_text())
    }

    pub fn hint(&self) -> &'static str {
        "Recent"
    }

    pub fn request(&self) -> AppRequest {
        AppRequest::ConnectQuick(self.raw_text.clone())
    }
}

/// Remove recent quick-connects that duplicate a saved bookmark (by normalized destination or
/// title) or duplicate an earlier recent entry.
pub fn deduplicate_recents(
    recents: Vec<RecentEntry>,
    bookmarks: &[BookmarkEntry],
) -> Vec<RecentEntry> {
    let mut seen: std::collections::HashSet<String> = bookmarks
        .iter()
        .flat_map(|b| {
            [
                b.destination.trim().to_lowercase(),
                b.title.trim().to_lowercase(),
            ]
        })
        .filter(|s| !s.is_empty())
        .collect();
    recents
        .into_iter()
        .filter(|r| {
            let norm = r.raw_text.trim().to_lowercase();
            !norm.is_empty() && seen.insert(norm)
        })
        .collect()
}

/// Maximum number of recent palette invocations kept in memory per window.
pub const MRU_CAP: usize = 32;

/// Bounded in-memory MRU list of stable palette entry keys, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PaletteMru {
    keys: Vec<String>,
}

impl PaletteMru {
    /// Record `key` as most recently used (deduplicated, capped at [`MRU_CAP`]).
    pub fn record(&mut self, key: String) {
        if key.is_empty() {
            return;
        }
        self.keys.retain(|k| k != &key);
        self.keys.insert(0, key);
        self.keys.truncate(MRU_CAP);
    }

    /// 0-based recency rank (`0` = most recent), or `None` if not in MRU.
    pub fn rank(&self, key: &str) -> Option<usize> {
        self.keys.iter().position(|k| k == key)
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Drop all `recent:*` entries (called when history is disabled or cleared).
    pub fn clear_recents(&mut self) {
        self.keys.retain(|k| !k.starts_with("recent:"));
    }

    #[cfg(test)]
    pub fn keys(&self) -> &[String] {
        &self.keys
    }
}

/// One row of the palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Action(Action),
    Quick(QuickEntry),
    Layout(LayoutEntry),
    Shell(nekoterm_core::shell::ShellProfile),
    Tab(TabEntry),
    Bookmark(BookmarkEntry),
    Settings(SettingsEntry),
    Recent(RecentEntry),
}

impl Entry {
    pub fn title(&self) -> String {
        match self {
            Entry::Action(a) => a.title(),
            Entry::Quick(q) => q.title(),
            Entry::Layout(l) => l.title(),
            Entry::Shell(s) => format!("New tab: {}", crate::shell_picker::shell_label(s)),
            Entry::Tab(t) => t.title(),
            Entry::Bookmark(b) => b.title(),
            Entry::Settings(s) => s.title(),
            Entry::Recent(r) => r.title(),
        }
    }

    pub fn request(&self) -> AppRequest {
        match self {
            Entry::Action(a) => AppRequest::Run(a.clone()),
            Entry::Quick(q) => AppRequest::Run(q.action()),
            Entry::Layout(l) => AppRequest::Run(l.action()),
            Entry::Shell(s) => AppRequest::OpenShellProfile(s.clone()),
            Entry::Tab(t) => AppRequest::SelectTab(t.tab_id),
            Entry::Bookmark(b) => AppRequest::Run(b.action()),
            Entry::Settings(s) => s.request(),
            Entry::Recent(r) => r.request(),
        }
    }

    /// Stable MRU key for this entry, or `None` for open tabs (which are ephemeral and may be
    /// Private).
    pub fn mru_key(&self) -> Option<String> {
        match self {
            Entry::Action(a) => Some(format!("action:{}", a.text())),
            Entry::Quick(q) => Some(format!("quick:{}", q.id)),
            Entry::Layout(l) => Some(format!("layout:{}", l.id)),
            Entry::Shell(s) => Some(format!("shell:{}:{}", s.id, s.exec)),
            Entry::Bookmark(b) => Some(format!("bookmark:{}", b.id)),
            Entry::Settings(s) => Some(format!("settings:{}", s.title)),
            Entry::Recent(r) => Some(format!("recent:{}", r.raw_text)),
            Entry::Tab(_) => None,
        }
    }
}

/// Added to a description or detail match so that a name match always ranks first.
const DESCRIPTION_PENALTY: usize = 5000;
/// Added to tab/bookmark/recent title matches so exact/word-start app actions keep priority.
const SWITCH_PENALTY: usize = 10;
/// Added to Settings page matches so primary actions (e.g. "Show or hide AI assistant" for
/// "AI assistant") rank ahead of Settings pages while "settings <page>" still ranks the page first.
const SETTINGS_PENALTY: usize = 50;

/// Rows matching `query` across all indexed sources, applying optional MRU ranking:
/// - On an empty query, MRU-matched items (including MRU Settings/Bookmarks/Recents) float to the
///   top in MRU order, followed by the default registry order.
/// - On a non-empty query, within the same match score tier, MRU items beat non-MRU ties without
///   allowing a weak subsequence match to outrank an exact/prefix match.
#[allow(clippy::too_many_arguments)]
pub fn filter_all_entries_full(
    query: &str,
    quick: &[QuickEntry],
    layouts: &[LayoutEntry],
    shells: &[nekoterm_core::shell::ShellProfile],
    tabs: &[TabEntry],
    bookmarks: &[BookmarkEntry],
    settings: &[SettingsEntry],
    recents: &[RecentEntry],
    mru: &PaletteMru,
) -> Vec<Entry> {
    let empty_q = query.trim().is_empty();
    let mru_rank = |e: &Entry| -> (usize, usize) {
        match e.mru_key().and_then(|k| mru.rank(&k)) {
            Some(r) => (0, r),
            None => (1, usize::MAX),
        }
    };

    let mut v: Vec<(usize, usize, usize, usize, Entry)> = Vec::new();
    for (i, a) in listed().into_iter().enumerate() {
        if let Some(s) = action_score(query, &a) {
            let entry = Entry::Action(a);
            let (mg, mr) = mru_rank(&entry);
            v.push((s, mg, mr, i, entry));
        }
    }
    let mut base = v.len() + listed().len();
    for (i, l) in layouts.iter().enumerate() {
        if let Some(s) = match_score(query, &l.title()) {
            let entry = Entry::Layout(l.clone());
            let (mg, mr) = mru_rank(&entry);
            v.push((s, mg, mr, base + i, entry));
        }
    }
    base += layouts.len();
    for (i, sh) in shells.iter().enumerate() {
        let entry = Entry::Shell(sh.clone());
        let title = entry.title();
        if let Some(s) = match_score(query, &title) {
            let (mg, mr) = mru_rank(&entry);
            v.push((s, mg, mr, base + i, entry));
        }
    }
    base += shells.len();
    for (i, q) in quick.iter().enumerate() {
        let by_name = match_score(query, &q.title());
        let by_description = if q.description.trim().is_empty() {
            None
        } else {
            match_score(query, &q.description).map(|s| s + DESCRIPTION_PENALTY)
        };
        if let Some(s) = by_name.into_iter().chain(by_description).min() {
            let entry = Entry::Quick(q.clone());
            let (mg, mr) = mru_rank(&entry);
            v.push((s, mg, mr, base + i, entry));
        }
    }
    base += quick.len();
    if !empty_q {
        for (i, t) in tabs.iter().enumerate() {
            let clean = t.clean_title();
            let by_name = match_score(query, &clean).map(|s| s + SWITCH_PENALTY);
            let by_title = match_score(query, &t.title()).map(|s| s + SWITCH_PENALTY);
            let by_proto = if t.protocol.trim().is_empty() {
                None
            } else {
                match_score(query, &t.protocol).map(|s| s + DESCRIPTION_PENALTY)
            };
            if let Some(s) = by_name.into_iter().chain(by_title).chain(by_proto).min() {
                let entry = Entry::Tab(t.clone());
                let (mg, mr) = mru_rank(&entry);
                v.push((s, mg, mr, base + i, entry));
            }
        }
        base += tabs.len();
        for (i, b) in bookmarks.iter().enumerate() {
            let clean = b.clean_title();
            let by_name = match_score(query, &clean).map(|s| s + SWITCH_PENALTY);
            let by_title = match_score(query, &b.title()).map(|s| s + SWITCH_PENALTY);
            let by_dest = if b.destination.trim().is_empty() {
                None
            } else {
                match_score(query, &b.destination).map(|s| s + DESCRIPTION_PENALTY)
            };
            if let Some(s) = by_name.into_iter().chain(by_title).chain(by_dest).min() {
                let entry = Entry::Bookmark(b.clone());
                let (mg, mr) = mru_rank(&entry);
                v.push((s, mg, mr, base + i, entry));
            }
        }
        base += bookmarks.len();
        for (i, s_entry) in settings.iter().enumerate() {
            if let Some(s) = match_score(query, &s_entry.title()).map(|s| s + SETTINGS_PENALTY) {
                let entry = Entry::Settings(s_entry.clone());
                let (mg, mr) = mru_rank(&entry);
                v.push((s, mg, mr, base + i, entry));
            }
        }
        base += settings.len();
        for (i, r) in recents.iter().enumerate() {
            let clean = r.clean_text();
            let by_text = match_score(query, &clean).map(|s| s + SWITCH_PENALTY);
            let by_title = match_score(query, &r.title()).map(|s| s + SWITCH_PENALTY);
            if let Some(s) = by_text.into_iter().chain(by_title).min() {
                let entry = Entry::Recent(r.clone());
                let (mg, mr) = mru_rank(&entry);
                v.push((s, mg, mr, base + i, entry));
            }
        }
    } else if !mru.is_empty() {
        // On an empty query, also surface MRU bookmarks, settings pages, and recent quick-connects
        // at the top so the user can re-run them in one Enter press.
        for (i, b) in bookmarks.iter().enumerate() {
            let entry = Entry::Bookmark(b.clone());
            let (mg, mr) = mru_rank(&entry);
            if mg == 0 {
                v.push((0, mg, mr, base + i, entry));
            }
        }
        base += bookmarks.len();
        for (i, s_entry) in settings.iter().enumerate() {
            let entry = Entry::Settings(s_entry.clone());
            let (mg, mr) = mru_rank(&entry);
            if mg == 0 {
                v.push((0, mg, mr, base + i, entry));
            }
        }
        base += settings.len();
        for (i, r) in recents.iter().enumerate() {
            let entry = Entry::Recent(r.clone());
            let (mg, mr) = mru_rank(&entry);
            if mg == 0 {
                v.push((0, mg, mr, base + i, entry));
            }
        }
    }

    if empty_q {
        v.sort_by_key(|(_s, mg, mr, i, _)| (*mg, *mr, *i));
    } else {
        v.sort_by_key(|(s, mg, mr, i, _)| (*s, *mg, *mr, *i));
    }
    v.into_iter().map(|(_, _, _, _, e)| e).collect()
}

/// Rows matching `query`: actions, quick commands, saved layouts, discovered shells, and (when
/// `query` is non-empty) open tabs and saved bookmarks.
#[cfg_attr(not(test), allow(dead_code))]
pub fn filter_all_entries_with_shells_and_layouts(
    query: &str,
    quick: &[QuickEntry],
    layouts: &[LayoutEntry],
    shells: &[nekoterm_core::shell::ShellProfile],
    tabs: &[TabEntry],
    bookmarks: &[BookmarkEntry],
) -> Vec<Entry> {
    filter_all_entries_full(
        query,
        quick,
        layouts,
        shells,
        tabs,
        bookmarks,
        &[],
        &[],
        &PaletteMru::default(),
    )
}

/// Rows matching `query`: actions, quick commands, and (when `query` is non-empty) open tabs and
/// saved bookmarks.
#[cfg(test)]
pub fn filter_all_entries(
    query: &str,
    quick: &[QuickEntry],
    tabs: &[TabEntry],
    bookmarks: &[BookmarkEntry],
) -> Vec<Entry> {
    filter_all_entries_with_shells_and_layouts(query, quick, &[], &[], tabs, bookmarks)
}

/// Rows matching `query`: actions, then quick commands, then discovered shells.
#[cfg(test)]
pub fn filter_entries_with_shells(
    query: &str,
    quick: &[QuickEntry],
    shells: &[nekoterm_core::shell::ShellProfile],
) -> Vec<Entry> {
    filter_all_entries_with_shells_and_layouts(query, quick, &[], shells, &[], &[])
}

/// Rows matching `query`: actions, then quick commands, then saved layouts, each group in its own
/// order when the scores tie.
#[cfg(test)]
pub fn filter_entries(query: &str, quick: &[QuickEntry], layouts: &[LayoutEntry]) -> Vec<Entry> {
    filter_all_entries_with_shells_and_layouts(query, quick, layouts, &[], &[], &[])
}

/// How many rows the palette draws at once.
pub const VISIBLE_ROWS: usize = 12;

/// The first row to draw so that `selected` is on screen: `first` stays where it is while the
/// selection is inside the window (the list does not jump), and moves just enough when it is
/// not (a wrap from the first row to the last, or the other way). Never past the point where the
/// window would run beyond the list. For `len > 0` and `selected < len` the result `f` always
/// satisfies `f <= selected < f + cap` and `f + cap <= len.max(cap)`.
pub fn scroll_into_view(first: usize, selected: usize, len: usize, cap: usize) -> usize {
    let cap = cap.max(1);
    let mut f = first;
    if selected < f {
        f = selected;
    } else if selected >= f + cap {
        f = selected + 1 - cap;
    }
    f.min(len.saturating_sub(cap))
}

/// Adjust the first visible row by `delta_rows` (positive = scroll down, negative = scroll up)
/// without moving the keyboard selection. Clamped to `0..=len.saturating_sub(cap)`.
pub fn scroll_by(first: usize, delta_rows: isize, len: usize, cap: usize) -> usize {
    let max_first = len.saturating_sub(cap.max(1));
    if delta_rows >= 0 {
        first.saturating_add(delta_rows as usize).min(max_first)
    } else {
        first
            .saturating_sub(delta_rows.unsigned_abs())
            .min(max_first)
    }
}

/// Convert a gpui scroll wheel delta into palette row delta (positive = down).
pub fn wheel_delta_rows(delta: ScrollDelta) -> f32 {
    match delta {
        ScrollDelta::Lines(p) => -p.y * 3.0,
        ScrollDelta::Pixels(p) => -f32::from(p.y) / ROW_H,
    }
}

/// Contrast-safe detail/shortcut text color for a palette row.
pub fn row_detail_color(selected: bool, p: &Palette) -> nekoterm_store::Color {
    if selected {
        p.selected_text
    } else {
        p.text_dim
    }
}

/// The dim line at the bottom of the palette: the key that opens it (from the live keymap, shown as
/// the tooltips and the shortcuts sheet show it) and Esc. Only "Esc closes" when nothing opens it.
pub fn hint_text(km: &Keymap) -> String {
    match km.label(&Action::CommandPalette) {
        Some(k) => format!("{k} opens \u{b7} Esc closes"),
        None => "Esc closes".into(),
    }
}

/// Distance from the window's top to the palette (the root places it there).
pub const PALETTE_TOP: f32 = 70.0;
/// Rows the palette keeps on screen before it gives room to the hint line.
const MIN_ROWS: f32 = 3.0;
/// Rough heights in logical pixels: a result row, the text field, the hint line, the gap between
/// the palette's parts and its padding (top and bottom).
const ROW_H: f32 = 28.0;
const FIELD_H: f32 = 32.0;
const HINT_H: f32 = 18.0;
const GAP: f32 = 6.0;
const PAD: f32 = 8.0;

/// Is the hint line drawn in a window `viewport_h` logical pixels tall? Only when at least
/// [`MIN_ROWS`] result rows still fit under the field with it.
pub fn show_hint(viewport_h: f32) -> bool {
    let rows_room = viewport_h - PALETTE_TOP - 2.0 * PAD - FIELD_H - GAP - (GAP + HINT_H);
    rows_room >= MIN_ROWS * ROW_H
}

pub struct CommandPalette {
    field: Entity<TextField>,
    focus: FocusHandle,
    results: Vec<Entry>,
    quick: Vec<QuickEntry>,
    layouts: Vec<LayoutEntry>,
    shells: Vec<nekoterm_core::shell::ShellProfile>,
    tabs: Vec<TabEntry>,
    bookmarks: Vec<BookmarkEntry>,
    settings: Vec<SettingsEntry>,
    recents: Vec<RecentEntry>,
    mru: PaletteMru,
    last_executed_mru_key: Option<String>,
    selected: usize,
    /// True once the user moves the selection via keyboard; reset when the query changes.
    /// While false, async reloads keep row 0 selected instead of chasing the old row 0 down.
    user_moved_selection: bool,
    /// The first row drawn (see [`scroll_into_view`] and [`scroll_by`]).
    first: usize,
    scroll_acc: f32,
    /// The active tab's session has ended: "Start / stop logging" says it cannot run.
    log_ended: bool,
    _sub: Subscription,
}

impl EventEmitter<AppRequest> for CommandPalette {}

impl Focusable for CommandPalette {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl CommandPalette {
    pub fn new(window: &mut Window, log_ended: bool, cx: &mut Context<Self>) -> CommandPalette {
        let field = cx.new(|cx| TextField::new("palette-field", cx).placeholder("Type a command"));
        let settings = settings_entries();
        let sub = cx.subscribe_in(
            &field,
            window,
            |this, f, ev: &FieldEvent, _window, cx| match ev {
                FieldEvent::Changed => {
                    let q = f.read(cx).text().to_string();
                    this.results = filter_all_entries_full(
                        &q,
                        &this.quick,
                        &this.layouts,
                        &this.shells,
                        &this.tabs,
                        &this.bookmarks,
                        &this.settings,
                        &this.recents,
                        &this.mru,
                    );
                    this.selected = 0;
                    this.user_moved_selection = false;
                    this.first = 0;
                    this.scroll_acc = 0.0;
                    cx.notify();
                }
                FieldEvent::Submit => this.run_selected(cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            },
        );
        field.update(cx, |f, _| f.focus(window));
        let results = filter_all_entries_full(
            "",
            &[],
            &[],
            &[],
            &[],
            &[],
            &settings,
            &[],
            &PaletteMru::default(),
        );
        CommandPalette {
            field,
            focus: cx.focus_handle(),
            results,
            quick: Vec::new(),
            layouts: Vec::new(),
            shells: Vec::new(),
            tabs: Vec::new(),
            bookmarks: Vec::new(),
            settings,
            recents: Vec::new(),
            mru: PaletteMru::default(),
            last_executed_mru_key: None,
            selected: 0,
            user_moved_selection: false,
            first: 0,
            scroll_acc: 0.0,
            log_ended,
            _sub: sub,
        }
    }

    /// Seed the palette with the window's in-memory MRU history.
    pub fn set_mru(&mut self, mru: PaletteMru, cx: &mut Context<Self>) {
        self.mru = mru;
        self.refilter_keeping_selection(cx);
    }

    /// Take the MRU key of the most recently executed entry (if any and non-Tab).
    pub fn take_last_mru_key(&mut self) -> Option<String> {
        self.last_executed_mru_key.take()
    }

    /// The saved layouts read from the store: listed from now on.
    pub fn set_layouts(&mut self, layouts: Vec<LayoutEntry>, cx: &mut Context<Self>) {
        self.layouts = layouts;
        self.refilter_keeping_selection(cx);
    }

    /// Discovered local shells: listed as `"New tab: <shell>"` entries.
    pub fn set_shells(
        &mut self,
        shells: Vec<nekoterm_core::shell::ShellProfile>,
        cx: &mut Context<Self>,
    ) {
        self.shells = shells;
        self.refilter_keeping_selection(cx);
    }

    fn refilter_keeping_selection(&mut self, cx: &mut Context<Self>) {
        let keep = self
            .user_moved_selection
            .then(|| self.results.get(self.selected).cloned())
            .flatten();
        let q = self.field.read(cx).text().to_string();
        self.results = filter_all_entries_full(
            &q,
            &self.quick,
            &self.layouts,
            &self.shells,
            &self.tabs,
            &self.bookmarks,
            &self.settings,
            &self.recents,
            &self.mru,
        );
        if self.user_moved_selection {
            self.selected = keep
                .and_then(|k| self.results.iter().position(|r| *r == k))
                .unwrap_or(0);
            self.first =
                scroll_into_view(self.first, self.selected, self.results.len(), VISIBLE_ROWS);
        } else {
            self.selected = 0;
            self.first = 0;
        }
        cx.notify();
    }

    /// The open tabs available for quick switching.
    pub fn set_tabs(&mut self, tabs: Vec<TabEntry>, cx: &mut Context<Self>) {
        self.tabs = tabs;
        self.refilter_keeping_selection(cx);
    }

    /// Recent quick-connect strings read from the store (empty when history is disabled).
    pub fn set_recents(&mut self, recents: Vec<RecentEntry>, cx: &mut Context<Self>) {
        self.recents = recents;
        self.refilter_keeping_selection(cx);
    }

    /// The quick commands and saved bookmarks read from the store: listed from now on. The query
    /// typed meanwhile stays; the selection stays on the same row when that row is still there.
    pub fn set_store_entries(
        &mut self,
        quick: Vec<QuickEntry>,
        bookmarks: Vec<BookmarkEntry>,
        cx: &mut Context<Self>,
    ) {
        self.quick = quick;
        self.bookmarks = bookmarks;
        self.refilter_keeping_selection(cx);
    }

    fn run_selected(&mut self, cx: &mut Context<Self>) {
        let Some(e) = self.results.get(self.selected) else {
            return;
        };
        // Record the MRU key only for non-Tab entries (and never for Private tabs).
        self.last_executed_mru_key = e.mru_key();
        // The root closes the palette before it runs the request.
        cx.emit(e.request());
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn run_entry_for_test(&mut self, entry: Entry, cx: &mut Context<Self>) {
        self.last_executed_mru_key = entry.mru_key();
        cx.emit(entry.request());
    }

    fn on_scroll_wheel(&mut self, ev: &ScrollWheelEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let rows = wheel_delta_rows(ev.delta);
        if !rows.is_finite() {
            cx.stop_propagation();
            return;
        }
        self.scroll_acc += rows;
        let n = self.scroll_acc.trunc();
        self.scroll_acc -= n;
        if n != 0.0 {
            let next = scroll_by(self.first, n as isize, self.results.len(), VISIBLE_ROWS);
            if next != self.first {
                self.first = next;
                cx.notify();
            }
        }
        cx.stop_propagation();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        match ev.keystroke.key.as_str() {
            "down" => {
                if !self.results.is_empty() {
                    self.selected = (self.selected + 1) % self.results.len();
                    self.user_moved_selection = true;
                }
                self.first =
                    scroll_into_view(self.first, self.selected, self.results.len(), VISIBLE_ROWS);
                cx.stop_propagation();
                cx.notify();
            }
            "up" => {
                if !self.results.is_empty() {
                    self.selected = (self.selected + self.results.len() - 1) % self.results.len();
                    self.user_moved_selection = true;
                }
                self.first =
                    scroll_into_view(self.first, self.selected, self.results.len(), VISIBLE_ROWS);
                cx.stop_propagation();
                cx.notify();
            }
            _ => {}
        }
    }
}

impl Render for CommandPalette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.field.update(cx, |f, _| f.set_palette(p));
        let mut list = div()
            .id("palette-list")
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_scroll_wheel(cx.listener(Self::on_scroll_wheel));
        if self.results.is_empty() {
            list = list.child(
                div()
                    .p(px(10.0))
                    .text_color(hsla(p.text_dim))
                    .child("No matching command"),
            );
        }
        let first = self
            .first
            .min(self.results.len().saturating_sub(VISIBLE_ROWS));
        let total = self.results.len();
        let query_empty = self.field.read(cx).text().trim().is_empty();
        for (i, a) in self
            .results
            .iter()
            .enumerate()
            .skip(first)
            .take(VISIBLE_ROWS)
        {
            let sel = i == self.selected;
            let mut right = match a {
                Entry::Action(x) => cx
                    .try_global::<KeymapGlobal>()
                    .and_then(|k| k.0.label(x))
                    .unwrap_or_default(),
                Entry::Quick(q) => cx
                    .try_global::<KeymapGlobal>()
                    .and_then(|k| k.0.label(&q.action()))
                    .unwrap_or_else(|| crate::ui::display::display_text(&q.description, 36)),
                Entry::Layout(l) => cx
                    .try_global::<KeymapGlobal>()
                    .and_then(|k| k.0.label(&l.action()))
                    .unwrap_or_else(|| {
                        if l.panes == 1 {
                            "1 pane".into()
                        } else {
                            format!("{} panes", l.panes)
                        }
                    }),
                Entry::Shell(s) => crate::shell_picker::kind_badge(s.kind).to_string(),
                Entry::Tab(t) => t.hint(),
                Entry::Bookmark(b) => b.hint(),
                Entry::Settings(s) => s.hint().to_string(),
                Entry::Recent(r) => r.hint().to_string(),
            };
            if query_empty
                && right.is_empty()
                && a.mru_key().and_then(|k| self.mru.rank(&k)).is_some()
            {
                right = "Recent".to_string();
            }
            let title = match a {
                Entry::Action(x) if self.log_ended && *x == Action::ToggleLogging => {
                    format!("{} (session ended)", x.title())
                }
                other => other.title(),
            };
            let detail_color = row_detail_color(sel, &p);
            list = list.child(
                div()
                    .id(("palette-row", i))
                    .flex()
                    .flex_row()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .py(px(5.0))
                    .bg(hsla(if sel { p.selected } else { p.raised }))
                    .text_color(hsla(if sel { p.selected_text } else { p.text }))
                    .hover(move |s| s.bg(hsla(if sel { p.selected } else { p.hover })))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _e, _window, cx| {
                        this.selected = i;
                        this.user_moved_selection = true;
                        this.run_selected(cx);
                    }))
                    .child(div().flex_1().min_w(px(0.0)).truncate().child(title))
                    .child(
                        div()
                            .flex_none()
                            .text_color(hsla(detail_color))
                            .child(right),
                    ),
            );
        }
        if total > VISIBLE_ROWS {
            let last = (first + VISIBLE_ROWS).min(total);
            list = list.child(
                div()
                    .px(px(10.0))
                    .py(px(3.0))
                    .text_size(srem(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Rows {}-{} of {total}", first + 1, last)),
            );
        }
        let hint = show_hint(f32::from(window.viewport_size().height)).then(|| {
            let text = match cx.try_global::<KeymapGlobal>() {
                Some(k) => hint_text(&k.0),
                None => "Esc closes".into(),
            };
            div()
                .px(px(10.0))
                .text_size(srem(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(text)
        });
        div()
            .id("command-palette")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .w(px(520.0))
            .max_w_full()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .p(px(8.0))
            .float_frame(&p, crate::ui::widgets::FLOAT_RADIUS)
            .text_size(srem(T_BODY))
            .child(self.field.clone())
            .child(list)
            .children(hint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renamed_and_grouped_actions_are_still_found_by_their_old_words() {
        let has = |q: &str, a: Action| filter_actions(q).contains(&a);
        assert!(has("observe", Action::ToggleObserveMode));
        for q in ["telnet", "serial", "rdp", "vnc"] {
            assert!(has(q, Action::QuickConnect), "{q}");
        }
        assert!(!has("telnet", Action::ToggleObserveMode));
    }

    #[test]
    fn the_selected_row_is_always_in_the_rows_drawn() {
        // Every list length and window size, walked through every wrap in both directions.
        for len in 1..40usize {
            for cap in [1usize, 2, 5, 14] {
                let mut first = 0;
                let mut sel = 0usize;
                // Down past the end (wraps to the first), then Up past the start (wraps to the
                // last), then a mixed walk.
                let mut moves: Vec<bool> = vec![true; len + 2];
                moves.extend(vec![false; len + 2]);
                moves.extend((0..200).map(|i| (i * 7 + i / 3) % 5 < 2));
                for down in moves {
                    sel = if down {
                        (sel + 1) % len
                    } else {
                        (sel + len - 1) % len
                    };
                    first = scroll_into_view(first, sel, len, cap);
                    assert!(
                        first <= sel && sel < first + cap,
                        "len {len} cap {cap} sel {sel} first {first}"
                    );
                    assert!(first + cap <= len.max(cap), "window runs past the list");
                }
            }
        }
        // The wrap that was not drawn: Up from the first row of a long list lands on the last row,
        // and the window shows it.
        let first = scroll_into_view(0, 99, 100, VISIBLE_ROWS);
        assert_eq!(first, 100 - VISIBLE_ROWS);
        // Inside the window the list does not move.
        assert_eq!(scroll_into_view(10, 12, 100, VISIBLE_ROWS), 10);
        // A short list never scrolls.
        assert_eq!(scroll_into_view(0, 3, 5, VISIBLE_ROWS), 0);
    }

    #[test]
    fn the_hint_names_the_live_open_key_and_esc() {
        let km = Keymap::from_overrides(&std::collections::BTreeMap::new());
        #[cfg(not(target_os = "macos"))]
        assert_eq!(hint_text(&km), "Ctrl+Shift+P opens \u{b7} Esc closes");
        #[cfg(target_os = "macos")]
        assert_eq!(hint_text(&km), "Cmd+Shift+P opens \u{b7} Esc closes");
        let mut rebound = km.clone();
        assert!(
            rebound
                .rebind(&Action::CommandPalette, "ctrl-alt-k")
                .is_ok()
        );
        assert_eq!(hint_text(&rebound), "Ctrl+Alt+K opens \u{b7} Esc closes");
        // No key opens it (a keymap with nothing bound): only Esc is named.
        assert_eq!(hint_text(&Keymap::default()), "Esc closes");
    }

    #[test]
    fn the_hint_is_left_out_of_a_short_window() {
        assert!(show_hint(800.0));
        assert!(show_hint(400.0));
        assert!(!show_hint(200.0));
        assert!(!show_hint(0.0));
        // The cut is where three rows would no longer fit with the line.
        let edge = PALETTE_TOP + 2.0 * PAD + FIELD_H + GAP + GAP + HINT_H + MIN_ROWS * ROW_H;
        assert!(show_hint(edge));
        assert!(!show_hint(edge - 1.0));
    }

    #[test]
    fn empty_query_lists_everything_in_registry_order() {
        let v = filter_actions("");
        assert_eq!(v.len(), listed().len());
        assert_eq!(v[0], Action::NewTab);
    }

    #[test]
    fn subsequence_matching_and_ranking() {
        assert!(match_score("zzz", "New local tab").is_none());
        assert!(match_score("nlt", "New local tab").is_some());
        assert!(match_score("NEW", "new local tab").is_some());
        let v = filter_actions("sidebar");
        assert!(v.contains(&Action::ToggleSidebar));
        // A scattered match elsewhere ("Focus pane ..." holds f, o, n, t in order) is found too,
        // but the three font-size actions, whose word starts with the query, come first.
        let v = filter_actions("font");
        assert!(
            v.iter()
                .take(3)
                .all(|a| matches!(a, Action::ChangeFontSize { .. })),
            "increase, decrease, reset first: {v:?}"
        );
        // A prefix beats a scattered match.
        assert!(
            match_score("new", "New bookmark").unwrap()
                < match_score("new", "Open a new thing").unwrap()
        );
        assert_eq!(filter_actions("settings").first(), Some(&Action::Settings));
    }

    fn quick(id: &str, name: &str, description: &str) -> QuickEntry {
        QuickEntry {
            id: id.into(),
            name: name.into(),
            description: description.into(),
        }
    }

    #[test]
    fn quick_commands_are_listed_after_the_actions_and_found_by_name_and_description() {
        let q = vec![
            quick("1", "Restart nginx", ""),
            quick("2", "disk", "show free space on every mount"),
            quick("3", "Tail logs", "follow the journal"),
        ];
        let all = filter_entries("", &q, &[]);
        assert_eq!(all.len(), listed().len() + 3);
        assert!(matches!(all[0], Entry::Action(_)));
        assert!(matches!(all.last(), Some(Entry::Quick(e)) if e.id == "3"));
        // By name, with the "Run quick command" wording.
        let hit = filter_entries("run quick restart", &q, &[]);
        assert!(
            matches!(hit.first(), Some(Entry::Quick(e)) if e.id == "1"),
            "{hit:?}"
        );
        let title = hit.first().map(Entry::title).unwrap_or_default();
        assert_eq!(title, "Run quick command: Restart nginx");
        // By description only.
        let hit = filter_entries("journal", &q, &[]);
        assert!(
            hit.iter()
                .any(|e| matches!(e, Entry::Quick(x) if x.id == "3"))
        );
        assert!(
            !hit.iter()
                .any(|e| matches!(e, Entry::Quick(x) if x.id == "1"))
        );
        // Typing "run quick" lists every quick command first.
        let hit = filter_entries("run quick", &q, &[]);
        assert!(
            hit.iter().take(3).all(|e| matches!(e, Entry::Quick(_))),
            "{hit:?}"
        );
        // A name match outranks a description match of another command.
        let q = vec![
            quick("a", "x", "backup the database"),
            quick("b", "backup", ""),
        ];
        let hit = filter_entries("backup", &q, &[]);
        let pos = |id: &str| {
            hit.iter()
                .position(|e| matches!(e, Entry::Quick(x) if x.id == id))
        };
        assert!(pos("b") < pos("a"), "{hit:?}");
    }

    #[test]
    fn saved_layouts_are_listed_and_filtered_by_name() {
        let layouts = vec![
            LayoutEntry {
                id: "l1".into(),
                name: "Dev workspace".into(),
                panes: 3,
            },
            LayoutEntry {
                id: "l2".into(),
                name: "Prod triage".into(),
                panes: 2,
            },
        ];
        let hit = filter_entries("layout dev", &[], &layouts);
        assert!(
            matches!(hit.first(), Some(Entry::Layout(l)) if l.id == "l1"),
            "{hit:?}"
        );
        assert_eq!(hit[0].title(), "Layout: Dev workspace");
        assert!(matches!(
            hit[0].request(),
            AppRequest::Run(Action::OpenLayout { ref id }) if id == "l1"
        ));
    }

    #[test]
    fn a_quick_entry_runs_the_action_for_its_id_and_a_hostile_name_is_one_clean_line() {
        let e = quick("id-1", "a\nb\u{202e}c", "");
        assert_eq!(e.action(), Action::RunQuickCommand { id: "id-1".into() });
        let t = e.title();
        assert!(!t.contains('\n') && !t.contains('\u{202e}'), "{t:?}");
    }

    #[test]
    fn spaces_in_the_query_are_ignored() {
        assert_eq!(
            match_score("new tab", "New local tab").is_some(),
            match_score("newtab", "New local tab").is_some()
        );
    }

    #[test]
    fn a_word_that_starts_with_the_query_beats_a_scattered_match() {
        // "quit" is a subsequence of "SSH quick connect" (q-u-i-ck-connec-t); Quit is what was meant.
        assert_eq!(filter_actions("quit").first(), Some(&Action::Quit));
        assert!(
            match_score("quit", "Quit NekoTerm").unwrap()
                < match_score("quit", "SSH quick connect").unwrap()
        );
        assert!(
            match_score("quit", "SSH quick connect").is_some(),
            "still found, after the real matches"
        );
        // Word starts count for later words too ("lock" finds "Lock the password vault" first).
        assert_eq!(filter_actions("lock").first(), Some(&Action::LockVault));
        // "vault" finds the saved passwords manager too, not only the lock action.
        assert!(filter_actions("vault").contains(&Action::Secrets));
        // "import" still selects Import / export first even with Import from ~/.ssh/config... present.
        assert_eq!(
            filter_actions("import").first(),
            Some(&Action::ImportExport)
        );
        // The palette has an entry for each: "Import bookmarks..." opens the dialog on Import.
        assert_eq!(
            filter_actions("import bookmarks").first(),
            Some(&Action::ImportBookmarks)
        );
    }

    #[test]
    fn discovered_shells_appear_in_palette_and_emit_open_shell_profile() {
        let shells = vec![nekoterm_core::shell::ShellProfile {
            id: "wsl:Ubuntu".into(),
            name: "Ubuntu (WSL)".into(),
            exec: "wsl.exe".into(),
            args: vec!["-d".into(), "Ubuntu".into()],
            kind: nekoterm_core::shell::ShellKind::Wsl,
        }];
        let hits = filter_entries_with_shells("ubuntu", &[], &shells);
        assert!(matches!(
            hits.first(),
            Some(Entry::Shell(p)) if p.id == "wsl:Ubuntu"
        ));
        assert_eq!(hits[0].title(), "New tab: WSL: Ubuntu");
        assert!(matches!(
            hits[0].request(),
            AppRequest::OpenShellProfile(p) if p.id == "wsl:Ubuntu"
        ));
    }

    #[test]
    fn empty_query_places_quick_commands_last_after_layouts_and_shells() {
        let shells = vec![nekoterm_core::shell::ShellProfile {
            id: "sh:tmux".into(),
            name: "tmux".into(),
            exec: "/usr/bin/tmux".into(),
            args: Vec::new(),
            kind: nekoterm_core::shell::ShellKind::Wsl,
        }];
        let layouts = vec![LayoutEntry {
            id: "lay-1".into(),
            name: "Dev".into(),
            panes: 2,
        }];
        let quick = vec![
            QuickEntry {
                id: "q1".into(),
                name: "alpha".into(),
                description: String::new(),
            },
            QuickEntry {
                id: "q2".into(),
                name: "zzz last one".into(),
                description: String::new(),
            },
        ];
        let hits =
            filter_all_entries_with_shells_and_layouts("", &quick, &layouts, &shells, &[], &[]);
        assert!(
            matches!(hits.last(), Some(Entry::Quick(q)) if q.id == "q2"),
            "empty query must end with the last quick command so Up wraps to it: {:?}",
            hits.last()
        );
    }

    fn tab(tab_id: u64, index: usize, title: &str, protocol: &str) -> TabEntry {
        TabEntry {
            tab_id,
            number: Some(index as u8 + 1),
            title: title.into(),
            protocol: protocol.into(),
            private: false,
        }
    }

    fn bm(id: &str, title: &str, destination: &str) -> BookmarkEntry {
        BookmarkEntry {
            id: id.into(),
            title: title.into(),
            destination: destination.into(),
        }
    }

    #[test]
    fn tabs_and_bookmarks_index_only_on_non_empty_query_and_actions_keep_priority() {
        let tabs = vec![
            tab(10, 0, "prod-web", "SSH"),
            tab(11, 1, "settings", "Local"),
        ];
        let bms = vec![
            bm("b1", "prod-db", "ops@10.0.1.5"),
            bm("b2", "import", "ops@import.example"),
        ];
        // Empty query keeps existing actions + quick-command order so Up wraps to the last item.
        let empty = filter_all_entries("", &[], &tabs, &bms);
        assert_eq!(empty.len(), listed().len());

        // Exact/word-start action names still win over tabs and bookmarks with matching titles.
        assert!(matches!(
            filter_all_entries("settings", &[], &tabs, &bms).first(),
            Some(Entry::Action(Action::Settings))
        ));
        assert!(matches!(
            filter_all_entries("import", &[], &tabs, &bms).first(),
            Some(Entry::Action(Action::ImportExport))
        ));
        assert!(matches!(
            filter_all_entries("split", &[], &tabs, &bms).first(),
            Some(Entry::Action(Action::SplitPane { .. }))
        ));

        // Typing a tab or server name jumps straight to it ahead of scattered action matches.
        let hit = filter_all_entries("prod", &[], &tabs, &bms);
        assert!(
            matches!(hit.first(), Some(Entry::Tab(t)) if t.tab_id == 10),
            "{hit:?}"
        );
        assert!(
            matches!(hit.get(1), Some(Entry::Bookmark(b)) if b.id == "b1"),
            "{hit:?}"
        );
        // Typing a destination host/address matches the bookmark.
        let by_ip = filter_all_entries("10.0.1.5", &[], &tabs, &bms);
        assert!(
            matches!(by_ip.first(), Some(Entry::Bookmark(b)) if b.id == "b1"),
            "{by_ip:?}"
        );
        // Hints and sanitization.
        assert_eq!(tabs[0].title(), "Switch to tab: prod-web");
        assert_eq!(tabs[0].hint(), "#1 \u{b7} SSH");
        // A tab the main row leaves out (a tmux window) has no number; the main-row place wins
        // over the workspace place.
        let window = TabEntry {
            number: None,
            ..tab(12, 3, "main \u{203a} 1 editor", "SSH")
        };
        assert_eq!(window.hint(), "SSH");
        let later = TabEntry {
            number: Some(3),
            ..tab(13, 4, "later", "")
        };
        assert_eq!(later.hint(), "#3");
        assert_eq!(bms[0].title(), "Connect: prod-db");
        assert_eq!(bms[0].hint(), "ops@10.0.1.5");
        let hostile = tab(99, 0, "a\nb\u{202e}c", "SSH\u{202e}");
        assert!(!hostile.title().contains('\n') && !hostile.title().contains('\u{202e}'));
        assert!(!hostile.hint().contains('\u{202e}'));
    }

    #[test]
    fn mouse_wheel_scroll_helper_clamps_without_stealing_selection() {
        assert_eq!(scroll_by(0, 3, 40, VISIBLE_ROWS), 3);
        assert_eq!(scroll_by(3, -10, 40, VISIBLE_ROWS), 0);
        assert_eq!(scroll_by(20, 50, 40, VISIBLE_ROWS), 40 - VISIBLE_ROWS);
        assert_eq!(scroll_by(0, 5, 5, VISIBLE_ROWS), 0);
        // Extremes never wrap or panic.
        assert_eq!(
            scroll_by(0, isize::MAX, 40, VISIBLE_ROWS),
            40 - VISIBLE_ROWS
        );
        assert_eq!(scroll_by(5, isize::MIN, 40, VISIBLE_ROWS), 0);
        assert_eq!(
            scroll_by(usize::MAX, 10, 40, VISIBLE_ROWS),
            40 - VISIBLE_ROWS
        );
        // Lines wheel: negative y scrolls down (positive row delta).
        assert!(wheel_delta_rows(ScrollDelta::Lines(gpui::point(0.0, -1.0))) > 0.0);
        assert!(wheel_delta_rows(ScrollDelta::Lines(gpui::point(0.0, 1.0))) < 0.0);
    }

    #[test]
    fn selected_row_detail_text_has_readable_contrast_on_all_themes() {
        for t in nekoterm_store::theme::builtin_themes() {
            let p = Palette::from_theme(&t);
            let fg = row_detail_color(true, &p);
            assert!(
                palette::contrast(fg, p.selected) >= 4.5,
                "{}: contrast {:.2}",
                t.name,
                palette::contrast(fg, p.selected)
            );
        }
    }

    #[cfg(all(test, not(windows)))]
    #[gpui::test]
    fn gpui_palette_wheel_scroll_and_quick_switch_work(cx: &mut gpui::TestAppContext) {
        let (pv, vcx): (Entity<CommandPalette>, &mut gpui::VisualTestContext) =
            cx.add_window_view(|w, cx| {
                let mut p = CommandPalette::new(w, false, cx);
                p.set_tabs(
                    vec![TabEntry {
                        tab_id: 42,
                        number: Some(1),
                        title: "alpha-srv".into(),
                        protocol: "SSH".into(),
                        private: false,
                    }],
                    cx,
                );
                p.set_store_entries(
                    Vec::new(),
                    vec![BookmarkEntry {
                        id: "bm-42".into(),
                        title: "beta-srv".into(),
                        destination: "ops@beta.example".into(),
                    }],
                    cx,
                );
                p
            });
        vcx.run_until_parked();
        // Scroll down with mouse wheel without changing keyboard selection (0).
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        pv.update_in(vcx, |p, w, cx| {
            let ev = ScrollWheelEvent {
                position: gpui::point(px(100.0), px(100.0)),
                delta: ScrollDelta::Lines(gpui::point(0.0, -2.0)),
                modifiers: gpui::Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
            };
            p.on_scroll_wheel(&ev, w, cx);
        });
        vcx.run_until_parked();
        pv.read_with(vcx, |p, _| {
            assert_eq!(p.selected, 0, "selection stays intact when scrolling");
            assert!(p.first > 0, "viewport scrolled down: {}", p.first);
        });
        // Filtering to bookmark/tab emits expected AppRequest.
        let reqs = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let reqs_c = reqs.clone();
        let _sub = vcx.update(|_w, cx| {
            cx.subscribe(&pv, move |_, req: &AppRequest, _| match req {
                AppRequest::SelectTab(id) => reqs_c.borrow_mut().push(format!("tab:{id}")),
                AppRequest::Run(Action::OpenBookmark { id }) => {
                    reqs_c.borrow_mut().push(format!("bm:{id}"))
                }
                _ => {}
            })
        });
        pv.update(vcx, |p, cx| {
            p.field.update(cx, |f, cx| f.set_text("alpha-srv", cx));
            p.results = filter_all_entries("alpha-srv", &p.quick, &p.tabs, &p.bookmarks);
            p.selected = 0;
            p.run_selected(cx);
        });
        pv.update(vcx, |p, cx| {
            p.field.update(cx, |f, cx| f.set_text("beta.example", cx));
            p.results = filter_all_entries("beta.example", &p.quick, &p.tabs, &p.bookmarks);
            p.selected = 0;
            p.run_selected(cx);
        });
        assert_eq!(*reqs.borrow(), vec!["tab:42", "bm:bm-42"]);
        // Non-finite wheel deltas are ignored without corrupting scroll_acc or first.
        pv.update_in(vcx, |p, w, cx| {
            p.first = 0;
            p.scroll_acc = 0.0;
            let ev = ScrollWheelEvent {
                position: gpui::point(px(100.0), px(100.0)),
                delta: ScrollDelta::Lines(gpui::point(0.0, f32::NAN)),
                modifiers: gpui::Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
            };
            p.on_scroll_wheel(&ev, w, cx);
            assert_eq!(p.first, 0);
            assert!(p.scroll_acc.is_finite());
        });
    }

    #[test]
    fn settings_pages_and_recent_quick_connects_are_indexed() {
        let settings = settings_entries();
        assert_eq!(settings.len(), crate::settings_ui::SECTIONS.len());
        assert_eq!(settings.len(), 13);

        let recents = vec![RecentEntry {
            raw_text: "ops@staging.example:2222".into(),
        }];
        let mru = PaletteMru::default();

        // Typing a Settings page name finds it and dispatches AppRequest::Open(DialogKind::Settings(_)).
        let hits = filter_all_entries_full(
            "background",
            &[],
            &[],
            &[],
            &[],
            &[],
            &settings,
            &recents,
            &mru,
        );
        let bg = hits
            .iter()
            .find(|e| matches!(e, Entry::Settings(s) if s.section == SettingsSection::Background))
            .expect("Settings: Background found");
        assert_eq!(bg.title(), "Settings: Background");
        assert!(matches!(
            bg.request(),
            AppRequest::Open(DialogKind::Settings(SettingsSection::Background))
        ));

        // Typing a recent quick-connect finds it and dispatches AppRequest::ConnectQuick.
        let r_hits = filter_all_entries_full(
            "staging.example",
            &[],
            &[],
            &[],
            &[],
            &[],
            &settings,
            &recents,
            &mru,
        );
        assert!(matches!(
            r_hits.first(),
            Some(Entry::Recent(r)) if r.raw_text == "ops@staging.example:2222"
        ));
        assert!(matches!(
            r_hits[0].request(),
            AppRequest::ConnectQuick(ref s) if s == "ops@staging.example:2222"
        ));
    }

    #[test]
    fn mru_floats_recent_items_on_empty_query_breaks_ties_and_never_records_tabs() {
        let settings = settings_entries();
        let recents = vec![RecentEntry {
            raw_text: "ops@prod.example".into(),
        }];
        let mut mru = PaletteMru::default();
        // TabEntry never produces an MRU key (even for non-private or private tabs).
        let priv_tab = Entry::Tab(TabEntry {
            tab_id: 7,
            number: Some(1),
            title: "secret".into(),
            protocol: "SSH".into(),
            private: true,
        });
        assert_eq!(priv_tab.mru_key(), None);

        // Cap at MRU_CAP (32).
        for i in 0..40 {
            mru.record(format!("action:dummy_{i}"));
        }
        assert_eq!(mru.keys().len(), MRU_CAP);
        assert_eq!(mru.rank("action:dummy_39"), Some(0));
        assert_eq!(mru.rank("action:dummy_0"), None);

        let mut mru = PaletteMru::default();
        let split_down = Entry::Action(Action::SplitPane {
            direction: crate::ui::tiles::SplitDirection::Down,
        });
        let bg_setting = Entry::Settings(SettingsEntry {
            section: SettingsSection::Background,
            title: "Background",
        });
        mru.record(split_down.mru_key().unwrap());
        mru.record(bg_setting.mru_key().unwrap());

        // Empty query puts MRU items at the top in MRU order (newest first).
        let empty = filter_all_entries_full("", &[], &[], &[], &[], &[], &settings, &recents, &mru);
        assert_eq!(empty[0], bg_setting);
        assert_eq!(empty[1], split_down);

        // Non-empty query: MRU boosts SplitPane::Down ahead of SplitPane::Right (same tier),
        // without letting a weak subsequence beat a word-start match.
        let split_hits =
            filter_all_entries_full("split", &[], &[], &[], &[], &[], &settings, &recents, &mru);
        assert_eq!(split_hits[0], split_down);

        // Prefix match ("quit") still beats an MRU item that is only a weak subsequence.
        let mut mru2 = PaletteMru::default();
        mru2.record(Entry::Action(Action::QuickConnect).mru_key().unwrap());
        let quit_hits =
            filter_all_entries_full("quit", &[], &[], &[], &[], &[], &settings, &recents, &mru2);
        assert_eq!(quit_hits[0], Entry::Action(Action::Quit));
    }

    #[test]
    fn deduplicate_recents_and_clear_recents_and_private_tab_hint() {
        let bms = vec![
            bm("b1", "prod-db", "ops@prod.example"),
            bm("b2", "bastion", "ops@bastion.example:2222"),
        ];
        let recents = vec![
            RecentEntry {
                raw_text: "  OPS@PROD.EXAMPLE ".into(),
            },
            RecentEntry {
                raw_text: "ops@adhoc.example".into(),
            },
            RecentEntry {
                raw_text: "ops@adhoc.example".into(),
            },
            RecentEntry {
                raw_text: "bastion".into(),
            },
            RecentEntry {
                raw_text: "ops@other.example".into(),
            },
        ];
        let deduped = deduplicate_recents(recents, &bms);
        assert_eq!(
            deduped
                .iter()
                .map(|r| r.raw_text.as_str())
                .collect::<Vec<_>>(),
            vec!["ops@adhoc.example", "ops@other.example"]
        );

        let mut mru = PaletteMru::default();
        mru.record("action:split_right".into());
        mru.record("recent:ops@adhoc.example".into());
        mru.record("settings:Appearance".into());
        mru.clear_recents();
        assert_eq!(mru.rank("recent:ops@adhoc.example"), None);
        assert_eq!(mru.rank("settings:Appearance"), Some(0));
        assert_eq!(mru.rank("action:split_right"), Some(1));

        let priv_ssh = TabEntry {
            tab_id: 1,
            number: Some(2),
            title: "secret".into(),
            protocol: "SSH".into(),
            private: true,
        };
        assert_eq!(priv_ssh.hint(), "#2 \u{b7} Private \u{b7} SSH");
        let priv_no_proto = TabEntry {
            tab_id: 2,
            number: None,
            title: "secret".into(),
            protocol: String::new(),
            private: true,
        };
        assert_eq!(priv_no_proto.hint(), "Private \u{b7} Tab");
    }

    #[test]
    fn ai_assistant_query_ranks_action_above_settings_while_settings_queries_rank_pages_first() {
        let settings = settings_entries();
        let mru = PaletteMru::default();

        // Typing "AI assistant" must rank Action::ToggleAiAssistant #1 (not Settings: AI assistant).
        let ai_hits = filter_all_entries_full(
            "AI assistant",
            &[],
            &[],
            &[],
            &[],
            &[],
            &settings,
            &[],
            &mru,
        );
        assert_eq!(
            ai_hits.first(),
            Some(&Entry::Action(Action::ToggleAiAssistant)),
            "expected ToggleAiAssistant first, got {:?}",
            ai_hits.iter().take(5).collect::<Vec<_>>()
        );
        assert!(
            ai_hits
                .iter()
                .any(|e| matches!(e, Entry::Settings(s) if s.section == SettingsSection::Ai)),
            "Settings: AI assistant should still be present in results"
        );

        // Explicit Settings queries rank the target Settings page #1.
        for (q, expected) in [
            ("Settings: AI assistant", SettingsSection::Ai),
            ("settings ai", SettingsSection::Ai),
            ("settings appearance", SettingsSection::Appearance),
        ] {
            let hits = filter_all_entries_full(q, &[], &[], &[], &[], &[], &settings, &[], &mru);
            assert!(
                matches!(hits.first(), Some(Entry::Settings(s)) if s.section == expected),
                "query {q:?}: expected Settings({expected:?}) first, got {:?}",
                hits.iter().take(5).collect::<Vec<_>>()
            );
        }

        // Plain "settings" still ranks Action::Settings #1.
        let s_hits =
            filter_all_entries_full("settings", &[], &[], &[], &[], &[], &settings, &[], &mru);
        assert_eq!(s_hits.first(), Some(&Entry::Action(Action::Settings)));
    }

    #[cfg(all(test, not(windows)))]
    #[gpui::test]
    fn gpui_async_mru_reload_keeps_row_zero_until_user_moves_selection(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut mru = PaletteMru::default();
        mru.record("quick:q-mru".into());
        let mru_for_first = mru.clone();

        // 1. User has not moved selection: async set_store_entries promotes MRU quick command
        //    to row 0, selection stays at 0 (does NOT chase Action::NewTab down), and Up wraps
        //    to the very last row.
        let (pv, vcx): (Entity<CommandPalette>, &mut gpui::VisualTestContext) =
            cx.add_window_view(|w, cx| {
                let mut p = CommandPalette::new(w, false, cx);
                p.set_mru(mru_for_first, cx);
                p
            });
        vcx.run_until_parked();
        pv.update(vcx, |p, cx| {
            assert_eq!(p.selected, 0);
            assert_eq!(p.results.first(), Some(&Entry::Action(Action::NewTab)));
            p.set_store_entries(
                vec![
                    quick("q-mru", "repeat counter", ""),
                    quick("q-last", "zzz last one", ""),
                ],
                Vec::new(),
                cx,
            );
            assert_eq!(p.selected, 0, "selection stays at row 0 on async MRU load");
            assert_eq!(p.first, 0);
            assert!(
                matches!(p.results.first(), Some(Entry::Quick(q)) if q.id == "q-mru"),
                "MRU quick command promoted to row 0: {:?}",
                p.results.first()
            );
        });
        pv.update_in(vcx, |p, w, cx| {
            let up = KeyDownEvent {
                keystroke: gpui::Keystroke::parse("up").unwrap(),
                is_held: false,
            };
            p.on_key(&up, w, cx);
            assert!(p.user_moved_selection);
            assert_eq!(
                p.selected,
                p.results.len() - 1,
                "Up from row 0 wraps to the very last row"
            );
            assert!(
                matches!(p.results.get(p.selected), Some(Entry::Quick(q)) if q.id == "q-last"),
                "last row is q-last: {:?}",
                p.results.get(p.selected)
            );
            assert!(p.first <= p.selected && p.selected < p.first + VISIBLE_ROWS);
        });

        // 2. If the user explicitly moved selection before async store entries arrive,
        //    refilter_keeping_selection preserves the moved row.
        let mru_for_second = mru;
        let (pv2, vcx2): (Entity<CommandPalette>, &mut gpui::VisualTestContext) = cx
            .add_window_view(|w, cx| {
                let mut p = CommandPalette::new(w, false, cx);
                p.set_mru(mru_for_second, cx);
                p
            });
        vcx2.run_until_parked();
        let moved_entry = pv2.update_in(vcx2, |p, w, cx| {
            let down = KeyDownEvent {
                keystroke: gpui::Keystroke::parse("down").unwrap(),
                is_held: false,
            };
            p.on_key(&down, w, cx);
            assert!(p.user_moved_selection);
            assert_eq!(p.selected, 1);
            p.results[1].clone()
        });
        pv2.update(vcx2, |p, cx| {
            p.set_store_entries(
                vec![
                    quick("q-mru", "repeat counter", ""),
                    quick("q-last", "zzz last one", ""),
                ],
                Vec::new(),
                cx,
            );
            assert_eq!(
                p.results.get(p.selected),
                Some(&moved_entry),
                "user-moved selection stays on the same entry after async reload"
            );
            assert_eq!(
                p.selected, 2,
                "entry shifted down by 1 due to MRU promotion"
            );
            // Editing the query resets user_moved_selection back to false and selection to 0.
            p.field.update(cx, |f, cx| f.insert_text("a", cx));
        });
        vcx2.run_until_parked();
        pv2.read_with(vcx2, |p, _| {
            assert!(!p.user_moved_selection);
            assert_eq!(p.selected, 0);
        });
    }
}
