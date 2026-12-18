//! Highlights & Triggers management dialog (`DialogKind::Triggers`, `Action::ManageTriggers`).
//!
//! Rules are stored in `ui.triggers` (`nekoterm_store::triggers`), bounded to 64 rules and
//! linear-time regexes with ReDoS size limits. Live pattern validation runs as the user types.

use crate::app::{AppRequest, with_store};
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CARD, R_CONTROL, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, checkbox, form_row, message, section_title};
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

/// One change the dialog makes to the stored rule list. It is applied to the list as stored at
/// that moment, matched by rule id, never to the copy the dialog opened with.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RuleEdit {
    /// Replace the rule with this id, or append it when there is none.
    Upsert(TriggerRule),
    /// Flip `enabled` of the rule with this id.
    Toggle(String),
    /// Remove the rule with this id.
    Delete(String),
}

/// Apply `edit` to the stored list. A rule another window removed meanwhile cannot be toggled
/// (that is an error, not a silent re-add); deleting one already gone is fine.
pub(crate) fn apply_edit(
    stored: Vec<TriggerRule>,
    edit: &RuleEdit,
) -> Result<Vec<TriggerRule>, String> {
    let mut next = stored;
    match edit {
        RuleEdit::Upsert(rule) => {
            if let Some(slot) = next.iter_mut().find(|r| r.id == rule.id) {
                *slot = rule.clone();
            } else if next.len() >= MAX_RULES {
                return Err(format!("Maximum of {MAX_RULES} rules reached."));
            } else {
                next.push(rule.clone());
            }
        }
        RuleEdit::Toggle(id) => match next.iter_mut().find(|r| &r.id == id) {
            Some(r) => r.enabled = !r.enabled,
            None => return Err("That rule was removed elsewhere.".to_string()),
        },
        RuleEdit::Delete(id) => next.retain(|r| &r.id != id),
    }
    Ok(next)
}

/// What a store write of the triggers brings back: the outcome, and the list as stored when the
/// write did not land (None when it did, or it could not be read).
type PersistResult = (
    nekoterm_store::Result<Result<Vec<TriggerRule>, String>>,
    Option<Vec<TriggerRule>>,
);

/// The list the dialog shows after a write that did not land: what is stored now when it could be
/// read (a rule another window deleted must not come back on screen), else what was shown.
pub(crate) fn rules_after_failure(
    shown: Vec<TriggerRule>,
    stored: Option<Vec<TriggerRule>>,
) -> Vec<TriggerRule> {
    stored.unwrap_or(shown)
}

/// The line shown next to a rule's Bell flag when the Bell setting makes it do nothing.
pub(crate) fn bell_flag_note(mode: crate::view::BellMode) -> Option<&'static str> {
    (mode == crate::view::BellMode::Off).then_some("Bell is off in Settings: this does nothing.")
}

