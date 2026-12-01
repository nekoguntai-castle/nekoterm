//! Modal prompt dialog for Quick Commands containing `{{placeholder}}` variables.
//!
//! Collects one input per unique placeholder (in order of first occurrence, pre-filled with its
//! optional default), shows a live sanitized preview of the resolved command and the target
//! pane(s), supports Tab/Shift+Tab navigation, Enter to run, and Esc to cancel.

use crate::app::AppRequest;
use crate::confirm::{UNATTENDED_TAB_GRACE, confirm_click_in_grace, in_grace, key_in_grace};
use crate::quick_review;
use crate::ui::display::display_text;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button, message};
use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Subscription, Window,
    div, px,
};
use nekoterm_store::quick_commands::{
    MAX_TEXT_BYTES, Placeholder, QuickCommandError, check_resolved_text, has_line_break,
    sanitize_var_value, substitute_placeholders_bounded,
};
use std::collections::HashMap;
use std::rc::Rc;

/// Callback invoked when the user submits the quick-command variable prompt.
pub type QuickPromptThen = Rc<dyn Fn(String, &mut Window, &mut gpui::App)>;

/// Configuration for [`QuickCommandPromptDialog`].
#[derive(Clone)]
pub struct QuickPromptSpec {
    pub name: String,
    pub template_text: String,
    pub enter: bool,
    pub reviewed: bool,
    pub panes: usize,
    pub skipped: usize,
    pub unattended: bool,
    pub placeholders: Vec<Placeholder>,
    pub then: QuickPromptThen,
}

/// Pure helper: build the target summary line shown in the prompt dialog.
pub fn target_summary(panes: usize, skipped: usize, enter: bool) -> String {
    let target = if panes > 1 {
        if skipped > 0 {
            format!("Broadcast: {panes} panes ({skipped} skipped)")
        } else {
            format!("Broadcast: {panes} panes")
        }
    } else {
        "Target: active pane".to_string()
    };
    let enter_note = if enter {
        "presses Enter"
    } else {
        "does not press Enter"
    };
    format!("{target} · {enter_note}")
}

