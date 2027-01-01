//! A combo box: a text field that also offers a list to pick from. The text is free; the list
//! only helps. Typing narrows the list, Down opens it, Enter takes the highlighted entry (or the
//! typed text when nothing is highlighted), Esc closes the list first and then cancels.

use crate::ui::display::display_text;
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, srem};
use crate::ui::text_field::{FieldEvent, TextField};
use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, ParentElement, Render, ScrollHandle,
    StatefulInteractiveElement, Styled, Subscription, Window, anchored, deferred, div, point, px,
};

/// The entries to list for what is typed, from the lower-cased list (made once, not per key).
/// The first `preferred` entries are the ones offered when
/// nothing is typed (the installed monospace fonts); typing searches all of them, names that
/// start with the text before names that merely contain it.
pub fn combo_matches(lower: &[String], preferred: usize, query: &str) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return (0..preferred.min(lower.len()).min(MAX_ROWS)).collect();
    }
    let options = lower;
    let mut out: Vec<usize> = (0..options.len())
        .filter(|&i| lower[i].starts_with(&q))
        .collect();
    out.extend((0..options.len()).filter(|&i| !lower[i].starts_with(&q) && lower[i].contains(&q)));
    out.truncate(MAX_ROWS);
    out
}

/// Sanitize one combo option for display so hidden format / BiDi override characters cannot spoof UI text.
pub fn option_display_text(option: &str) -> String {
    display_text(option, 60)
}

/// Most entries ever listed (the list scrolls; a font list can hold hundreds).
pub const MAX_ROWS: usize = 100;

pub enum ComboEvent {
    /// The user typed (or pasted): the text is in the field.
    Typed,
    /// An entry was picked from the list (the field now holds it).
    Picked(String),
    /// Enter with the list closed or nothing highlighted.
    Submit,
    /// Esc with the list closed.
    Cancel,
}

pub struct Combo {
    field: Entity<TextField>,
    options: Vec<String>,
    /// `options`, lower-cased once.
    lower: Vec<String>,
    preferred: usize,
    open: bool,
    hi: Option<usize>,
    matches: Vec<usize>,
    palette: Palette,
    scroll: ScrollHandle,
    width: f32,
    _sub: Subscription,
}

impl EventEmitter<ComboEvent> for Combo {}

impl Focusable for Combo {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.field.read(cx).focus_handle(cx)
    }
}

const HEIGHT: f32 = 28.0;

impl Combo {
    pub fn new(
        field: Entity<TextField>,
        options: Vec<String>,
        preferred: usize,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> Combo {
        let sub = cx.subscribe(&field, |this, f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => {
                let q = f.read(cx).text().to_string();
                this.matches = combo_matches(&this.lower, this.preferred, &q);
                this.hi = None;
                this.open = !this.matches.is_empty();
                cx.emit(ComboEvent::Typed);
                cx.notify();
            }
            FieldEvent::Submit => {
                if this.open
                    && let Some(i) = this.hi
                {
                    this.pick(i, cx);
                } else {
                    this.open = false;
                    cx.emit(ComboEvent::Submit);
                }
                cx.notify();
            }
            FieldEvent::Cancel => {
                if this.open {
                    this.open = false;
                    cx.notify();
                } else {
                    cx.emit(ComboEvent::Cancel);
                }
            }
        });
        Combo {
            field,
            lower: options.iter().map(|o| o.to_lowercase()).collect(),
            options,
            preferred,
            open: false,
            hi: None,
            matches: Vec::new(),
            palette,
            scroll: ScrollHandle::new(),
            width: 260.0,
            _sub: sub,
        }
    }

    pub fn field(&self) -> &Entity<TextField> {
        &self.field
    }

    pub fn set_palette(&mut self, p: Palette) {
        self.palette = p;
    }

    pub fn set_width(&mut self, w: f32) {
        self.width = w;
    }

