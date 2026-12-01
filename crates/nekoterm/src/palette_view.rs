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
use crate::ui::palette::{self, hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, Window, div, px,
};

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
        .filter_map(|(i, a)| match_score(query, &a.title()).map(|s| (s, i, a)))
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

/// One row of the palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Action(Action),
    Quick(QuickEntry),
    Shell(nekoterm_core::shell::ShellProfile),
}

impl Entry {
    pub fn title(&self) -> String {
        match self {
            Entry::Action(a) => a.title(),
            Entry::Quick(q) => q.title(),
            Entry::Shell(s) => format!("New tab: {}", crate::shell_picker::shell_label(s)),
        }
    }

    pub fn request(&self) -> AppRequest {
        match self {
            Entry::Action(a) => AppRequest::Run(a.clone()),
            Entry::Quick(q) => AppRequest::Run(q.action()),
            Entry::Shell(s) => AppRequest::OpenShellProfile(s.clone()),
        }
    }
}

/// Added to a description match so that a name match always ranks first.
const DESCRIPTION_PENALTY: usize = 5000;

/// Rows matching `query`: actions, then quick commands, each group in its own order when the
/// scores tie. A quick command matches by its title ("Run quick command: name", so typing "run
/// quick" lists them all) or by its description.
#[cfg(test)]
pub fn filter_entries(query: &str, quick: &[QuickEntry]) -> Vec<Entry> {
    filter_entries_with_shells(query, quick, &[])
}

