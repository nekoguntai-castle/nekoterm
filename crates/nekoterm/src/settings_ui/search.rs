//! Search, the "changed" marker with per-setting reset, and "revert since opened" for the
//! Settings dialog (`docs/ui-design.md`, section 3, principles 4 and 5). A child of the dialog
//! so it shares its `queue`/write plumbing.
//!
//! The changed dot, "Reset to default" and revert compare against the dialog's own copy of the
//! settings and the snapshot taken when it opened, so a change made elsewhere while Settings is
//! open is not reflected. Keyboard shortcuts and the secrets storage choice are not reverted.
//!
//! Keyboard: the search field is focused when Settings opens. A printable key typed while the
//! dialog has the keyboard but no text field does (a section button, a checkbox) goes to the
//! search field. Up/Down move the selection in the results, Enter opens the selected one, Esc
//! clears the search and, with nothing to clear, closes the dialog. Focus only moves inside the
//! dialog, in direct response to the user's keys (the rule in `ui/focus.rs`).

use super::{SettingsDialog, Write};
use crate::app::{AppRequest, SettingsSection};
use crate::ui::palette::{Palette, hsla};
use crate::ui::scroll::ensure_visible;
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{ButtonKind, button, focus_ring, message};
use gpui::{
    AnyElement, App, Context, Div, ElementId, Focusable, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled, Window, canvas, div, px,
};
use nekoterm_store::settings::AppSettings;
use nekoterm_store::settings_registry::{self as registry, Page, SettingInfo};
use std::sync::Arc;
use std::time::Duration;

/// How long a row stays highlighted after it was opened from the search results.
const HIGHLIGHT: Duration = Duration::from_millis(1800);

pub fn section_of(p: Page) -> SettingsSection {
    match p {
        Page::General => SettingsSection::General,
        Page::Terminal => SettingsSection::Terminal,
        Page::Logging => SettingsSection::Logging,
        Page::Themes => SettingsSection::Themes,
        Page::Keybindings => SettingsSection::Keybindings,
        Page::Secrets => SettingsSection::Secrets,
    }
}

/// The scroll area's child that holds result `sel`: its first child is the scrollbar overlay,
/// the result rows follow with nothing between them.
pub fn result_child_index(sel: usize) -> usize {
    sel + 1
}

/// Move the selected result (clamped, no wrap).
pub fn step_selection(cur: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    (cur as isize + delta).clamp(0, len as isize - 1) as usize
}

/// The text a key press types into the search field when no text field has the keyboard: only
/// what the key event itself carries (`key_char`), so a key with no text does nothing. Letters
/// and digits only (Space and Enter belong to the focused button or checkbox), and never with
/// Ctrl, Alt or the platform key held.
pub fn typed_char(key_char: Option<&str>, ctrl: bool, alt: bool, platform: bool) -> Option<String> {
    if ctrl || alt || platform {
        return None;
    }
    let text = key_char?;
    let mut it = text.chars();
    match (it.next(), it.next()) {
        (Some(c), None) if c.is_alphanumeric() => Some(text.to_string()),
        _ => None,
    }
}

impl SettingsDialog {
    /// Whether a text field, number field or drop-down of this dialog has the keyboard.
    fn text_input_focused(&self, window: &Window, cx: &App) -> bool {
        let Some(f) = window.focused(cx) else {
            return false;
        };
        let l = &self.log_ui;
        let handles = [
            self.search.read(cx).focus_handle(cx),
            self.font_text.read(cx).focus_handle(cx),
            self.shell.read(cx).focus_handle(cx),
            self.shell_args.read(cx).focus_handle(cx),
            self.import_path.read(cx).focus_handle(cx),
            self.export_path.read(cx).focus_handle(cx),
            l.directory.read(cx).focus_handle(cx),
            l.pattern.read(cx).focus_handle(cx),
            self.size.read(cx).focus_handle(cx),
            self.scrollback.read(cx).focus_handle(cx),
            self.hist_conn.read(cx).focus_handle(cx),
            self.hist_quick.read(cx).focus_handle(cx),
            self.auto_lock.read(cx).focus_handle(cx),
            l.rotate.read(cx).focus_handle(cx),
            l.keep.read(cx).focus_handle(cx),
            self.font.read(cx).focus_handle(cx),
            self.theme.read(cx).focus_handle(cx),
        ];
        handles.contains(&f)
    }

