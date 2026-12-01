//! The keyboard shortcuts sheet and the About dialog. What they show is made by `discover` (pure).
//!
//! **The sheet is read-only.** No row has an edit control, no row captures a key, and a click on a
//! row does nothing: looking can never change a binding or start an action (owner's rule). The one
//! way to change keys is the "Edit shortcuts" button, which opens Settings, Keybindings, where the
//! recorder, the conflict warning, reset and Save live.

use crate::app::{AppRequest, DialogKind, KeymapGlobal, SettingsSection};
use crate::discover::{self, AboutInfo};
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button};
use gpui::{
    AppContext, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled,
    Subscription, Window, div, px,
};

pub struct ShortcutsDialog {
    field: Entity<TextField>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    _sub: Subscription,
}

impl EventEmitter<AppRequest> for ShortcutsDialog {}

impl Focusable for ShortcutsDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ShortcutsDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> ShortcutsDialog {
        let field =
            cx.new(|cx| TextField::new("shortcuts-field", cx).placeholder("Search shortcuts"));
        let sub = cx.subscribe_in(
            &field,
            window,
            |_this, _f, ev: &FieldEvent, _w, cx| match ev {
                FieldEvent::Changed => cx.notify(),
                FieldEvent::Submit => {}
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            },
        );
        field.update(cx, |f, _| f.focus(window));
        ShortcutsDialog {
            field,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            _sub: sub,
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }
}

impl Render for ShortcutsDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.field.update(cx, |f, _| f.set_palette(p));
        // The live keymap, read every time the sheet is drawn.
        let keymap = cx
            .try_global::<KeymapGlobal>()
            .map(|k| k.0.clone())
            .unwrap_or_default();
        let query = self.field.read(cx).text().to_string();
        let sections = discover::sections(&keymap, &query);
        // Room on the right for the scrollbar thumb, which is drawn over the list.
        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER));
        if sections.is_empty() {
            list = list.child(
                div()
                    .text_color(hsla(p.text_dim))
                    .child("No shortcut matches."),
            );
        }
        for s in sections {
            let mut block = div().flex().flex_col().child(
                div()
                    .py(px(3.0))
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(s.group.title()),
            );
            for r in s.rows {
                block = block.child(
                    div()
                        .flex()
                        .flex_row()
                        .justify_between()
                        .gap(px(12.0))
                        .py(px(3.0))
                        .child(div().min_w_0().truncate().child(if r.conflict {
                            format!("{} {}", r.title, discover::CONFLICT_NOTE)
                        } else {
                            r.title
                        }))
                        .child(
                            div()
                                .flex_none()
                                .text_color(hsla(p.text_dim))
                                .child(r.keys.join("  /  ")),
                        ),
                );
            }
            list = list.child(block);
        }
        let body = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .min_h_0()
            .child(self.field.clone())
            .child(
                scroll_container("shortcuts-list", &self.scroll, &p)
                    .max_h(px(380.0))
                    .child(list),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child("This list only shows the keys. To change one, use Edit shortcuts."),
            );
        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(button(
                "shortcuts-edit",
                "Edit shortcuts",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                    cx.emit(AppRequest::CloseDialog);
                    cx.emit(AppRequest::Open(DialogKind::Settings(
                        SettingsSection::Keybindings,
                    )));
                }),
            ))
            .child(button(
                "shortcuts-close",
                "Close",
                ButtonKind::Primary,
                true,
                &p,
                cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                    cx.emit(AppRequest::CloseDialog)
                }),
            ));
        div()
            .id("shortcuts-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                "Keyboard shortcuts",
                560.0,
                body.into_any_element(),
                Some(footer.into_any_element()),
            ))
    }
}

pub struct AboutDialog {
    info: AboutInfo,
    focus: FocusHandle,
}

impl EventEmitter<AppRequest> for AboutDialog {}

impl Focusable for AboutDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl AboutDialog {
    pub fn new(info: AboutInfo, window: &mut Window, cx: &mut Context<Self>) -> AboutDialog {
        let focus = cx.focus_handle();
        window.focus(&focus);
        AboutDialog { info, focus }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }
}

impl Render for AboutDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let mut body = div().flex().flex_col().gap(px(6.0));
        for (label, value) in discover::about_rows(&self.info) {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(12.0))
                    .child(
                        div()
                            .w(px(150.0))
                            .flex_none()
                            .text_color(hsla(p.text_dim))
                            .child(label),
                    )
                    .child(div().min_w_0().child(value)),
            );
        }
        let text = discover::about_text(&self.info);
        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(button(
                "about-copy",
                "Copy",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(move |_this, _e: &gpui::ClickEvent, _w, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                    cx.emit(AppRequest::Toast(
                        crate::ui::toast::ToastLevel::Success,
                        "Copied to clipboard".into(),
                    ));
                }),
            ))
            .child(button(
                "about-check",
                "Check for updates",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                    cx.emit(AppRequest::CloseDialog);
                    cx.emit(AppRequest::Run(crate::actions::Action::CheckForUpdates));
                }),
            ))
            .child(button(
                "about-close",
                "Close",
                ButtonKind::Primary,
                true,
                &p,
                cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                    cx.emit(AppRequest::CloseDialog)
                }),
            ));
        div()
            .id("about-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                "About NekoTerm",
                460.0,
                body.into_any_element(),
                Some(footer.into_any_element()),
            ))
    }
}
