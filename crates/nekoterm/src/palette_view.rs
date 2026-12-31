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
use crate::app::{AppRequest, KeymapGlobal};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::{T_BODY, T_CAPTION};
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
        match (self.number, proto.is_empty()) {
            (Some(n), true) => format!("#{n}"),
            (Some(n), false) => format!("#{n} \u{b7} {proto}"),
            (None, _) => proto,
        }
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

/// One row of the palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Action(Action),
    Quick(QuickEntry),
    Layout(LayoutEntry),
    Shell(nekoterm_core::shell::ShellProfile),
    Tab(TabEntry),
    Bookmark(BookmarkEntry),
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
        }
    }
}

/// Added to a description or detail match so that a name match always ranks first.
const DESCRIPTION_PENALTY: usize = 5000;
/// Added to tab/bookmark title matches so exact/word-start app actions keep priority.
const SWITCH_PENALTY: usize = 10;

/// Rows matching `query`: actions, quick commands, saved layouts, discovered shells, and (when
/// `query` is non-empty) open tabs and saved bookmarks.
pub fn filter_all_entries_with_shells_and_layouts(
    query: &str,
    quick: &[QuickEntry],
    layouts: &[LayoutEntry],
    shells: &[nekoterm_core::shell::ShellProfile],
    tabs: &[TabEntry],
    bookmarks: &[BookmarkEntry],
) -> Vec<Entry> {
    let mut v: Vec<(usize, usize, Entry)> = listed()
        .into_iter()
        .enumerate()
        .filter_map(|(i, a)| action_score(query, &a).map(|s| (s, i, Entry::Action(a))))
        .collect();
    let mut base = v.len() + listed().len();
    for (i, l) in layouts.iter().enumerate() {
        if let Some(s) = match_score(query, &l.title()) {
            v.push((s, base + i, Entry::Layout(l.clone())));
        }
    }
    base += layouts.len();
    for (i, sh) in shells.iter().enumerate() {
        let entry = Entry::Shell(sh.clone());
        let title = entry.title();
        if let Some(s) = match_score(query, &title) {
            v.push((s, base + i, entry));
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
            v.push((s, base + i, Entry::Quick(q.clone())));
        }
    }
    base += quick.len();
    if !query.trim().is_empty() {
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
                v.push((s, base + i, Entry::Tab(t.clone())));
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
                v.push((s, base + i, Entry::Bookmark(b.clone())));
            }
        }
    }
    v.sort_by_key(|(s, i, _)| (*s, *i));
    v.into_iter().map(|(_, _, e)| e).collect()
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
    selected: usize,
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
        let sub = cx.subscribe_in(
            &field,
            window,
            |this, f, ev: &FieldEvent, _window, cx| match ev {
                FieldEvent::Changed => {
                    let q = f.read(cx).text().to_string();
                    this.results = filter_all_entries_with_shells_and_layouts(
                        &q,
                        &this.quick,
                        &this.layouts,
                        &this.shells,
                        &this.tabs,
                        &this.bookmarks,
                    );
                    this.selected = 0;
                    this.first = 0;
                    this.scroll_acc = 0.0;
                    cx.notify();
                }
                FieldEvent::Submit => this.run_selected(cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            },
        );
        field.update(cx, |f, _| f.focus(window));
        CommandPalette {
            field,
            focus: cx.focus_handle(),
            results: filter_all_entries_with_shells_and_layouts("", &[], &[], &[], &[], &[]),
            quick: Vec::new(),
            layouts: Vec::new(),
            shells: Vec::new(),
            tabs: Vec::new(),
            bookmarks: Vec::new(),
            selected: 0,
            first: 0,
            scroll_acc: 0.0,
            log_ended,
            _sub: sub,
        }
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
        let keep = self.results.get(self.selected).cloned();
        let q = self.field.read(cx).text().to_string();
        self.results = filter_all_entries_with_shells_and_layouts(
            &q,
            &self.quick,
            &self.layouts,
            &self.shells,
            &self.tabs,
            &self.bookmarks,
        );
        self.selected = keep
            .and_then(|k| self.results.iter().position(|r| *r == k))
            .unwrap_or(0);
        self.first = scroll_into_view(self.first, self.selected, self.results.len(), VISIBLE_ROWS);
        cx.notify();
    }

    /// The open tabs available for quick switching.
    pub fn set_tabs(&mut self, tabs: Vec<TabEntry>, cx: &mut Context<Self>) {
        self.tabs = tabs;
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
        // The root closes the palette before it runs the request.
        cx.emit(e.request());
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
                }
                self.first =
                    scroll_into_view(self.first, self.selected, self.results.len(), VISIBLE_ROWS);
                cx.stop_propagation();
                cx.notify();
            }
            "up" => {
                if !self.results.is_empty() {
                    self.selected = (self.selected + self.results.len() - 1) % self.results.len();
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
        for (i, a) in self
            .results
            .iter()
            .enumerate()
            .skip(first)
            .take(VISIBLE_ROWS)
        {
            let sel = i == self.selected;
            let right = match a {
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
            };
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
                    .text_size(px(T_CAPTION))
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
                .text_size(px(T_CAPTION))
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
            .text_size(px(T_BODY))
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
}