    /// Key handling for search; `true` when the key was used.
    pub(super) fn search_key(
        &mut self,
        ev: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        let in_input = self.text_input_focused(window, cx);
        // TEMPORARY trace (NEKOTERM_PERF=1): what reaches the dialog's key handler.
        crate::stats::trace(&format!(
            "settings-key key={:?} key_char={:?} ctrl={} alt={} shift={} platform={} text_field_focused={} focused_is_dialog_root={}",
            ks.key,
            ks.key_char,
            m.control,
            m.alt,
            m.shift,
            m.platform,
            in_input,
            window.focused(cx).is_some_and(|f| f == self.focus),
        ));
        let typed = typed_char(ks.key_char.as_deref(), m.control, m.alt, m.platform);
        crate::stats::trace(&format!(
            "settings-key-redirect decision={}",
            if in_input {
                "none (a text field has the keyboard)"
            } else if typed.is_some() {
                "redirect to search"
            } else {
                "none (typed_char returned None)"
            }
        ));
        if !in_input && let Some(t) = typed {
            // Focus moves to the search field and the text the key carries is inserted here;
            // the key is consumed so the platform does not also deliver it (to nothing, or twice).
            self.search.update(cx, |f, cx| f.insert_text(&t, cx));
            self.search.read(cx).focus(window);
            return true;
        }
        if !self.results.is_empty() && !m.control && !m.alt {
            let d = match ks.key.as_str() {
                "up" => -1,
                "down" => 1,
                _ => return false,
            };
            self.sel = step_selection(self.sel, self.results.len(), d);
            self.scroll.scroll_to_item(result_child_index(self.sel));
            cx.notify();
            return true;
        }
        false
    }

    /// The query changed: look it up again.
    pub(super) fn search_changed(&mut self, cx: &mut Context<Self>) {
        let q = self.search.read(cx).text().to_string();
        self.results = registry::search(&q);
        self.sel = 0;
        self.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
        cx.notify();
    }

