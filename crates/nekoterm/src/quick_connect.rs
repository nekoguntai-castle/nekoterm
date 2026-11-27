//! The quick-connect bar (Ctrl+Shift+N): `[user@]host[:port]` or an ssh_config alias, with
//! suggestions from the store's quick-connect history and a "save as bookmark" action.

use crate::app::{self, AppRequest};
use crate::ui::palette::{self, hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button};
use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, Window, div, px,
};

pub enum QuickEvent {
    /// Connect to this text.
    Connect(String),
    Cancel,
}

/// History entries that start with (or contain) what was typed, most recent first, capped.
pub fn suggestions(history: &[String], typed: &str, max: usize) -> Vec<String> {
    let t = typed.trim().to_lowercase();
    let mut starts: Vec<String> = Vec::new();
    let mut contains: Vec<String> = Vec::new();
    for h in history {
        let l = h.to_lowercase();
        if l == t {
            continue;
        }
        if t.is_empty() || l.starts_with(&t) {
            starts.push(h.clone());
        } else if l.contains(&t) {
            contains.push(h.clone());
        }
    }
    starts.extend(contains);
    starts.truncate(max);
    starts
}

pub struct QuickConnect {
    field: Entity<TextField>,
    history: Vec<String>,
    shown: Vec<String>,
    selected: Option<usize>,
    error: Option<String>,
    _sub: Subscription,
}

impl EventEmitter<QuickEvent> for QuickConnect {}
impl EventEmitter<AppRequest> for QuickConnect {}

impl Focusable for QuickConnect {
    fn focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.field.read(cx).focus_handle(cx)
    }
}

impl QuickConnect {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> QuickConnect {
        let field = cx.new(|cx| {
            TextField::new("quick-connect-field", cx)
                .placeholder("user@host:port or ssh_config alias")
        });
        let sub = cx.subscribe_in(
            &field,
            window,
            |this, f, ev: &FieldEvent, _window, cx| match ev {
                FieldEvent::Changed => {
                    this.error = None;
                    let typed = f.read(cx).text().to_string();
                    this.shown = suggestions(&this.history, &typed, 6);
                    this.selected = None;
                    cx.notify();
                }
                FieldEvent::Submit => {
                    let text = match this.selected.and_then(|i| this.shown.get(i)) {
                        Some(s) => s.clone(),
                        None => this.field.read(cx).text().trim().to_string(),
                    };
                    if text.is_empty() {
                        cx.emit(QuickEvent::Cancel);
                    } else {
                        cx.emit(QuickEvent::Connect(text));
                    }
                }
                FieldEvent::Cancel => cx.emit(QuickEvent::Cancel),
            },
        );
        field.update(cx, |f, _| f.focus(window));
        let mut q = QuickConnect {
            field,
            history: Vec::new(),
            shown: Vec::new(),
            selected: None,
            error: None,
            _sub: sub,
        };
        q.load_history(cx);
        q
    }

    fn load_history(&mut self, cx: &mut Context<Self>) {
        app::with_store(
            cx,
            |s| {
                s.store()
                    .recent_quick_connects(50)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|e| e.text)
                    .collect::<Vec<String>>()
            },
            |this, h, cx| {
                this.history = h.unwrap_or_default();
                let typed = this.field.read(cx).text().to_string();
                this.shown = suggestions(&this.history, &typed, 6);
                cx.notify();
            },
        );
    }

    pub fn set_error(&mut self, e: Option<String>, cx: &mut Context<Self>) {
        self.error = e;
        cx.notify();
    }

    pub fn text(&self, cx: &gpui::App) -> String {
        self.field.read(cx).text().trim().to_string()
    }

    pub fn set_text(&mut self, t: &str, cx: &mut Context<Self>) {
        self.field.update(cx, |f, cx| f.set_text(t, cx));
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let n = self.shown.len();
        match ev.keystroke.key.as_str() {
            "down" if n > 0 => {
                self.selected = Some(self.selected.map_or(0, |i| (i + 1).min(n - 1)));
                cx.stop_propagation();
                cx.notify();
            }
            "up" if n > 0 => {
                self.selected = match self.selected {
                    Some(0) | None => None,
                    Some(i) => Some(i - 1),
                };
                cx.stop_propagation();
                cx.notify();
            }
            _ => {}
        }
    }
}

impl Render for QuickConnect {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.field.update(cx, |f, _| f.set_palette(p));
        let mut col = div()
            .id("quick-connect")
            .on_key_down(cx.listener(Self::on_key))
            .flex()
            .flex_col()
            .w_full()
            .px(px(10.0))
            .py(px(6.0))
            .gap(px(4.0))
            .flex_none()
            .bg(hsla(p.raised))
            .border_b_1()
            .border_color(hsla(p.border))
            .text_size(px(13.0))
            .text_color(hsla(p.text))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_color(hsla(p.text_dim))
                            .child(crate::streams::quick::label_for(&self.text(cx))),
                    )
                    .child(div().flex_1().child(self.field.clone()))
                    .child(button(
                        "qc-save",
                        "Save as bookmark",
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|this, _e, _w, cx| {
                            let t = this.text(cx);
                            if !t.is_empty() {
                                cx.emit(AppRequest::SaveQuickAsBookmark(t));
                            }
                        }),
                    )),
            );
        for (i, s) in self.shown.iter().enumerate() {
            let sel = self.selected == Some(i);
            let text = s.clone();
            col = col.child(
                div()
                    .id(("qc-suggest", i))
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded(px(3.0))
                    .cursor_pointer()
                    .bg(hsla(if sel { p.selected } else { p.raised }))
                    .text_color(hsla(if sel { p.selected_text } else { p.text_dim }))
                    .child(s.clone())
                    .on_click(cx.listener(move |_this, _e, _w, cx| {
                        cx.emit(QuickEvent::Connect(text.clone()))
                    })),
            );
        }
        if let Some(e) = &self.error {
            col = col.child(div().text_color(hsla(p.danger)).child(e.clone()));
        }
        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h() -> Vec<String> {
        [
            "alice@web.example.com",
            "bob@db.example.com:2222",
            "web-staging",
            "root@10.0.0.5",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    #[test]
    fn empty_input_shows_the_most_recent_first_capped() {
        assert_eq!(
            suggestions(&h(), "", 2),
            vec!["alice@web.example.com", "bob@db.example.com:2222"]
        );
    }

    #[test]
    fn prefix_matches_come_before_substring_matches() {
        let s = suggestions(&h(), "web", 6);
        assert_eq!(s, vec!["web-staging", "alice@web.example.com"]);
    }

    #[test]
    fn an_exact_match_is_not_suggested_and_case_is_ignored() {
        assert!(suggestions(&h(), "WEB-STAGING", 6).is_empty());
        assert_eq!(suggestions(&h(), "ROOT", 6), vec!["root@10.0.0.5"]);
        assert!(suggestions(&h(), "zzz", 6).is_empty());
    }
}