/// Rows matching `query`: actions, then quick commands, then discovered shells.
pub fn filter_entries_with_shells(
    query: &str,
    quick: &[QuickEntry],
    shells: &[nekoterm_core::shell::ShellProfile],
) -> Vec<Entry> {
    let mut v: Vec<(usize, usize, Entry)> = listed()
        .into_iter()
        .enumerate()
        .filter_map(|(i, a)| match_score(query, &a.title()).map(|s| (s, i, Entry::Action(a))))
        .collect();
    let base = v.len() + listed().len();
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
    let shell_base = base + quick.len();
    for (i, sh) in shells.iter().enumerate() {
        let entry = Entry::Shell(sh.clone());
        let title = entry.title();
        if let Some(s) = match_score(query, &title) {
            v.push((s, shell_base + i, entry));
        }
    }
    v.sort_by_key(|(s, i, _)| (*s, *i));
    v.into_iter().map(|(_, _, e)| e).collect()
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
    shells: Vec<nekoterm_core::shell::ShellProfile>,
    selected: usize,
    /// The first row drawn (see [`scroll_into_view`]).
    first: usize,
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
                    this.results = filter_entries_with_shells(&q, &this.quick, &this.shells);
                    this.selected = 0;
                    this.first = 0;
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
            results: filter_entries_with_shells("", &[], &[]),
            quick: Vec::new(),
            shells: Vec::new(),
            selected: 0,
            first: 0,
            log_ended,
            _sub: sub,
        }
    }

    /// The quick commands read from the store: listed from now on. The query typed meanwhile
    /// stays; the selection stays on the same row when that row is still there.
    pub fn set_quick(&mut self, quick: Vec<QuickEntry>, cx: &mut Context<Self>) {
        self.quick = quick;
        self.refresh_results(cx);
    }

    /// Discovered local shells: listed as `"New tab: <shell>"` entries.
    pub fn set_shells(
        &mut self,
        shells: Vec<nekoterm_core::shell::ShellProfile>,
        cx: &mut Context<Self>,
    ) {
        self.shells = shells;
        self.refresh_results(cx);
    }

    fn refresh_results(&mut self, cx: &mut Context<Self>) {
        let keep = self.results.get(self.selected).cloned();
        let q = self.field.read(cx).text().to_string();
        self.results = filter_entries_with_shells(&q, &self.quick, &self.shells);
        self.selected = keep
            .and_then(|k| self.results.iter().position(|r| *r == k))
            .unwrap_or(0);
        self.first = scroll_into_view(self.first, self.selected, self.results.len(), VISIBLE_ROWS);
        cx.notify();
    }

    fn run_selected(&mut self, cx: &mut Context<Self>) {
        let Some(e) = self.results.get(self.selected) else {
            return;
        };
        let req = e.request();
        // The root closes the palette before running the request.
        cx.emit(req);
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
        let keymap = cx
            .try_global::<KeymapGlobal>()
            .map(|k| k.0.clone())
            .unwrap_or_default();
        let mut list = div().flex().flex_col().overflow_hidden();
        if self.results.is_empty() {
            list = list.child(
                div()
                    .p(px(10.0))
                    .text_color(hsla(p.text_dim))
                    .child("No matching command"),
            );
        }
        // The selected row is always among the rows drawn.
        let first = scroll_into_view(self.first, self.selected, self.results.len(), VISIBLE_ROWS);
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
                Entry::Action(x) => keymap.label(x).unwrap_or_default(),
                Entry::Quick(q) => keymap
                    .label(&q.action())
                    .unwrap_or_else(|| crate::ui::display::display_text(&q.description, 36)),
                Entry::Shell(s) => crate::shell_picker::kind_badge(s.kind).to_string(),
            };
            let title = match a {
                Entry::Action(x) if self.log_ended && *x == Action::ToggleLogging => {
                    format!("{} (session ended)", x.title())
                }
                other => other.title(),
            };
            list = list.child(
                div()
                    .id(("palette-row", i))
                    .flex()
                    .flex_row()
                    .justify_between()
                    .px(px(10.0))
                    .py(px(5.0))
                    .bg(hsla(if sel { p.selected } else { p.raised }))
                    .text_color(hsla(if sel { p.selected_text } else { p.text }))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _e, _window, cx| {
                        this.selected = i;
                        this.run_selected(cx);
                    }))
                    .child(title)
                    .child(div().text_color(hsla(p.text_dim)).child(right)),
            );
        }
        if total > VISIBLE_ROWS {
            let last = (first + VISIBLE_ROWS).min(total);
            list = list.child(
                div()
                    .px(px(10.0))
                    .py(px(3.0))
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Rows {}-{} of {total}", first + 1, last)),
            );
        }
        let hint = show_hint(f32::from(window.viewport_size().height)).then(|| {
            div()
                .px(px(10.0))
                .text_size(px(11.0))
                .text_color(hsla(p.text_dim))
                .child(hint_text(&keymap))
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
            .bg(hsla(p.raised))
            .border_1()
            .border_color(hsla(p.border))
            .rounded(px(8.0))
            .shadow_lg()
            .text_size(px(13.0))
            .child(self.field.clone())
            .child(list)
            .children(hint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(hint_text(&km), "Ctrl+Shift+P opens \u{b7} Esc closes");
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
        let all = filter_entries("", &q);
        assert_eq!(all.len(), listed().len() + 3);
        assert!(matches!(all[0], Entry::Action(_)));
        assert!(matches!(all.last(), Some(Entry::Quick(e)) if e.id == "3"));
        // By name, with the "Run quick command" wording.
        let hit = filter_entries("run quick restart", &q);
        assert!(
            matches!(hit.first(), Some(Entry::Quick(e)) if e.id == "1"),
            "{hit:?}"
        );
        let title = hit.first().map(Entry::title).unwrap_or_default();
        assert_eq!(title, "Run quick command: Restart nginx");
        // By description only.
        let hit = filter_entries("journal", &q);
        assert!(
            hit.iter()
                .any(|e| matches!(e, Entry::Quick(x) if x.id == "3"))
        );
        assert!(
            !hit.iter()
                .any(|e| matches!(e, Entry::Quick(x) if x.id == "1"))
        );
        // Typing "run quick" lists every quick command first.
        let hit = filter_entries("run quick", &q);
        assert!(
            hit.iter().take(3).all(|e| matches!(e, Entry::Quick(_))),
            "{hit:?}"
        );
        // A name match outranks a description match of another command.
        let q = vec![
            quick("a", "x", "backup the database"),
            quick("b", "backup", ""),
        ];
        let hit = filter_entries("backup", &q);
        let pos = |id: &str| {
            hit.iter()
                .position(|e| matches!(e, Entry::Quick(x) if x.id == id))
        };
        assert!(pos("b") < pos("a"), "{hit:?}");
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
        // "import" still selects Import / export first even with Import from ~/.ssh/config... present.
        assert_eq!(
            filter_actions("import").first(),
            Some(&Action::ImportExport)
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
}