    pub fn set_options(&mut self, options: Vec<String>, preferred: usize, cx: &mut Context<Self>) {
        self.lower = options.iter().map(|o| o.to_lowercase()).collect();
        self.options = options;
        self.preferred = preferred;
        let q = self.field.read(cx).text().to_string();
        self.matches = combo_matches(&self.lower, self.preferred, &q);
        self.hi = None;
        cx.notify();
    }

    /// Close the list (a page switch, Esc).
    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            cx.notify();
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    fn pick(&mut self, match_index: usize, cx: &mut Context<Self>) {
        let Some(&oi) = self.matches.get(match_index) else {
            return;
        };
        let name = self.options[oi].clone();
        self.field.update(cx, |f, cx| f.set_text(&name, cx));
        self.open = false;
        cx.emit(ComboEvent::Picked(name));
        cx.notify();
    }

    /// The arrow button: open the list of preferred entries, or close it.
    fn toggle(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
        } else {
            self.matches = combo_matches(&self.lower, self.preferred, "");
            self.hi = None;
            self.open = !self.matches.is_empty();
        }
        cx.notify();
    }

    /// Up and Down while typing in the field: runs before the field sees the key (capture
    /// phase), so the keys move in the list and not the caret.
    fn on_capture_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if ks.modifiers.control || ks.modifiers.alt {
            return;
        }
        match ks.key.as_str() {
            "down" | "up" => {
                if !self.open {
                    let q = self.field.read(cx).text().to_string();
                    self.matches = combo_matches(&self.lower, self.preferred, &q);
                    self.open = !self.matches.is_empty();
                    self.hi = None;
                }
                let n = self.matches.len() as isize;
                if n > 0 {
                    let d = if ks.key == "down" { 1 } else { -1 };
                    let next = match self.hi {
                        None if d > 0 => 0,
                        None => n - 1,
                        Some(i) => (i as isize + d).clamp(0, n - 1),
                    };
                    self.hi = Some(next as usize);
                    self.scroll.scroll_to_item(next as usize);
                }
                cx.stop_propagation();
                cx.notify();
            }
            "tab" if self.open => {
                self.open = false;
                cx.notify();
            }
            _ => {}
        }
    }
}

impl Render for Combo {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette;
        let mut root = div()
            .id("combo")
            .relative()
            .w(px(self.width))
            .capture_key_down(
                cx.listener(|this, ev: &KeyDownEvent, _w, cx| this.on_capture_key(ev, cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(div().flex_1().min_w(px(0.0)).child(self.field.clone()))
                    .child(crate::ui::widgets::focus_ring(
                        div()
                            .id("combo-toggle")
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(HEIGHT))
                            .h(px(HEIGHT))
                            .rounded(px(R_CONTROL))
                            .border_1()
                            .border_color(hsla(p.border))
                            .bg(hsla(p.input_bg))
                            .text_size(srem(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .cursor_pointer()
                            .tab_index(0)
                            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
                                // Esc on the button closes the list and nothing else; Enter takes
                                // the highlighted entry.
                                match ev.keystroke.key.as_str() {
                                    "escape" if this.open => {
                                        this.close(cx);
                                        cx.stop_propagation();
                                    }
                                    "enter" if this.open && this.hi.is_some() => {
                                        if let Some(i) = this.hi {
                                            this.pick(i, cx);
                                        }
                                        cx.stop_propagation();
                                    }
                                    _ => {}
                                }
                            }))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle(cx)))
                            .child(if self.open { "\u{25b2}" } else { "\u{25bc}" }),
                        &p,
                    )),
            );
        if self.open {
            let mut list = div()
                .id("combo-list")
                .occlude()
                .w(px(self.width - HEIGHT - 4.0))
                .max_h(px(240.0))
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .py_1()
                .bg(hsla(p.raised))
                .border_1()
                .border_color(hsla(p.border))
                .rounded(px(R_CONTROL))
                .shadow_md()
                .text_size(srem(T_BODY))
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.open = false;
                    cx.notify();
                }));
            for (m, &oi) in self.matches.iter().enumerate() {
                let hi = self.hi == Some(m);
                let label = option_display_text(&self.options[oi]);
                let mut row = div()
                    .id(("combo-opt", m))
                    .px_2()
                    .h(px(24.0))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_color(hsla(if hi { p.selected_text } else { p.text }))
                    .child(label)
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if this.hi != Some(m) {
                            this.hi = Some(m);
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| this.pick(m, cx)));
                if hi {
                    row = row.bg(hsla(p.selected));
                }
                list = list.child(row);
            }
            root = root.child(
                deferred(
                    anchored()
                        .offset(point(px(0.0), px(HEIGHT + 2.0)))
                        .snap_to_window_with_margin(px(4.0))
                        .child(list),
                )
                .with_priority(10),
            );
        }
        root
    }
}

