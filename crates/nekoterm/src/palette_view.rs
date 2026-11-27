//! Command palette (Ctrl+Shift+P): every action with its current shortcut, filtered as
//! you type, Up/Down/Enter/Esc.

use crate::actions::{Action, listed};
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
pub fn filter_actions(query: &str) -> Vec<Action> {
    let mut v: Vec<(usize, usize, Action)> = listed()
        .into_iter()
        .enumerate()
        .filter_map(|(i, a)| match_score(query, &a.title()).map(|s| (s, i, a)))
        .collect();
    v.sort_by_key(|(s, i, _)| (*s, *i));
    v.into_iter().map(|(_, _, a)| a).collect()
}

pub struct CommandPalette {
    field: Entity<TextField>,
    focus: FocusHandle,
    results: Vec<Action>,
    selected: usize,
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
                    this.results = filter_actions(&q);
                    this.selected = 0;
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
            results: filter_actions(""),
            selected: 0,
            log_ended,
            _sub: sub,
        }
    }

    fn run_selected(&mut self, cx: &mut Context<Self>) {
        let Some(a) = self.results.get(self.selected).cloned() else {
            return;
        };
        // The root closes the palette before it runs the action.
        cx.emit(AppRequest::Run(a));
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        match ev.keystroke.key.as_str() {
            "down" => {
                if !self.results.is_empty() {
                    self.selected = (self.selected + 1) % self.results.len();
                }
                cx.stop_propagation();
                cx.notify();
            }
            "up" => {
                if !self.results.is_empty() {
                    self.selected = (self.selected + self.results.len() - 1) % self.results.len();
                }
                cx.stop_propagation();
                cx.notify();
            }
            _ => {}
        }
    }
}

impl Render for CommandPalette {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.field.update(cx, |f, _| f.set_palette(p));
        let keymap = cx
            .try_global::<KeymapGlobal>()
            .map(|k| k.0.clone())
            .unwrap_or_default();
        let mut list = div().flex().flex_col().max_h(px(360.0)).overflow_hidden();
        if self.results.is_empty() {
            list = list.child(
                div()
                    .p(px(10.0))
                    .text_color(hsla(p.text_dim))
                    .child("No matching command"),
            );
        }
        for (i, a) in self.results.iter().take(14).enumerate() {
            let sel = i == self.selected;
            let act = a.clone();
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
                        this.selected = this.results.iter().position(|x| *x == act).unwrap_or(0);
                        this.run_selected(cx);
                    }))
                    .child(if self.log_ended && *a == Action::ToggleLogging {
                        format!("{} (session ended)", a.title())
                    } else {
                        a.title()
                    })
                    .child(
                        div()
                            .text_color(hsla(p.text_dim))
                            .child(keymap.label(a).unwrap_or_default()),
                    ),
            );
        }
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