    pub(super) fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.search.update(cx, |f, cx| f.clear(cx));
        self.results.clear();
        self.sel = 0;
    }

    /// Esc: clear the search first; with nothing to clear, close.
    pub(super) fn escape(&mut self, cx: &mut Context<Self>) {
        if self.search.read(cx).text().is_empty() {
            self.close(cx);
        } else {
            self.clear_search(cx);
            cx.notify();
        }
    }

    pub(super) fn open_selected_result(&mut self, cx: &mut Context<Self>) {
        if let Some(i) = self.results.get(self.sel).copied() {
            self.open_result(i, cx);
        }
    }

    /// Show the page of a result, scroll to its row and highlight it for a moment.
    pub(super) fn open_result(&mut self, info: &'static SettingInfo, cx: &mut Context<Self>) {
        let Some(page) = info.page else {
            return;
        };
        self.section = section_of(page);
        self.clear_search(cx);
        self.scroll.set_offset(gpui::point(px(0.0), px(0.0)));
        self.highlight = Some(info.key);
        self.scroll_to.set(Some(info.key));
        self.highlight_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HIGHLIGHT).await;
            let _ = this.update(cx, |d, cx| {
                d.highlight = None;
                d.scroll_to.set(None);
                cx.notify();
            });
        }));
        cx.notify();
    }

    // ------------------------------------------------------- reset and revert

    /// Apply `w` to the local copy and write it with everything still waiting in the debounce
    /// queue, `w` last, in one store call, so a value typed a moment ago cannot overwrite it.
    ///
    /// `check` is tried on a copy first: when it refuses (the result would not be valid
    /// settings) nothing is changed and an error is shown, so the dialog and the store cannot
    /// diverge.
    fn apply_now(
        &mut self,
        w: Write,
        check: impl Fn(&mut AppSettings) -> bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut probe = self.s.clone();
        if !check(&mut probe) {
            self.toast(
                ToastLevel::Error,
                "That setting could not be changed: the value is not valid.",
                cx,
            );
            return false;
        }
        w(&mut self.s);
        self.flush_task = None;
        let mut writes: Vec<Write> = self.pending.drain().map(|(_, w)| w).collect();
        writes.push(w);
        self.write_all(writes, cx);
        cx.notify();
        true
    }

    pub(super) fn reset_setting(&mut self, key: &'static str, cx: &mut Context<Self>) {
        let Some(info) = registry::find(key).filter(|i| i.is_resettable()) else {
            return;
        };
        let done = self.apply_now(
            Arc::new(move |s| {
                info.reset(s);
            }),
            move |s| info.reset(s),
            cx,
        );
        if done {
            self.sync_widgets(&[key], cx);
        }
    }

    /// Whether anything that can be reverted differs from what Settings opened with.
    pub(super) fn changed_since_opened(&self) -> Vec<&'static SettingInfo> {
        registry::changed_between(&self.snapshot, &self.s)
    }

    /// Put back what Settings opened with. Not reverted: keyboard shortcuts (the list has its own
    /// reset) and the secrets storage choice (changing it needs its own warning). The snapshot
    /// is the dialog's own state: the changed dot and this button compare against it, so a change
    /// made elsewhere while Settings is open (an import) is not reflected.
    pub(super) fn revert_since_opened(&mut self, cx: &mut Context<Self>) {
        let plan = self.changed_since_opened();
        if plan.is_empty() {
            return; // nothing changed: nothing is written
        }
        let keys: Vec<&'static str> = plan.iter().map(|i| i.key).collect();
        let snap = self.snapshot.clone();
        let (plan2, snap2) = (plan.clone(), snap.clone());
        let done = self.apply_now(
            Arc::new(move |s| {
                registry::restore(&plan, &snap, s);
            }),
            move |s| registry::restore(&plan2, &snap2, s) == plan2.len(),
            cx,
        );
        if done {
            self.sync_widgets(&keys, cx);
        }
    }

    /// After a reset or revert: put the widgets that hold their own copy of a value back in step
    /// with the settings. (Setting a widget's value does not emit its change event, so nothing
    /// is written twice.)
    fn sync_widgets(&mut self, keys: &[&str], cx: &mut Context<Self>) {
        for key in keys {
            match *key {
                "font_family" => {
                    let f = self.s.font_family.clone();
                    self.font.update(cx, |s, cx| s.set_selected(Some(&f), cx));
                    self.font_text.update(cx, |t, cx| t.set_text(&f, cx));
                    self.font_warn = None;
                }
                "font_size" => {
                    let v = f64::from(self.s.font_size);
                    self.size.update(cx, |n, cx| n.set_value(v, cx));
                }
                "theme_id" => {
                    let id = self.s.theme_id.clone();
                    self.selected_theme = id.clone();
                    self.theme.update(cx, |s, cx| s.set_selected(Some(&id), cx));
                    cx.emit(AppRequest::ThemePreview(Some(id)));
                }
                "scrollback_lines" => {
                    let v = f64::from(self.s.scrollback_lines);
                    self.scrollback.update(cx, |n, cx| n.set_value(v, cx));
                }
                "history_max_connections" => {
                    let v = f64::from(self.s.history_max_connections);
                    self.hist_conn.update(cx, |n, cx| n.set_value(v, cx));
                }
                "history_max_quick_connect" => {
                    let v = f64::from(self.s.history_max_quick_connect);
                    self.hist_quick.update(cx, |n, cx| n.set_value(v, cx));
                }
                "auto_lock_minutes" => {
                    let v = f64::from(self.s.auto_lock_minutes);
                    self.auto_lock.update(cx, |n, cx| n.set_value(v, cx));
                }
                "default_shell" => {
                    let t = self.s.default_shell.clone().unwrap_or_default();
                    self.shell.update(cx, |f, cx| f.set_text(&t, cx));
                    self.shell_err = None;
                }
                "default_shell_args" => {
                    let t = super::join_shell_args(&self.s.default_shell_args);
                    self.shell_args.update(cx, |f, cx| f.set_text(&t, cx));
                    self.args_err = None;
                }
                "session_log.directory" => {
                    let t = self.s.session_log.directory.clone();
                    self.log_ui.directory.update(cx, |f, cx| f.set_text(&t, cx));
                    self.log_ui.dir_err = None;
                }
                "session_log.pattern" => {
                    let t = self.s.session_log.pattern.clone();
                    self.log_ui.pattern.update(cx, |f, cx| f.set_text(&t, cx));
                    self.log_ui.pattern_err = None;
                }
                "session_log.rotate_mib" => {
                    let v = f64::from(self.s.session_log.rotate_mib);
                    self.log_ui.rotate.update(cx, |n, cx| n.set_value(v, cx));
                }
                "session_log.keep" => {
                    let v = f64::from(self.s.session_log.keep.max(1));
                    self.log_ui.keep.update(cx, |n, cx| n.set_value(v, cx));
                }
                _ => {}
            }
        }
        cx.notify();
    }

    // ----------------------------------------------------------------- render

    /// The search field, and the revert button while something has changed.
    pub(super) fn render_header(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let mut h = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .h(px(32.0))
            .mb(px(8.0))
            .flex_none()
            .child(div().flex_1().min_w(px(0.0)).child(self.search.clone()));
        if !self.changed_since_opened().is_empty() {
            h = h.child(button(
                "settings-revert",
                "Revert changes made since Settings opened",
                ButtonKind::Secondary,
                true,
                p,
                cx.listener(|this, _e, _w, cx| this.revert_since_opened(cx)),
            ));
        }
        h
    }

    /// The result rows (direct children of the scroll area, so the selection can be scrolled to).
    pub(super) fn render_results(
        &mut self,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if self.results.is_empty() {
            return vec![message("No settings match.", p.text_dim).into_any_element()];
        }
        let mut out: Vec<AnyElement> = Vec::new();
        for (n, info) in self.results.iter().copied().enumerate() {
            let on = n == self.sel;
            let changed = info.is_resettable() && info.is_changed(&self.s);
            let (fg, dim) = if on {
                (p.selected_text, p.selected_text)
            } else {
                (p.text, p.text_dim)
            };
            let page = info.page.map_or("", |p| p.label());
            let sub = if info.description.is_empty() {
                page.to_string()
            } else {
                format!("{page}: {}", info.description)
            };
            let mut item = div()
                .id(ElementId::Name(format!("result-{}", info.key).into()))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(5.0))
                .mb(px(2.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .bg(hsla(if on { p.selected } else { p.raised }))
                .text_color(hsla(fg))
                .on_click(cx.listener(move |this, _e, _w, cx| this.open_result(info, cx)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(div().text_size(px(13.0)).child(info.title))
                        .child(div().text_size(px(11.0)).text_color(hsla(dim)).child(sub)),
                );
            if changed {
                item = item.child(dot(p));
            }
            out.push(item.into_any_element());
        }
        out
    }

    /// One setting's row: `content` plus, when the value differs from its default, a dot and
    /// "Reset to default". The row is also what search highlights and scrolls to.
    pub(super) fn setting_row(
        &self,
        key: &'static str,
        content: impl IntoElement,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Div {
        let changed =
            registry::find(key).is_some_and(|i| i.is_resettable() && i.is_changed(&self.s));
        let hl = self.highlight == Some(key);
        let mut row = div()
            .relative()
            .flex()
            .flex_row()
            .items_start()
            .rounded(px(4.0))
            .border_1()
            .border_color(if hl {
                hsla(p.accent)
            } else {
                gpui::transparent_black()
            })
            .child(div().flex_1().min_w(px(0.0)).child(content));
        let mut side = div().w(px(122.0)).flex_none().pt(px(6.0)).pl(px(6.0));
        if changed {
            let hover = hsla(p.hover);
            let ring = focus_ring(
                div()
                    .id(ElementId::Name(format!("reset-{key}").into()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .px(px(4.0))
                    .py(px(1.0))
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .text_size(px(11.0))
                    .text_color(hsla(p.accent))
                    .cursor_pointer()
                    .tab_index(0)
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(move |this, _e, _w, cx| this.reset_setting(key, cx)))
                    .child(dot(p))
                    .child("Reset to default"),
                p,
            );
            side = side.child(ring);
        }
        row = row.child(side);
        if hl && self.scroll_to.get() == Some(key) {
            let pending = self.scroll_to.clone();
            let handle = self.scroll.clone();
            row = row.child(
                canvas(
                    move |bounds, window, _cx| {
                        if pending.get() == Some(key) {
                            pending.set(None);
                            ensure_visible(&handle, bounds);
                            window.refresh();
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            );
        }
        row
    }
}

fn dot(p: &Palette) -> Div {
    div()
        .w(px(6.0))
        .h(px(6.0))
        .flex_none()
        .rounded_full()
        .bg(hsla(p.accent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_registry_page_has_a_section_and_the_labels_agree() {
        for i in registry::all() {
            if let Some(p) = i.page {
                let s = section_of(p);
                let name = super::super::SECTIONS
                    .iter()
                    .find(|(sec, _)| *sec == s)
                    .map(|(_, n)| *n);
                assert_eq!(name, Some(p.label()), "{}", i.key);
            }
        }
    }

    #[test]
    fn results_start_after_the_scrollbar_overlay() {
        assert_eq!(result_child_index(0), 1);
        assert_eq!(result_child_index(4), 5);
    }

    #[test]
    fn selection_clamps_without_wrapping() {
        assert_eq!(step_selection(0, 0, 1), 0);
        assert_eq!(step_selection(0, 3, -1), 0);
        assert_eq!(step_selection(0, 3, 1), 1);
        assert_eq!(step_selection(2, 3, 1), 2);
    }

    #[test]
    fn only_plain_letters_and_digits_go_to_the_search_field() {
        let t = |c, ctrl, alt| typed_char(c, ctrl, alt, false);
        assert_eq!(t(Some("a"), false, false), Some("a".into()));
        assert_eq!(t(Some("A"), false, false), Some("A".into()));
        assert_eq!(t(Some("7"), false, false), Some("7".into()));
        assert_eq!(t(None, false, false), None, "a key with no text");
        assert_eq!(t(Some("a"), true, false), None, "Ctrl");
        assert_eq!(t(Some("a"), false, true), None, "Alt");
        assert_eq!(typed_char(Some("a"), false, false, true), None);
        assert_eq!(t(Some(" "), false, false), None);
        assert_eq!(t(Some("	"), false, false), None);
        assert_eq!(t(Some("ab"), false, false), None);
    }
}