/// Build a combo around a new text field.
pub fn new_combo(
    id: &'static str,
    text: &str,
    placeholder: &str,
    options: Vec<String>,
    preferred: usize,
    palette: Palette,
    cx: &mut App,
) -> Entity<Combo> {
    let field = cx.new(|cx| {
        TextField::new(id, cx)
            .placeholder(placeholder.to_string())
            .with_text(text)
    });
    cx.new(|cx| Combo::new(field, options, preferred, palette, cx))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn o(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_lowercase()).collect()
    }

    #[test]
    fn nothing_typed_offers_only_the_preferred_entries() {
        let opts = o(&["Cascadia Mono", "Consolas", "Arial", "Segoe UI"]);
        assert_eq!(combo_matches(&opts, 2, ""), vec![0, 1]);
        assert_eq!(combo_matches(&opts, 2, "   "), vec![0, 1]);
    }

    #[test]
    fn typing_searches_all_entries_prefix_matches_first() {
        let opts = o(&[
            "Cascadia Mono",
            "Consolas",
            "Arial",
            "Segoe UI",
            "Mono Lisa",
        ]);
        assert_eq!(
            combo_matches(&opts, 2, "mono"),
            vec![4, 0],
            "prefix, then contains"
        );
        assert_eq!(combo_matches(&opts, 2, "ARIAL"), vec![2], "any case");
        assert!(combo_matches(&opts, 2, "zzz").is_empty());
    }

    #[test]
    fn the_list_is_capped() {
        let many: Vec<String> = (0..500).map(|i| format!("font {i}")).collect();
        assert_eq!(combo_matches(&many, 400, "").len(), MAX_ROWS);
        assert_eq!(combo_matches(&many, 400, "font").len(), MAX_ROWS);
    }
    #[test]
    fn a_preferred_count_larger_than_the_list_is_clamped() {
        assert_eq!(combo_matches(&o(&["a"]), 5, ""), vec![0]);
    }

    #[test]
    fn option_display_text_strips_bidi_override_and_control_chars() {
        let poisoned = "ops\u{202E}evil\nline2\u{200B}";
        let clean = option_display_text(poisoned);
        assert!(!clean.contains('\u{202E}'));
        assert!(!clean.contains('\u{200B}'));
        assert!(!clean.contains('\n'));
        assert_eq!(clean, "opsevil line2");
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn combo_render_opens_with_sanitized_bidi_option(cx: &mut gpui::TestAppContext) {
        struct Host {
            combo: Entity<Combo>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full().child(self.combo.clone())
            }
        }
        let p = Palette::from_theme(&nekoterm_store::theme::builtin_themes()[0]);
        let (host, cx): (_, &mut gpui::VisualTestContext) = cx.add_window_view(|_window, cx| {
            let combo = new_combo(
                "test-combo",
                "",
                "folder",
                vec!["Ops\u{202E}admin".into()],
                1,
                p,
                cx,
            );
            combo.update(cx, |c, cx| c.toggle(cx));
            Host { combo }
        });
        cx.run_until_parked();
        host.read_with(cx, |h, cx| {
            let c = h.combo.read(cx);
            assert!(c.is_open());
            assert_eq!(c.matches, vec![0]);
            assert!(!option_display_text(&c.options[0]).contains('\u{202E}'));
        });
    }
}