pub struct QuickCommandPromptDialog {
    spec: QuickPromptSpec,
    fields: Vec<(String, Entity<TextField>, Option<String>)>,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    confirm_focus: FocusHandle,
    vars_scroll: ScrollHandle,
    scroll: ScrollHandle,
    opened: std::time::Instant,
    mono: gpui::SharedString,
    submitted: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for QuickCommandPromptDialog {}

impl Focusable for QuickCommandPromptDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl QuickCommandPromptDialog {
    pub fn new(
        mut spec: QuickPromptSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> QuickCommandPromptDialog {
        spec.name = display_text(&spec.name, 60);
        let mut fields = Vec::with_capacity(spec.placeholders.len());
        let mut subs = Vec::new();
        for (i, ph) in spec.placeholders.iter().enumerate() {
            let default_clean = ph.default.as_deref().map(sanitize_var_value);
            let initial = default_clean.clone().unwrap_or_default();
            let tf = cx.new(|cx| {
                let mut f = TextField::new(format!("quick-prompt-var-{i}"), cx)
                    .placeholder("value")
                    .with_max_chars(MAX_TEXT_BYTES);
                if !initial.is_empty() {
                    f.set_text(&initial, cx);
                }
                f
            });
            subs.push(cx.subscribe_in(
                &tf,
                window,
                |this, _f, ev: &FieldEvent, window, cx| match ev {
                    FieldEvent::Submit => this.submit(true, window, cx),
                    FieldEvent::Cancel => {
                        cx.emit(AppRequest::CloseDialog);
                    }
                    FieldEvent::Changed => cx.notify(),
                },
            ));
            fields.push((ph.name.clone(), tf, default_clean));
        }
        let cancel_focus = cx.focus_handle().tab_stop(true);
        let confirm_focus = cx.focus_handle().tab_stop(true);
        if let Some((_, first, _)) = fields.first() {
            let fh = first.read(cx).focus_handle(cx);
            window.focus(&fh);
        }
        let mono = crate::view::pick_font(&cx.text_system().all_font_names()).family;
        QuickCommandPromptDialog {
            spec,
            fields,
            focus: cx.focus_handle(),
            cancel_focus,
            confirm_focus,
            vars_scroll: ScrollHandle::new(),
            scroll: ScrollHandle::new(),
            opened: std::time::Instant::now(),
            mono,
            submitted: false,
            _subs: subs,
        }
    }

    pub fn field_values(&self, cx: &gpui::App) -> HashMap<String, String> {
        self.fields
            .iter()
            .map(|(name, tf, _)| (name.clone(), tf.read(cx).text().to_string()))
            .collect()
    }

    pub fn resolved_text(&self, cx: &gpui::App) -> Result<String, QuickCommandError> {
        let values = self.field_values(cx);
        substitute_placeholders_bounded(&self.spec.template_text, &values)
    }

    fn is_danger(&self, resolved: Option<&str>) -> bool {
        let has_break = resolved
            .map(has_line_break)
            .unwrap_or_else(|| has_line_break(&self.spec.template_text));
        !self.spec.reviewed || has_break || self.spec.panes > 1
    }

    fn submit(&mut self, from_field: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        let now = std::time::Instant::now();
        let resolved_res = self.resolved_text(cx);
        let danger = self.is_danger(resolved_res.as_deref().ok());
        if (danger || self.spec.unattended) && in_grace(self.opened, now) {
            return;
        }
        if self.spec.unattended
            && danger
            && from_field
            && now.saturating_duration_since(self.opened) < UNATTENDED_TAB_GRACE
        {
            return;
        }
        let Ok(resolved) = resolved_res else {
            return;
        };
        if check_resolved_text(&resolved).is_err() {
            return;
        }
        self.submitted = true;
        let then = self.spec.then.clone();
        cx.emit(AppRequest::CloseDialog);
        window.defer(cx, move |window, cx| then(resolved, window, cx));
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match dialog_key(ev, window, cx) {
            Some(ModalKey::Cancel) => {
                cx.emit(AppRequest::CloseDialog);
                cx.stop_propagation();
            }
            _ if ev.keystroke.key == "enter" && !ev.keystroke.modifiers.modified() => {
                if self.cancel_focus.is_focused(window) {
                    cx.emit(AppRequest::CloseDialog);
                    cx.stop_propagation();
                } else if self.confirm_focus.is_focused(window) {
                    self.submit(false, window, cx);
                    cx.stop_propagation();
                } else if self.focus.is_focused(window) {
                    self.submit(true, window, cx);
                    cx.stop_propagation();
                }
            }
            _ => {}
        }
    }

    fn on_key_capture(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let danger = self.is_danger(self.resolved_text(cx).ok().as_deref());
        if (danger || self.spec.unattended)
            && key_in_grace(
                true,
                self.spec.unattended,
                &ev.keystroke.key,
                self.opened,
                std::time::Instant::now(),
            )
        {
            cx.stop_propagation();
        }
    }
}

impl Render for QuickCommandPromptDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let checked = self.resolved_text(cx).and_then(|s| {
            check_resolved_text(&s)?;
            Ok(s)
        });
        let valid = checked.is_ok();
        let has_break = checked
            .as_ref()
            .map(|s| has_line_break(s))
            .unwrap_or_else(|_| has_line_break(&self.spec.template_text));
        let ends_nl = checked.as_ref().is_ok_and(|s| s.ends_with('\n'));
        let danger = self.is_danger(checked.as_deref().ok());

        for (_, tf, _) in &self.fields {
            tf.update(cx, |f, _| f.set_palette(p));
        }

        let title = if self.spec.panes > 1 {
            format!("Run '{}' in {} panes", self.spec.name, self.spec.panes)
        } else {
            format!("Run '{}'", self.spec.name)
        };

        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .gap(px(10.0))
            .text_color(hsla(p.text));

        body = body.child(
            div()
                .flex_none()
                .text_size(px(12.0))
                .text_color(hsla(if self.spec.panes > 1 {
                    p.warn
                } else {
                    p.text_dim
                }))
                .child(target_summary(
                    self.spec.panes,
                    self.spec.skipped,
                    self.spec.enter,
                )),
        );

