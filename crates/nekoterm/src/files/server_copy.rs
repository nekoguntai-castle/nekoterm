//! Remote-to-remote server copy modal (`FilesView` -> another live connected `FilesView`).
//!
//! Streams directly from source SFTP client to destination SFTP client via
//! `nekoterm_core::ssh::sftp::run_transfer_with` (zero local temp files) and enforces Prod-Lock
//! arming + grace period whenever the chosen destination server is Production-locked.

use super::FilesView;
use super::model::safe_text;
use crate::confirm::in_grace;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, badge, checkbox};
use gpui::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, WeakEntity, Window, div, px,
};
use nekoterm_core::ssh::sftp::{RemotePath, SftpClient};
use std::time::Instant;

/// One live connected remote destination `FilesView` available for server-to-server copy.
#[derive(Clone)]
pub struct RemoteCopyTarget {
    pub owner_id: u64,
    pub label: String,
    pub cwd: RemotePath,
    pub client: SftpClient,
    pub prod_lock: bool,
    pub view: WeakEntity<FilesView>,
}

/// Event emitted by [`ServerCopyDialog`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerCopyEvent {
    Copy {
        target_idx: usize,
        dest_dir: RemotePath,
        confirmed_for_prod: bool,
    },
    Cancel,
}

/// Pure check: whether the server-to-server copy modal may be submitted.
pub fn server_copy_can_submit(
    has_targets: bool,
    dest_dir: &str,
    target_prod_lock: bool,
    prod_armed: bool,
) -> bool {
    let d = dest_dir.trim();
    has_targets && !d.is_empty() && !d.contains('\0') && (!target_prod_lock || prod_armed)
}

pub struct ServerCopyDialog {
    summary: String,
    targets: Vec<RemoteCopyTarget>,
    selected: usize,
    dest_field: Entity<TextField>,
    _dest_sub: Subscription,
    prod_armed: bool,
    opened: Instant,
    focus: FocusHandle,
    did_focus: bool,
    submitted: bool,
}

impl EventEmitter<ServerCopyEvent> for ServerCopyDialog {}

impl Focusable for ServerCopyDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ServerCopyDialog {
    pub fn new(
        summary: String,
        targets: Vec<RemoteCopyTarget>,
        initial_selected: usize,
        initial_dest_override: Option<RemotePath>,
        cx: &mut Context<Self>,
    ) -> Self {
        let selected = initial_selected.min(targets.len().saturating_sub(1));
        let initial_dir = initial_dest_override
            .or_else(|| targets.get(selected).map(|t| t.cwd.clone()))
            .map(|p| safe_text(p.as_bytes()))
            .unwrap_or_else(|| "/".into());
        let dest_field = cx.new(|cx| {
            TextField::new("server-copy-dest", cx)
                .with_text(&initial_dir)
                .placeholder("/remote/destination/folder")
                .with_max_chars(4096)
        });
        let dest_sub = cx.subscribe(&dest_field, |this, _, ev: &FieldEvent, cx| match ev {
            FieldEvent::Submit => this.submit(cx),
            FieldEvent::Cancel => this.cancel(cx),
            FieldEvent::Changed => cx.notify(),
        });
        Self {
            summary,
            targets,
            selected,
            dest_field,
            _dest_sub: dest_sub,
            prod_armed: false,
            opened: Instant::now(),
            focus: cx.focus_handle(),
            did_focus: false,
            submitted: false,
        }
    }

    fn select_target(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx >= self.targets.len() || idx == self.selected {
            return;
        }
        self.selected = idx;
        self.prod_armed = false;
        if self.targets[idx].prod_lock {
            self.opened = Instant::now();
        }
        let dir = safe_text(self.targets[idx].cwd.as_bytes());
        self.dest_field.update(cx, |f, cx| f.set_text(&dir, cx));
        cx.notify();
    }

    fn target_prod_locked(&self) -> bool {
        self.targets.get(self.selected).is_some_and(|t| t.prod_lock)
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        let prod_lock = self.target_prod_locked();
        let dest_text = self.dest_field.read(cx).text().trim().to_string();
        if !server_copy_can_submit(
            !self.targets.is_empty(),
            &dest_text,
            prod_lock,
            self.prod_armed,
        ) {
            return;
        }
        if prod_lock && in_grace(self.opened, Instant::now()) {
            return;
        }
        self.submitted = true;
        cx.emit(ServerCopyEvent::Copy {
            target_idx: self.selected,
            dest_dir: RemotePath::new(dest_text.into_bytes()),
            confirmed_for_prod: prod_lock && self.prod_armed,
        });
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        self.submitted = true;
        cx.emit(ServerCopyEvent::Cancel);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.cancel(cx);
            cx.stop_propagation();
        }
    }
}

