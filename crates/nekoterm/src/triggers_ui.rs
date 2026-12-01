//! Highlights & Triggers management dialog (`DialogKind::Triggers`, `Action::ManageTriggers`).
//!
//! Rules are stored in `ui.triggers` (`nekoterm_store::triggers`), bounded to 64 rules and
//! linear-time regexes with ReDoS size limits. Live pattern validation runs as the user types.

use crate::app::{AppRequest, with_store};
use crate::ui::display::display_text;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{ButtonKind, button, checkbox, form_row, message, section_title};
use gpui::{
    App, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Subscription, Window,
    div, px,
};
use nekoterm_store::triggers::{
    self, MAX_NAME_CHARS, MAX_PATTERN_CHARS, MAX_RULES, SETTING_KEY, TriggerRule,
};

struct EditorState {
    /// `None` when adding a new rule; `Some(id)` when editing an existing one.
    editing_id: Option<String>,
    enabled: bool,
    is_regex: bool,
    case_sensitive: bool,
    notify: bool,
    bell: bool,
}

pub struct TriggersDialog {
    rules: Vec<TriggerRule>,
    editor: Option<EditorState>,
    name_field: Entity<TextField>,
    pattern_field: Entity<TextField>,
    fg_field: Entity<TextField>,
    bg_field: Entity<TextField>,
    form_error: Option<String>,
    saving: bool,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for TriggersDialog {}

impl Focusable for TriggersDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Live validation result for the pattern input.
pub fn live_pattern_status(
    pattern: &str,
    is_regex: bool,
    case_sensitive: bool,
) -> Result<(), String> {
    triggers::compile_pattern(pattern, is_regex, case_sensitive).map(|_| ())
}

fn optional_hex(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

impl TriggersDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = crate::app::settings(cx);
        let rules = triggers::load_rules(settings.extra.get(SETTING_KEY));
        let name_field = cx.new(|cx| {
            TextField::new("triggers-name", cx)
                .placeholder("Rule name (e.g. Errors)")
                .with_max_chars(MAX_NAME_CHARS)
        });
        let pattern_field = cx.new(|cx| {
            TextField::new("triggers-pattern", cx)
                .placeholder("Text or regex pattern")
                .with_max_chars(MAX_PATTERN_CHARS)
        });
        let fg_field =
            cx.new(|cx| TextField::new("triggers-fg", cx).placeholder("#ff5555 (optional)"));
        let bg_field =
            cx.new(|cx| TextField::new("triggers-bg", cx).placeholder("#331111 (optional)"));

        let mut subs = Vec::new();
        for f in [&name_field, &pattern_field, &fg_field, &bg_field] {
            subs.push(cx.subscribe(f, |this, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    this.form_error = None;
                    cx.notify();
                }
                FieldEvent::Submit => this.save_editor(cx),
                FieldEvent::Cancel => this.cancel_editor(cx),
            }));
        }

        let focus = cx.focus_handle();
        window.focus(&focus);
        TriggersDialog {
            rules,
            editor: None,
            name_field,
            pattern_field,
            fg_field,
            bg_field,
            form_error: None,
            saving: false,
            scroll: ScrollHandle::new(),
            focus,
            _subs: subs,
        }
    }

    fn start_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        if self.rules.len() >= MAX_RULES {
            self.form_error = Some(format!("Maximum of {MAX_RULES} rules reached."));
            cx.notify();
            return;
        }
        self.name_field.update(cx, |f, cx| f.set_text("", cx));
        self.pattern_field.update(cx, |f, cx| f.set_text("", cx));
        self.fg_field.update(cx, |f, cx| f.set_text("#ff6b6b", cx));
        self.bg_field.update(cx, |f, cx| f.set_text("", cx));
        self.form_error = None;
        self.editor = Some(EditorState {
            editing_id: None,
            enabled: true,
            is_regex: false,
            case_sensitive: false,
            notify: false,
            bell: false,
        });
        self.name_field.update(cx, |f, _| f.focus(window));
        cx.notify();
    }

    fn start_edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(r) = self.rules.iter().find(|r| r.id == id).cloned() else {
            return;
        };
        self.name_field.update(cx, |f, cx| f.set_text(&r.name, cx));
        self.pattern_field
            .update(cx, |f, cx| f.set_text(&r.pattern, cx));
        self.fg_field.update(cx, |f, cx| {
            f.set_text(r.highlight_fg.as_deref().unwrap_or(""), cx)
        });
        self.bg_field.update(cx, |f, cx| {
            f.set_text(r.highlight_bg.as_deref().unwrap_or(""), cx)
        });
        self.form_error = None;
        self.editor = Some(EditorState {
            editing_id: Some(r.id),
            enabled: r.enabled,
            is_regex: r.is_regex,
            case_sensitive: r.case_sensitive,
            notify: r.notify,
            bell: r.bell,
        });
        self.name_field.update(cx, |f, _| f.focus(window));
        cx.notify();
    }

    fn cancel_editor(&mut self, cx: &mut Context<Self>) {
        if self.editor.take().is_some() {
            self.form_error = None;
            cx.notify();
        } else {
            cx.emit(AppRequest::CloseDialog);
        }
    }

    fn save_editor(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(ed) = &self.editor else { return };
        let id = ed.editing_id.clone().unwrap_or_else(triggers::new_rule_id);
        let candidate = TriggerRule {
            id: id.clone(),
            name: self.name_field.read(cx).text().trim().to_string(),
            enabled: ed.enabled,
            pattern: self.pattern_field.read(cx).text().to_string(),
            is_regex: ed.is_regex,
            case_sensitive: ed.case_sensitive,
            highlight_fg: optional_hex(self.fg_field.read(cx).text()),
            highlight_bg: optional_hex(self.bg_field.read(cx).text()),
            notify: ed.notify,
            bell: ed.bell,
        };
        if let Err(err) = triggers::validate_rule(&candidate) {
            self.form_error = Some(err);
            cx.notify();
            return;
        }
        let mut next = self.rules.clone();
        if let Some(pos) = next.iter().position(|r| r.id == id) {
            next[pos] = candidate;
        } else {
            if next.len() >= MAX_RULES {
                self.form_error = Some(format!("Maximum of {MAX_RULES} rules reached."));
                cx.notify();
                return;
            }
            next.push(candidate);
        }
        self.editor = None;
        self.form_error = None;
        self.persist_rules(next, cx);
    }

    fn toggle_rule(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let mut next = self.rules.clone();
        if let Some(r) = next.iter_mut().find(|r| r.id == id) {
            r.enabled = !r.enabled;
            self.persist_rules(next, cx);
        }
    }

    fn delete_rule(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let mut next = self.rules.clone();
        let before = next.len();
        next.retain(|r| r.id != id);
        if next.len() != before {
            if self.editor.as_ref().and_then(|e| e.editing_id.as_deref()) == Some(id) {
                self.editor = None;
            }
            self.persist_rules(next, cx);
        }
    }

    fn persist_rules(&mut self, next: Vec<TriggerRule>, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let prev = std::mem::replace(&mut self.rules, next.clone());
        self.saving = true;
        cx.notify();
        with_store(
            cx,
            move |svc| {
                if next.is_empty() {
                    svc.store().reset_setting(SETTING_KEY)
                } else {
                    svc.store()
                        .set_setting_raw(SETTING_KEY, triggers::to_setting(&next))
                }
            },
            move |this, res, cx| this.finish_persist(prev, res, cx),
        );
    }

    fn finish_persist(
        &mut self,
        prev: Vec<TriggerRule>,
        res: Option<nekoterm_store::Result<()>>,
        cx: &mut Context<Self>,
    ) {
        self.saving = false;
        match res {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                self.rules = prev;
                cx.emit(AppRequest::Toast(
                    ToastLevel::Error,
                    format!(
                        "Could not save triggers: {}",
                        crate::app::describe_store_error(&e)
                    ),
                ));
            }
            None => {
                self.rules = prev;
            }
        }
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.cancel_editor(cx);
            cx.stop_propagation();
        }
    }
}