        if !self.spec.reviewed {
            body = body.child(
                div().flex_none().child(message(
                    "This quick command came from an imported file and has not been run here yet. Review the resolved command below before running.",
                    p.warn,
                )),
            );
        }

        if !self.fields.is_empty() {
            let mut vars_box = scroll_container("quick-prompt-vars", &self.vars_scroll, &p)
                .debug_selector(|| "quick-prompt-vars-box".to_string())
                .flex_shrink()
                .min_h(px(44.0))
                .max_h(px(160.0))
                .flex()
                .flex_col()
                .gap(px(8.0));
            for (name, tf, default) in &self.fields {
                let safe_name = display_text(name, 48);
                let hint = default
                    .as_deref()
                    .filter(|d| !d.is_empty())
                    .map(|d| format!("default: {}", display_text(d, 40)));
                let mut label_col = div().flex().flex_col().w(px(150.0)).flex_none().child(
                    div()
                        .text_size(px(12.0))
                        .text_color(hsla(p.text))
                        .child(safe_name),
                );
                if let Some(h) = hint {
                    label_col = label_col.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .child(h),
                    );
                }
                vars_box = vars_box.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(label_col)
                        .child(div().flex_1().min_w(px(0.0)).child(tf.clone())),
                );
            }
            body = body.child(vars_box);
        }

        if has_break {
            body = body.child(div().flex_none().child(message(
                if ends_nl {
                    "Multi-line command ending with a newline: each line break runs the line."
                } else {
                    "Multi-line command: each line break runs the line."
                },
                p.warn,
            )));
        }

        let mut preview_list = scroll_container("quick-prompt-preview", &self.scroll, &p)
            .debug_selector(|| "quick-prompt-preview-box".to_string())
            .flex_1()
            .min_h(px(64.0))
            .max_h(px(200.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(8.0))
            .border_1()
            .border_color(hsla(p.border))
            .rounded(px(4.0))
            .bg(hsla(p.input_bg))
            .font_family(self.mono.clone());

        let preview_summary = match &checked {
            Ok(resolved) => {
                let preview_rows = quick_review::detail_rows(resolved, self.spec.enter);
                for l in &preview_rows {
                    let color = if l.danger && danger { p.danger } else { p.text };
                    preview_list = preview_list.child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(hsla(p.text_dim))
                                    .child(display_text(&l.label, 80)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(hsla(color))
                                    .child(l.text.clone()),
                            ),
                    );
                }
                format!(
                    "Resolved command preview ({})",
                    quick_review::summary(resolved)
                )
            }
            Err(e) => {
                body = body.child(div().flex_none().child(message(e.to_string(), p.danger)));
                preview_list = preview_list.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(hsla(p.text_dim))
                        .child("Preview unavailable: command exceeds limits."),
                );
                "Resolved command preview (unavailable)".to_string()
            }
        };

        body = body.child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(80.0))
                .gap(px(4.0))
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.0))
                        .text_color(hsla(p.text_dim))
                        .child(preview_summary),
                )
                .child(preview_list),
        );

        let footer = div()
            .debug_selector(|| "quick-prompt-footer".to_string())
            .flex()
            .gap(px(8.0))
            .child(
                button(
                    "quick-prompt-cancel",
                    "Cancel",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
                )
                .track_focus(&self.cancel_focus),
            )
            .child(
                button(
                    "quick-prompt-run",
                    "Run",
                    if danger {
                        ButtonKind::Danger
                    } else {
                        ButtonKind::Primary
                    },
                    valid,
                    &p,
                    cx.listener(move |this, e: &gpui::ClickEvent, window, cx| {
                        let now = std::time::Instant::now();
                        if (danger || this.spec.unattended)
                            && (confirm_click_in_grace(true, this.opened, now)
                                || (e.is_keyboard() && in_grace(this.opened, now)))
                        {
                            return;
                        }
                        this.submit(false, window, cx);
                    }),
                )
                .track_focus(&self.confirm_focus),
            )
            .into_any_element();

        div()
            .id("quick-prompt-dialog")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::on_key_capture))
            .on_key_down(cx.listener(Self::on_key))
            .child(
                modal_frame(
                    &p,
                    window,
                    title,
                    560.0,
                    body.into_any_element(),
                    Some(footer),
                )
                .debug_selector(|| "quick-prompt-frame".to_string()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_summary_describes_single_and_broadcast_panes() {
        assert_eq!(
            target_summary(1, 0, true),
            "Target: active pane · presses Enter"
        );
        assert_eq!(
            target_summary(1, 0, false),
            "Target: active pane · does not press Enter"
        );
        assert_eq!(
            target_summary(3, 0, true),
            "Broadcast: 3 panes · presses Enter"
        );
        assert_eq!(
            target_summary(2, 1, false),
            "Broadcast: 2 panes (1 skipped) · does not press Enter"
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn prompt_dialog_prefills_defaults_strips_newlines_and_submits_on_enter(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::ui::modal::backdrop;
        use gpui::{Render, VisualTestContext, size};
        use nekoterm_store::quick_commands::parse_placeholders;
        use std::cell::RefCell;

        struct Host {
            dialog: Entity<QuickCommandPromptDialog>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .relative()
                    .child(backdrop(self.dialog.clone(), 0))
            }
        }

        let submitted: Rc<RefCell<Option<String>>> = Default::default();
        let closed: Rc<RefCell<bool>> = Default::default();
        let sub_clone = submitted.clone();
        let cls_clone = closed.clone();
        let template = "ssh {{user=ops}}@{{host}} -p {{port=22}} && echo {{user}}";
        let placeholders = parse_placeholders(template);

        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            cx.set_global(palette::Palette::from_theme(
                &nekoterm_store::theme::builtin_themes()[0],
            ));
            let spec = QuickPromptSpec {
                name: "Connect".into(),
                template_text: template.into(),
                enter: true,
                reviewed: true,
                panes: 1,
                skipped: 0,
                unattended: false,
                placeholders,
                then: Rc::new(move |resolved, _w, _cx| {
                    *sub_clone.borrow_mut() = Some(resolved);
                }),
            };
            let dialog = cx.new(|cx| QuickCommandPromptDialog::new(spec, window, cx));
            cx.subscribe(&dialog, move |_, _d, req: &AppRequest, _cx| {
                if matches!(req, AppRequest::CloseDialog) {
                    *cls_clone.borrow_mut() = true;
                }
            })
            .detach();
            Host { dialog }
        });
        cx.simulate_resize(size(px(800.0), px(600.0)));
        cx.run_until_parked();

        let dialog = host.read_with(cx, |h, _| h.dialog.clone());
        // Pre-filled defaults and deduplicated placeholders.
        dialog.read_with(cx, |d, cx| {
            assert_eq!(d.fields.len(), 3);
            assert_eq!(d.resolved_text(cx).unwrap(), "ssh ops@ -p 22 && echo ops");
        });

        // Update host field with an attempted newline/escape injection -> sanitized cleanly.
        dialog.update(cx, |d, cx| {
            d.fields[1]
                .1
                .update(cx, |tf, cx| tf.set_text("10.0.0.9\nrm -rf /\x1b[2J", cx));
            assert_eq!(
                d.resolved_text(cx).unwrap(),
                "ssh ops@10.0.0.9rm -rf /[2J -p 22 && echo ops"
            );
            // Submit on Enter.
            d.fields[1]
                .1
                .update(cx, |_tf, cx| cx.emit(FieldEvent::Submit));
        });
        cx.run_until_parked();
        assert!(*closed.borrow());
        assert_eq!(
            submitted.borrow().as_deref(),
            Some("ssh ops@10.0.0.9rm -rf /[2J -p 22 && echo ops")
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn prompt_dialog_esc_cancels_without_submitting(cx: &mut gpui::TestAppContext) {
        use crate::ui::modal::backdrop;
        use gpui::{Render, VisualTestContext, size};
        use nekoterm_store::quick_commands::parse_placeholders;
        use std::cell::RefCell;

        struct Host {
            dialog: Entity<QuickCommandPromptDialog>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .relative()
                    .child(backdrop(self.dialog.clone(), 0))
            }
        }

        let submitted: Rc<RefCell<bool>> = Default::default();
        let closed: Rc<RefCell<bool>> = Default::default();
        let sub_clone = submitted.clone();
        let cls_clone = closed.clone();

        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            cx.set_global(palette::Palette::from_theme(
                &nekoterm_store::theme::builtin_themes()[0],
            ));
            let spec = QuickPromptSpec {
                name: "Ping".into(),
                template_text: "ping {{host}}".into(),
                enter: true,
                reviewed: true,
                panes: 1,
                skipped: 0,
                unattended: false,
                placeholders: parse_placeholders("ping {{host}}"),
                then: Rc::new(move |_, _, _| {
                    *sub_clone.borrow_mut() = true;
                }),
            };
            let dialog = cx.new(|cx| QuickCommandPromptDialog::new(spec, window, cx));
            cx.subscribe(&dialog, move |_, _d, req: &AppRequest, _cx| {
                if matches!(req, AppRequest::CloseDialog) {
                    *cls_clone.borrow_mut() = true;
                }
            })
            .detach();
            Host { dialog }
        });
        cx.simulate_resize(size(px(800.0), px(600.0)));
        cx.run_until_parked();
        let dialog = host.read_with(cx, |h, _| h.dialog.clone());
        dialog.update(cx, |d, cx| {
            d.fields[0]
                .1
                .update(cx, |_tf, cx| cx.emit(FieldEvent::Cancel));
        });
        cx.run_until_parked();
        assert!(*closed.borrow());
        assert!(!*submitted.borrow());
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn danger_grace_blocks_immediate_enter_and_unattended_danger_requires_tab_grace(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::confirm::DANGER_GRACE;
        use crate::ui::modal::backdrop;
        use gpui::{Render, VisualTestContext, size};
        use nekoterm_store::quick_commands::parse_placeholders;
        use std::cell::RefCell;

        struct Host {
            dialog: Entity<QuickCommandPromptDialog>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .relative()
                    .child(backdrop(self.dialog.clone(), 0))
            }
        }

        let cases = [
            ("unreviewed", "echo {{x=1}}", false, 1, false),
            ("multiline", "echo 1\necho {{x=1}}", true, 1, false),
            ("broadcast", "echo {{x=1}}", true, 2, false),
            ("unattended-danger", "echo {{x=1}}", false, 1, true),
        ];

        for (label, template, reviewed, panes, unattended) in cases {
            let submitted: Rc<RefCell<Option<String>>> = Default::default();
            let closed: Rc<RefCell<bool>> = Default::default();
            let sub_clone = submitted.clone();
            let cls_clone = closed.clone();

            let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
                cx.set_global(palette::Palette::from_theme(
                    &nekoterm_store::theme::builtin_themes()[0],
                ));
                let spec = QuickPromptSpec {
                    name: label.into(),
                    template_text: template.into(),
                    enter: true,
                    reviewed,
                    panes,
                    skipped: 0,
                    unattended,
                    placeholders: parse_placeholders(template),
                    then: Rc::new(move |resolved, _, _| {
                        *sub_clone.borrow_mut() = Some(resolved);
                    }),
                };
                let dialog = cx.new(|cx| QuickCommandPromptDialog::new(spec, window, cx));
                cx.subscribe(&dialog, move |_, _d, req: &AppRequest, _cx| {
                    if matches!(req, AppRequest::CloseDialog) {
                        *cls_clone.borrow_mut() = true;
                    }
                })
                .detach();
                Host { dialog }
            });
            cx.simulate_resize(size(px(800.0), px(600.0)));
            cx.run_until_parked();
            let dialog = host.read_with(cx, |h, _| h.dialog.clone());

            // Immediate Enter during DANGER_GRACE must be refused.
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert!(
                !*closed.borrow(),
                "{label}: must refuse during DANGER_GRACE"
            );
            assert!(submitted.borrow().is_none());

            // Past DANGER_GRACE (600ms): attended dangerous submits; unattended dangerous still
            // blocks FieldEvent::Submit during UNATTENDED_TAB_GRACE.
            dialog.update(cx, |d, _| {
                d.opened = std::time::Instant::now()
                    - DANGER_GRACE
                    - std::time::Duration::from_millis(100);
            });
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            if unattended {
                assert!(
                    !*closed.borrow(),
                    "{label}: unattended dangerous must refuse immediate field Enter before UNATTENDED_TAB_GRACE"
                );
                dialog.update(cx, |d, _| {
                    d.opened = std::time::Instant::now()
                        - UNATTENDED_TAB_GRACE
                        - std::time::Duration::from_millis(50);
                });
                cx.simulate_keystrokes("enter");
                cx.run_until_parked();
            }
            assert!(*closed.borrow(), "{label}: must submit once grace elapses");
            assert!(submitted.borrow().is_some(), "{label}: callback must run");
        }
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn prompt_dialog_with_20_variables_fits_inside_640x480_with_preview_and_buttons_visible(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::ui::modal::backdrop;
        use gpui::{Bounds, Pixels, Render, VisualTestContext, point, size};
        use nekoterm_store::quick_commands::parse_placeholders;

        struct Host {
            dialog: Entity<QuickCommandPromptDialog>,
        }
        impl Render for Host {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .size_full()
                    .relative()
                    .child(backdrop(self.dialog.clone(), 0))
            }
        }

        let template = (0..20)
            .map(|i| format!("--arg{i}={{{{var_{i}=val{i}}}}}"))
            .collect::<Vec<_>>()
            .join(" ");
        let placeholders = parse_placeholders(&template);
        assert_eq!(placeholders.len(), 20);

        let (_host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            cx.set_global(palette::Palette::from_theme(
                &nekoterm_store::theme::builtin_themes()[0],
            ));
            let spec = QuickPromptSpec {
                name: "Many vars".into(),
                template_text: template.clone(),
                enter: true,
                reviewed: false,
                panes: 2,
                skipped: 0,
                unattended: false,
                placeholders,
                then: Rc::new(|_, _, _| {}),
            };
            let dialog = cx.new(|cx| QuickCommandPromptDialog::new(spec, window, cx));
            Host { dialog }
        });
        cx.simulate_resize(size(px(640.0), px(480.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let win = Bounds::new(point(px(0.0), px(0.0)), size(px(640.0), px(480.0)));
        let frame = cx.debug_bounds("quick-prompt-frame").expect("frame drawn");
        let vars = cx
            .debug_bounds("quick-prompt-vars-box")
            .expect("vars box drawn");
        let preview = cx
            .debug_bounds("quick-prompt-preview-box")
            .expect("preview box drawn");
        let footer = cx
            .debug_bounds("quick-prompt-footer")
            .expect("footer drawn");

        let fits = |inner: Bounds<Pixels>, outer: Bounds<Pixels>| {
            inner.left() >= outer.left() - px(1.0)
                && inner.right() <= outer.right() + px(1.0)
                && inner.top() >= outer.top() - px(1.0)
                && inner.bottom() <= outer.bottom() + px(1.0)
        };
        assert!(fits(frame, win), "frame {frame:?} overflows window {win:?}");
        assert!(fits(vars, frame), "vars {vars:?} overflows frame {frame:?}");
        assert!(
            fits(preview, frame) && preview.size.height >= px(40.0),
            "preview {preview:?} not visible inside frame {frame:?}"
        );
        assert!(
            fits(footer, frame) && footer.size.height >= px(20.0),
            "footer {footer:?} not visible inside frame {frame:?}"
        );
        assert!(
            vars.bottom() <= preview.top() + px(1.0),
            "vars {vars:?} overlaps preview {preview:?}"
        );
        assert!(
            preview.bottom() <= footer.top() + px(1.0),
            "preview {preview:?} overlaps footer {footer:?}"
        );
    }
}