impl Render for ServerCopyDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.did_focus {
            self.did_focus = true;
            let f = self.dest_field.clone();
            f.update(cx, |f, cx| {
                f.select_all(cx);
                f.focus(window);
            });
        }
        let p = palette::current(cx);
        self.dest_field.update(cx, |f, _| f.set_palette(p));

        let prod_lock = self.target_prod_locked();
        let can_submit = server_copy_can_submit(
            !self.targets.is_empty(),
            self.dest_field.read(cx).text(),
            prod_lock,
            self.prod_armed,
        );

        let mut list = div()
            .id("server-copy-targets")
            .vbox()
            .gap(px(4.0))
            .max_h(px(160.0))
            .overflow_y_scroll();
        for (idx, t) in self.targets.iter().enumerate() {
            let is_sel = idx == self.selected;
            let hover = p.hover;
            let label = display_text(&t.label, 80);
            let mut row = div()
                .id(("server-copy-target", idx))
                .hbox_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(R_CONTROL))
                .border_1()
                .border_color(hsla(if is_sel { p.accent } else { p.border }))
                .bg(hsla(if is_sel { p.selected } else { p.raised }))
                .cursor_pointer()
                .hover(move |s| s.bg(hsla(hover)))
                .on_click(cx.listener(move |this, _e, _w, cx| this.select_target(idx, cx)))
                .child(
                    div()
                        .text_size(px(T_SMALL))
                        .text_color(hsla(if is_sel { p.selected_text } else { p.text }))
                        .child(label),
                );
            if t.prod_lock {
                row = row.child(badge("PROD", p.panel, p.danger));
            }
            list = list.child(row);
        }

        let mut body = div()
            .vbox()
            .gap(px(10.0))
            .child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text))
                    .child(self.summary.clone()),
            )
            .child(
                div()
                    .vbox()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child("Destination server (streams directly via SFTP, zero local temp files)"),
                    )
                    .child(list),
            )
            .child(
                div()
                    .vbox()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child("Destination folder"),
                    )
                    .child(self.dest_field.clone()),
            );

        if prod_lock {
            body = body
                .child(
                    div()
                        .px(px(10.0))
                        .py(px(6.0))
                        .rounded(px(R_CONTROL))
                        .border_1()
                        .border_color(hsla(p.danger))
                        .bg(hsla(p.panel))
                        .text_size(px(T_SMALL))
                        .text_color(hsla(p.danger))
                        .child("PROD LOCK: The selected destination server is marked Production."),
                )
                .child(checkbox(
                    "server-copy-prod-arm",
                    "Allow copying files to Production",
                    self.prod_armed,
                    true,
                    &p,
                    cx.listener(|this, _e, _w, cx| {
                        this.prod_armed = !this.prod_armed;
                        cx.notify();
                    }),
                ));
        }

        let footer = dialog_footer()
            .child(
                Btn::secondary("server-copy-cancel", "Cancel", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.cancel(cx))),
            )
            .child(
                Btn::primary("server-copy-go", "Copy", &p)
                    .enabled(can_submit)
                    .on(cx.listener(|this, _e, _w, cx| this.submit(cx))),
            );

        dialog_root("server-copy-dialog", &self.focus, cx.listener(Self::on_key)).child(
            modal_frame(
                &p,
                window,
                "Copy to another server",
                500.0,
                body.into_any_element(),
                Some(footer.into_any_element()),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_copy_submit_requires_target_nonempty_dest_and_prod_arming() {
        assert!(!server_copy_can_submit(false, "/tmp", false, false));
        assert!(!server_copy_can_submit(true, "", false, false));
        assert!(!server_copy_can_submit(true, "/tmp/\0bad", false, false));
        assert!(server_copy_can_submit(true, "/tmp", false, false));
        assert!(!server_copy_can_submit(true, "/tmp", true, false));
        assert!(server_copy_can_submit(true, "/tmp", true, true));
    }
}