/// The line shown next to a rule's Notify flag when the Notifications setting makes it do nothing.
pub(crate) fn notify_flag_note(mode: crate::notifications::NotifyMode) -> Option<&'static str> {
    (mode == crate::notifications::NotifyMode::Off)
        .then_some("Notifications are off in Settings: this does nothing.")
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
        if let Err(err) = apply_edit(self.rules.clone(), &RuleEdit::Upsert(candidate.clone())) {
            self.form_error = Some(err);
            cx.notify();
            return;
        }
        self.editor = None;
        self.form_error = None;
        self.persist_rules(RuleEdit::Upsert(candidate), cx);
    }

    fn toggle_rule(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        if self.rules.iter().any(|r| r.id == id) {
            self.persist_rules(RuleEdit::Toggle(id.to_string()), cx);
        }
    }

    fn delete_rule(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        if self.rules.iter().any(|r| r.id == id) {
            if self.editor.as_ref().and_then(|e| e.editing_id.as_deref()) == Some(id) {
                self.editor = None;
            }
            self.persist_rules(RuleEdit::Delete(id.to_string()), cx);
        }
    }

    /// Store one change. The change is applied to the list as stored when the write runs (inside
    /// the settings transaction, matched by rule id), so a rule another window added or changed
    /// meanwhile is kept; the dialog then shows the list that was written.
    fn persist_rules(&mut self, edit: RuleEdit, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        // Shown at once; replaced by what was written, or by what is stored when it was not.
        let prev = self.rules.clone();
        if let Ok(shown) = apply_edit(prev.clone(), &edit) {
            self.rules = shown;
        }
        self.saving = true;
        cx.notify();
        with_store(
            cx,
            move |svc| {
                let mut outcome: Result<Vec<TriggerRule>, String> = Ok(Vec::new());
                let written = svc.store().update_settings(|s| {
                    let stored = triggers::load_rules(s.extra.get(SETTING_KEY));
                    outcome = apply_edit(stored, &edit);
                    if let Ok(list) = &outcome {
                        if list.is_empty() {
                            s.extra.remove(SETTING_KEY);
                        } else {
                            s.extra
                                .insert(SETTING_KEY.to_string(), triggers::to_setting(list));
                        }
                    }
                });
                // What is stored now, for a write that did not land: the dialog must not keep
                // showing a rule another window removed.
                let stored = match (&written, &outcome) {
                    (Ok(_), Ok(_)) => None,
                    _ => svc
                        .store()
                        .settings()
                        .ok()
                        .map(|s| triggers::load_rules(s.extra.get(SETTING_KEY))),
                };
                (written.map(|_| outcome), stored)
            },
            move |this, res, cx| this.finish_persist(prev, res, cx),
        );
    }

    fn finish_persist(
        &mut self,
        prev: Vec<TriggerRule>,
        res: Option<PersistResult>,
        cx: &mut Context<Self>,
    ) {
        self.saving = false;
        match res {
            Some((Ok(Ok(written)), _)) => self.rules = written,
            Some((Ok(Err(why)), stored)) => {
                self.rules = rules_after_failure(prev, stored);
                cx.emit(AppRequest::Toast(
                    ToastLevel::Warning,
                    format!("Triggers not saved: {why}"),
                ));
            }
            Some((Err(e), stored)) => {
                self.rules = rules_after_failure(prev, stored);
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
        for f in [&self.name_field, &self.pattern_field] {
            f.update(cx, |f, _| f.set_palette(p));
        }

        let mut list = div()
            .vbox()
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
                    .hbox_center()
                    .gap(px(8.0))
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(R_CONTROL))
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
                            .vbox()
                            .child(div().truncate().child(display_text(&r.name, 48)))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(T_SMALL))
                                    .text_color(hsla(p.text_dim))
                                    .child(meta),
                            ),
                    )
                    .children(fg_swatch)
                    .children(bg_swatch)
                    .child(
                        Btn::secondary(
                            gpui::ElementId::Name(format!("trigger-edit-{i}").into()),
                            crate::i18n::t(locale, crate::i18n::Msg::BtnEdit),
                            &p,
                        )
                        .enabled(!self.saving)
                        .on(cx.listener(move |this, _e, window, cx| {
                            this.start_edit(&id_edit, window, cx)
                        })),
                    )
                    .child(
                        Btn::danger(
                            gpui::ElementId::Name(format!("trigger-del-{i}").into()),
                            crate::i18n::t(locale, crate::i18n::Msg::BtnDelete),
                            &p,
                        )
                        .enabled(!self.saving)
                        .on(cx.listener(move |this, _e, _w, cx| this.delete_rule(&id_del, cx))),
                    ),
            );
        }

        let mut content = div()
            .vbox()
            .gap(px(10.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER))
            .child(
                div()
                    .hbox_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text_dim))
                            .child(format!("{} / {MAX_RULES} rules", self.rules.len())),
                    )
                    .child(
                        Btn::primary("trigger-add", "Add rule", &p)
                            .enabled(!self.saving && self.rules.len() < MAX_RULES)
                            .on(cx.listener(|this, _e, window, cx| this.start_add(window, cx))),
                    ),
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
            let now = crate::app::settings(cx);
            let flag_notes: Vec<&str> = [
                notify
                    .then(|| notify_flag_note(crate::notifications::chosen(&now)))
                    .flatten(),
                bell.then(|| bell_flag_note(crate::view::bell_chosen(&now)))
                    .flatten(),
            ]
            .into_iter()
            .flatten()
            .collect();
            let fg_preview = optional_hex(self.fg_field.read(cx).text())
                .as_deref()
                .and_then(triggers::parse_color);
            let bg_preview = optional_hex(self.bg_field.read(cx).text())
                .as_deref()
                .and_then(triggers::parse_color);

            let mut form = div()
                .vbox()
                .gap(px(6.0))
                .p(px(10.0))
                .rounded(px(R_CARD))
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
                        .hbox()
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
                .children(flag_notes.into_iter().map(|n| message(n, p.warn)))
                .child(form_row(
                    "Highlight fg",
                    None,
                    div()
                        .flex_items_center()
                        .gap(px(6.0))
                        .child(crate::swatches::swatch_strip(
                            "trig-fg",
                            &self.fg_field,
                            true,
                            260.0,
                            &p,
                            cx,
                        ))
                        .children(fg_preview.map(|c| {
                            div()
                                .size(px(18.0))
                                .rounded(px(R_CONTROL))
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
                        .flex_items_center()
                        .gap(px(6.0))
                        .child(crate::swatches::swatch_strip(
                            "trig-bg",
                            &self.bg_field,
                            true,
                            260.0,
                            &p,
                            cx,
                        ))
                        .children(bg_preview.map(|c| {
                            div()
                                .size(px(18.0))
                                .rounded(px(R_CONTROL))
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
                    .child(
                        Btn::primary(
                            "trig-save",
                            crate::i18n::t(locale, crate::i18n::Msg::BtnSave),
                            &p,
                        )
                        .enabled(!self.saving)
                        .on(cx.listener(|this, _e, _w, cx| this.save_editor(cx))),
                    )
                    .child(
                        Btn::secondary(
                            "trig-cancel",
                            crate::i18n::t(locale, crate::i18n::Msg::BtnCancel),
                            &p,
                        )
                        .on(cx.listener(|this, _e, _w, cx| this.cancel_editor(cx))),
                    ),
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

        let footer = dialog_footer().child(
            Btn::primary(
                "triggers-close",
                crate::i18n::t(locale, crate::i18n::Msg::BtnClose),
                &p,
            )
            .on(cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
        );

        dialog_root("triggers-dialog", &self.focus, cx.listener(Self::on_key)).child(modal_frame(
            &p,
            window,
            crate::i18n::t(locale, crate::i18n::Msg::TriggersTitle),
            640.0,
            body.into_any_element(),
            Some(footer.into_any_element()),
        ))
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;
    use crate::notifications::NotifyMode;
    use crate::view::BellMode;

    fn rule(id: &str, pattern: &str) -> TriggerRule {
        TriggerRule {
            id: id.into(),
            name: format!("Rule {id}"),
            enabled: true,
            pattern: pattern.into(),
            is_regex: false,
            case_sensitive: false,
            highlight_fg: None,
            highlight_bg: None,
            notify: false,
            bell: false,
        }
    }

    fn ids(v: &[TriggerRule]) -> Vec<&str> {
        v.iter().map(|r| r.id.as_str()).collect()
    }

    #[test]
    fn an_edit_keeps_rules_another_window_added() {
        // The dialog opened with t-1; another window stored t-2 meanwhile.
        let stored = vec![rule("t-1", "ERR"), rule("t-2", "WARN")];
        let mut edited = rule("t-1", "ERROR");
        edited.notify = true;
        let out = apply_edit(stored, &RuleEdit::Upsert(edited.clone())).unwrap();
        assert_eq!(ids(&out), ["t-1", "t-2"]);
        assert_eq!(out[0], edited);
    }

    #[test]
    fn a_new_rule_is_appended_to_what_is_stored() {
        let stored = vec![rule("t-1", "ERR"), rule("t-2", "WARN")];
        let out = apply_edit(stored, &RuleEdit::Upsert(rule("t-3", "FAIL"))).unwrap();
        assert_eq!(ids(&out), ["t-1", "t-2", "t-3"]);
    }

    #[test]
    fn a_new_rule_past_the_limit_is_refused() {
        let stored: Vec<_> = (0..MAX_RULES)
            .map(|i| rule(&format!("t-{i}"), "x"))
            .collect();
        assert!(apply_edit(stored, &RuleEdit::Upsert(rule("new", "y"))).is_err());
    }

    #[test]
    fn toggle_flips_the_stored_value_not_the_dialogs_copy() {
        let mut off = rule("t-1", "ERR");
        off.enabled = false;
        let out = apply_edit(vec![off, rule("t-2", "W")], &RuleEdit::Toggle("t-1".into())).unwrap();
        assert!(out[0].enabled);
        assert_eq!(ids(&out), ["t-1", "t-2"]);
    }

    #[test]
    fn toggling_a_rule_removed_elsewhere_is_an_error_and_adds_nothing() {
        let err = apply_edit(vec![rule("t-2", "W")], &RuleEdit::Toggle("t-1".into()));
        assert!(err.is_err());
    }

    #[test]
    fn delete_removes_only_that_rule_and_is_fine_when_already_gone() {
        let stored = vec![rule("t-1", "A"), rule("t-2", "B")];
        let out = apply_edit(stored.clone(), &RuleEdit::Delete("t-1".into())).unwrap();
        assert_eq!(ids(&out), ["t-2"]);
        let out = apply_edit(stored, &RuleEdit::Delete("t-9".into())).unwrap();
        assert_eq!(ids(&out), ["t-1", "t-2"]);
    }

    #[test]
    fn a_failed_write_shows_the_stored_list_not_the_dialogs_old_copy() {
        let shown = vec![rule("t-1", "A"), rule("t-2", "B")];
        // Another window deleted t-2 meanwhile.
        let stored = vec![rule("t-1", "A")];
        assert_eq!(
            rules_after_failure(shown.clone(), Some(stored.clone())),
            stored
        );
        assert_eq!(rules_after_failure(shown.clone(), None), shown);
    }

    #[test]
    fn the_bell_and_notify_flags_say_when_their_setting_silences_them() {
        assert!(bell_flag_note(BellMode::Off).unwrap().contains("off"));
        assert!(bell_flag_note(BellMode::Visual).is_none());
        assert!(bell_flag_note(BellMode::Audible).is_none());
        assert!(notify_flag_note(NotifyMode::Off).unwrap().contains("off"));
        assert!(notify_flag_note(NotifyMode::Background).is_none());
        assert!(notify_flag_note(NotifyMode::Always).is_none());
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
                Some((Err(nekoterm_store::Error::VaultLocked), None)),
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