impl Render for TriggersDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let locale = crate::i18n::from_settings(&crate::app::settings(cx));
        for f in [
            &self.name_field,
            &self.pattern_field,
            &self.fg_field,
            &self.bg_field,
        ] {
            f.update(cx, |f, _| f.set_palette(p));
        }

        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER));
        if self.rules.is_empty() {
            list = list.child(
                div()
                    .py(px(8.0))
                    .text_color(hsla(p.text_dim))
                    .child("No highlight or trigger rules yet. Click Add rule to create one."),
            );
        }
        for (i, r) in self.rules.iter().enumerate() {
            let id_toggle = r.id.clone();
            let id_edit = r.id.clone();
            let id_del = r.id.clone();
            let mut flags = Vec::new();
            if r.is_regex {
                flags.push("Regex");
            }
            if r.case_sensitive {
                flags.push("Case");
            }
            if r.notify {
                flags.push("Notify");
            }
            if r.bell {
                flags.push("Bell");
            }
            let meta = if flags.is_empty() {
                format!("\"{}\"", display_text(&r.pattern, 48))
            } else {
                format!(
                    "\"{}\"  ({})",
                    display_text(&r.pattern, 40),
                    flags.join(", ")
                )
            };
            let fg_swatch = r
                .highlight_fg
                .as_deref()
                .and_then(triggers::parse_color)
                .map(|c| {
                    div()
                        .size(px(14.0))
                        .rounded(px(2.0))
                        .bg(hsla(c))
                        .border_1()
                        .border_color(hsla(p.border))
                });
            let bg_swatch = r
                .highlight_bg
                .as_deref()
                .and_then(triggers::parse_color)
                .map(|c| {
                    div()
                        .size(px(14.0))
                        .rounded(px(2.0))
                        .bg(hsla(c))
                        .border_1()
                        .border_color(hsla(p.border))
                });
            list = list.child(
                div()
                    .id(("trigger-row", i))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(hsla(p.border))
                    .child(checkbox(
                        gpui::ElementId::Name(format!("trigger-en-{i}").into()),
                        "",
                        r.enabled,
                        !self.saving,
                        &p,
                        cx.listener(move |this, _e, _w, cx| this.toggle_rule(&id_toggle, cx)),
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().truncate().child(display_text(&r.name, 48)))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.5))
                                    .text_color(hsla(p.text_dim))
                                    .child(meta),
                            ),
                    )
                    .children(fg_swatch)
                    .children(bg_swatch)
                    .child(button(
                        gpui::ElementId::Name(format!("trigger-edit-{i}").into()),
                        crate::i18n::t(locale, crate::i18n::Msg::BtnEdit),
                        ButtonKind::Secondary,
                        !self.saving,
                        &p,
                        cx.listener(move |this, _e, window, cx| {
                            this.start_edit(&id_edit, window, cx)
                        }),
                    ))
                    .child(button(
                        gpui::ElementId::Name(format!("trigger-del-{i}").into()),
                        crate::i18n::t(locale, crate::i18n::Msg::BtnDelete),
                        ButtonKind::Danger,
                        !self.saving,
                        &p,
                        cx.listener(move |this, _e, _w, cx| this.delete_rule(&id_del, cx)),
                    )),
            );
        }

        let mut content = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child(format!("{} / {MAX_RULES} rules", self.rules.len())),
                    )
                    .child(button(
                        "trigger-add",
                        "Add rule",
                        ButtonKind::Primary,
                        !self.saving && self.rules.len() < MAX_RULES,
                        &p,
                        cx.listener(|this, _e, window, cx| this.start_add(window, cx)),
                    )),
            )
            .child(list);

        if let Some(ed) = &self.editor {
            let pat_text = self.pattern_field.read(cx).text().to_string();
            let validation = live_pattern_status(&pat_text, ed.is_regex, ed.case_sensitive);
            let is_regex = ed.is_regex;
            let case_sensitive = ed.case_sensitive;
            let enabled = ed.enabled;
            let notify = ed.notify;
            let bell = ed.bell;
            let fg_preview = optional_hex(self.fg_field.read(cx).text())
                .as_deref()
                .and_then(triggers::parse_color);
            let bg_preview = optional_hex(self.bg_field.read(cx).text())
                .as_deref()
                .and_then(triggers::parse_color);

            let mut form = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(10.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(hsla(p.border))
                .child(section_title(
                    if ed.editing_id.is_some() {
                        "Edit rule"
                    } else {
                        "New rule"
                    },
                    &p,
                ))
                .child(form_row("Name", None, self.name_field.clone(), &p))
                .child(form_row("Pattern", None, self.pattern_field.clone(), &p));
            if !pat_text.is_empty() {
                form = form.child(match validation {
                    Ok(()) => message("Pattern valid (linear-time regex).", p.ok),
                    Err(ref e) => message(e.clone(), p.danger),
                });
            }
            form = form
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.0))
                        .child(checkbox(
                            "trig-enabled",
                            "Enabled",
                            enabled,
                            true,
                            &p,
                            cx.listener(|this, _e, _w, cx| {
                                if let Some(ed) = &mut this.editor {
                                    ed.enabled = !ed.enabled;
                                    cx.notify();
                                }
                            }),
                        ))
                        .child(checkbox(
                            "trig-regex",
                            "Regex",
                            is_regex,
                            true,
                            &p,
                            cx.listener(|this, _e, _w, cx| {
                                if let Some(ed) = &mut this.editor {
                                    ed.is_regex = !ed.is_regex;
                                    cx.notify();
                                }
                            }),
                        ))
                        .child(checkbox(
                            "trig-case",
                            "Case sensitive",
                            case_sensitive,
                            true,
                            &p,
                            cx.listener(|this, _e, _w, cx| {
                                if let Some(ed) = &mut this.editor {
                                    ed.case_sensitive = !ed.case_sensitive;
                                    cx.notify();
                                }
                            }),
                        ))
                        .child(checkbox(
                            "trig-notify",
                            "Notify",
                            notify,
                            true,
                            &p,
                            cx.listener(|this, _e, _w, cx| {
                                if let Some(ed) = &mut this.editor {
                                    ed.notify = !ed.notify;
                                    cx.notify();
                                }
                            }),
                        ))
                        .child(checkbox(
                            "trig-bell",
                            "Bell",
                            bell,
                            true,
                            &p,
                            cx.listener(|this, _e, _w, cx| {
                                if let Some(ed) = &mut this.editor {
                                    ed.bell = !ed.bell;
                                    cx.notify();
                                }
                            }),
                        )),
                )
                .child(form_row(
                    "Highlight fg",
                    None,
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(div().flex_1().child(self.fg_field.clone()))
                        .children(fg_preview.map(|c| {
                            div()
                                .size(px(18.0))
                                .rounded(px(3.0))
                                .bg(hsla(c))
                                .border_1()
                                .border_color(hsla(p.border))
                        })),
                    &p,
                ))
                .child(form_row(
                    "Highlight bg",
                    None,
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(div().flex_1().child(self.bg_field.clone()))
                        .children(bg_preview.map(|c| {
                            div()
                                .size(px(18.0))
                                .rounded(px(3.0))
                                .bg(hsla(c))
                                .border_1()
                                .border_color(hsla(p.border))
                        })),
                    &p,
                ));
            if let Some(err) = &self.form_error {
                form = form.child(message(err.clone(), p.danger));
            }
            form = form.child(
                div()
                    .debug_selector(|| "trig-actions".to_string())
                    .flex()
                    .gap(px(8.0))
                    .child(button(
                        "trig-save",
                        crate::i18n::t(locale, crate::i18n::Msg::BtnSave),
                        ButtonKind::Primary,
                        !self.saving,
                        &p,
                        cx.listener(|this, _e, _w, cx| this.save_editor(cx)),
                    ))
                    .child(button(
                        "trig-cancel",
                        crate::i18n::t(locale, crate::i18n::Msg::BtnCancel),
                        ButtonKind::Secondary,
                        true,
                        &p,
                        cx.listener(|this, _e, _w, cx| this.cancel_editor(cx)),
                    )),
            );
            content = content.child(form);
        } else if let Some(err) = &self.form_error {
            content = content.child(message(err.clone(), p.danger));
        }

        let body = scroll_container("triggers-body", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .w_full()
            .child(content);

        let footer = div().flex().gap(px(8.0)).child(button(
            "triggers-close",
            crate::i18n::t(locale, crate::i18n::Msg::BtnClose),
            ButtonKind::Primary,
            true,
            &p,
            cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
        ));

        div()
            .id("triggers-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                crate::i18n::t(locale, crate::i18n::Msg::TriggersTitle),
                640.0,
                body.into_any_element(),
                Some(footer.into_any_element()),
            ))
    }
}

#[cfg(all(test, not(windows)))]
mod ui_tests {
    use super::*;
    use crate::ui::modal::backdrop;
    use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, point, size};

    struct Host {
        dialog: Entity<TriggersDialog>,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .relative()
                .child(backdrop(self.dialog.clone(), 0))
        }
    }

    fn inside(inner: &Bounds<Pixels>, outer: &Bounds<Pixels>) -> bool {
        let s = px(0.6);
        inner.left() >= outer.left() - s
            && inner.right() <= outer.right() + s
            && inner.top() >= outer.top() - s
            && inner.bottom() <= outer.bottom() + s
    }

    fn sample_rule(id: &str, pattern: &str) -> TriggerRule {
        TriggerRule {
            id: id.into(),
            name: format!("Rule {id}"),
            enabled: true,
            pattern: pattern.into(),
            is_regex: false,
            case_sensitive: false,
            highlight_fg: Some("#ff5555".into()),
            highlight_bg: None,
            notify: false,
            bell: false,
        }
    }

    #[gpui::test]
    fn persist_rules_rolls_back_on_error_and_rejects_concurrent_mutations(cx: &mut TestAppContext) {
        let (dialog, cx): (_, &mut VisualTestContext) = cx.add_window_view(TriggersDialog::new);
        let toasts = std::rc::Rc::new(std::cell::RefCell::new(Vec::<ToastLevel>::new()));
        let toasts_c = toasts.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| {
                if let AppRequest::Toast(level, _) = req {
                    toasts_c.borrow_mut().push(*level);
                }
            })
            .detach();
        });

        let initial = vec![sample_rule("t-1", "ERR")];
        dialog.update(cx, |d, cx| {
            d.rules = initial.clone();
            d.saving = true;
            // Concurrent mutations while saving == true must be ignored.
            d.toggle_rule("t-1", cx);
            d.delete_rule("t-1", cx);
            assert_eq!(d.rules, initial);

            // Simulate a failed persist of a new rule list.
            let optimistic = vec![sample_rule("t-1", "ERR"), sample_rule("t-2", "WARN")];
            d.rules = optimistic;
            d.finish_persist(
                initial.clone(),
                Some(Err(nekoterm_store::Error::VaultLocked)),
                cx,
            );
            assert!(!d.saving);
            assert_eq!(d.rules, initial);
        });
        cx.run_until_parked();
        assert_eq!(*toasts.borrow(), vec![ToastLevel::Error]);
    }

    #[gpui::test]
    fn triggers_dialog_with_editor_fits_640x480_without_overflow(cx: &mut TestAppContext) {
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| {
                let mut d = TriggersDialog::new(window, cx);
                d.rules = (0..6)
                    .map(|i| sample_rule(&format!("t-{i}"), "ERR"))
                    .collect();
                d.start_add(window, cx);
                d
            });
            Host { dialog }
        });
        cx.simulate_resize(size(px(640.0), px(480.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let dialog = host.read_with(cx, |h, _| h.dialog.clone());
        let window_bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(640.0), px(480.0)));
        let frame = cx.debug_bounds("modal-frame").expect("modal-frame drawn");
        let body = cx.debug_bounds("modal-body").expect("modal-body drawn");
        let footer = cx.debug_bounds("modal-footer").expect("modal-footer drawn");
        assert!(
            inside(&frame, &window_bounds),
            "frame {frame:?} overflows 640x480"
        );
        assert!(
            inside(&body, &frame),
            "body {body:?} overflows frame {frame:?}"
        );
        assert!(
            inside(&footer, &frame),
            "footer {footer:?} overflows frame {frame:?}"
        );
        assert!(footer.size.height > px(20.0));

        // Scroll to the bottom of triggers-body so Save/Cancel are inside the visible body.
        dialog.update(cx, |d, _| {
            let max = d.scroll.max_offset().height;
            d.scroll.set_offset(point(px(0.0), -max));
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let actions = cx.debug_bounds("trig-actions").expect("trig-actions drawn");
        assert!(
            inside(&actions, &body),
            "Save/Cancel {actions:?} clipped outside body {body:?}"
        );
    }
}
