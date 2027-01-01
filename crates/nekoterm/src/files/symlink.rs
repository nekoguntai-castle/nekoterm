//! SFTP `symlink` creation modal: link name + target path validation, live sanitized preview,
//! optional Production-lock arming and grace period, and [`SymlinkDialog`].

use super::model::{check_new_name, check_symlink_target, safe_text};
use crate::confirm::in_grace;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{T_BODY, T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, checkbox};
use gpui::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    KeyDownEvent, ParentElement, Render, Styled, Subscription, Window, div, px,
};
use nekoterm_core::ssh::sftp::RemotePath;
use std::time::Instant;

/// Pure check: whether the symlink dialog's inputs and Production-lock arming allow submitting.
pub fn symlink_can_submit(
    link_name: &str,
    target: &str,
    prod_lock: bool,
    prod_armed: bool,
) -> bool {
    check_new_name(link_name.trim()).is_ok()
        && check_symlink_target(target.trim()).is_ok()
        && (!prod_lock || prod_armed)
}

/// Sanitized single-line preview of the link that will be created (`<folder>/<link> -> <target>`),
/// bounded to 200 characters so long targets cannot overflow the modal.
pub fn symlink_preview(folder: &RemotePath, link_name: &str, target: &str) -> Option<String> {
    let link = link_name.trim();
    let tgt = target.trim();
    if link.is_empty() || tgt.is_empty() {
        return None;
    }
    let full_link = folder.join(link.as_bytes());
    let raw = format!(
        "{} \u{2192} {}",
        safe_text(full_link.as_bytes()),
        safe_text(tgt.as_bytes())
    );
    Some(crate::ui::display::display_text(&raw, 200))
}

/// Result emitted by [`SymlinkDialog`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SymlinkEvent {
    Create {
        link_name: String,
        target: String,
        confirmed_for_prod: bool,
    },
    Cancel,
}

pub struct SymlinkDialog {
    folder: RemotePath,
    folder_display: String,
    link_field: Entity<TextField>,
    target_field: Entity<TextField>,
    _link_sub: Subscription,
    _target_sub: Subscription,
    link_err: Option<&'static str>,
    target_err: Option<&'static str>,
    prod_lock: bool,
    prod_armed: bool,
    opened: Instant,
    focus: FocusHandle,
    did_focus: bool,
    submitted: bool,
}

impl EventEmitter<SymlinkEvent> for SymlinkDialog {}

impl Focusable for SymlinkDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl SymlinkDialog {
    pub fn new(
        folder: RemotePath,
        initial_target: String,
        prod_lock: bool,
        cx: &mut Context<Self>,
    ) -> SymlinkDialog {
        let folder_display = crate::ui::display::display_text(&safe_text(folder.as_bytes()), 200);
        let link_field = cx.new(|cx| {
            TextField::new("symlink-link-name", cx)
                .placeholder("e.g. current")
                .with_max_chars(255)
        });
        let initial_target_clone = initial_target.clone();
        let target_field = cx.new(|cx| {
            TextField::new("symlink-target", cx)
                .with_text(&initial_target_clone)
                .placeholder("e.g. ../releases/v2 or /var/log/app")
                .with_max_chars(4096)
        });
        let link_sub = cx.subscribe(&link_field, |this, f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => {
                let text = f.read(cx).text().to_string();
                let err = if text.is_empty() {
                    None
                } else {
                    check_new_name(text.trim()).err()
                };
                this.link_err = err;
                let invalid = err.is_some();
                f.update(cx, |f, cx| f.set_invalid(invalid, cx));
                cx.notify();
            }
            FieldEvent::Submit => this.submit(cx),
            FieldEvent::Cancel => this.cancel(cx),
        });
        let target_sub = cx.subscribe(&target_field, |this, f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => {
                let text = f.read(cx).text().to_string();
                let err = if text.is_empty() {
                    None
                } else {
                    check_symlink_target(text.trim()).err()
                };
                this.target_err = err;
                let invalid = err.is_some();
                f.update(cx, |f, cx| f.set_invalid(invalid, cx));
                cx.notify();
            }
            FieldEvent::Submit => this.submit(cx),
            FieldEvent::Cancel => this.cancel(cx),
        });
        let target_err = if initial_target.is_empty() {
            None
        } else {
            check_symlink_target(initial_target.trim()).err()
        };
        SymlinkDialog {
            folder,
            folder_display,
            link_field,
            target_field,
            _link_sub: link_sub,
            _target_sub: target_sub,
            link_err: None,
            target_err,
            prod_lock,
            prod_armed: false,
            opened: Instant::now(),
            focus: cx.focus_handle(),
            did_focus: false,
            submitted: false,
        }
    }

    /// Update Production-lock state while the dialog is open: turning it on resets arming and the
    /// grace period so an accidental quick Enter cannot slip through.
    pub fn set_prod_lock(&mut self, prod_lock: bool, cx: &mut Context<Self>) {
        if self.prod_lock != prod_lock {
            self.prod_lock = prod_lock;
            self.prod_armed = false;
            if prod_lock {
                self.opened = Instant::now();
            }
            cx.notify();
        }
    }

    #[cfg(all(test, not(windows)))]
    fn can_submit(&self, cx: &gpui::App) -> bool {
        let link = self.link_field.read(cx).text();
        let target = self.target_field.read(cx).text();
        symlink_can_submit(link, target, self.prod_lock, self.prod_armed)
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        let link_name = self.link_field.read(cx).text().trim().to_string();
        let target = self.target_field.read(cx).text().trim().to_string();
        self.link_err = check_new_name(&link_name).err();
        self.target_err = check_symlink_target(&target).err();
        let link_invalid = self.link_err.is_some();
        let target_invalid = self.target_err.is_some();
        self.link_field
            .update(cx, |f, cx| f.set_invalid(link_invalid, cx));
        self.target_field
            .update(cx, |f, cx| f.set_invalid(target_invalid, cx));
        if !symlink_can_submit(&link_name, &target, self.prod_lock, self.prod_armed) {
            cx.notify();
            return;
        }
        if self.prod_lock && in_grace(self.opened, Instant::now()) {
            return;
        }
        self.submitted = true;
        cx.emit(SymlinkEvent::Create {
            link_name,
            target,
            confirmed_for_prod: self.prod_lock && self.prod_armed,
        });
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.submitted {
            return;
        }
        self.submitted = true;
        cx.emit(SymlinkEvent::Cancel);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.cancel(cx);
            cx.stop_propagation();
        }
    }
}

impl Render for SymlinkDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.did_focus {
            self.did_focus = true;
            let f = self.link_field.clone();
            f.update(cx, |f, cx| {
                f.select_all(cx);
                f.focus(window);
            });
        }
        let p = palette::current(cx);
        self.link_field.update(cx, |f, _| f.set_palette(p));
        self.target_field.update(cx, |f, _| f.set_palette(p));

        let link_text = self.link_field.read(cx).text().to_string();
        let target_text = self.target_field.read(cx).text().to_string();
        let can_submit =
            symlink_can_submit(&link_text, &target_text, self.prod_lock, self.prod_armed);
        let preview = symlink_preview(&self.folder, &link_text, &target_text);

        let mut body = div().vbox().gap(px(10.0)).text_color(hsla(p.text));
        if self.prod_lock {
            body = body.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.danger))
                    .child("PROD LOCK: Creating a symlink on a Production host."),
            );
        }
        body = body.child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(format!("Folder: {}", self.folder_display)),
        );

        let mut link_col = div()
            .vbox()
            .gap(px(4.0))
            .child(
                div()
                    .text_size(px(T_BODY))
                    .text_color(hsla(p.text))
                    .child("Link name"),
            )
            .child(self.link_field.clone());
        if let Some(err) = self.link_err {
            link_col = link_col.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.danger))
                    .child(err),
            );
        }
        body = body.child(link_col);

        let mut target_col = div()
            .vbox()
            .gap(px(4.0))
            .child(
                div()
                    .text_size(px(T_BODY))
                    .text_color(hsla(p.text))
                    .child("Target path"),
            )
            .child(self.target_field.clone());
        if let Some(err) = self.target_err {
            target_col = target_col.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.danger))
                    .child(err),
            );
        }
        body = body.child(target_col);

        let preview_text = preview.unwrap_or_else(|| {
            "Enter a link name and target path (relative or absolute).".to_string()
        });
        body = body.child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(preview_text),
        );

        if self.prod_lock {
            body = body.child(checkbox(
                "symlink-prod-arm",
                "Allow creating a symlink on Production",
                self.prod_armed,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.prod_armed = !this.prod_armed;
                    cx.notify();
                }),
            ));
        }

        let create_btn = if self.prod_lock {
            Btn::danger("symlink-create", "Create symlink", &p)
        } else {
            Btn::primary("symlink-create", "Create symlink", &p)
        };
        let footer = dialog_footer()
            .child(
                Btn::secondary("symlink-cancel", "Cancel", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.cancel(cx))),
            )
            .child(
                create_btn
                    .enabled(can_submit)
                    .on(cx.listener(|this, _e, _w, cx| this.submit(cx))),
            )
            .into_any_element();

        dialog_root("symlink-dialog", &self.focus, cx.listener(Self::on_key)).child(modal_frame(
            &p,
            window,
            "Create symlink".to_string(),
            460.0,
            body.into_any_element(),
            Some(footer),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symlink_can_submit_validates_inputs_and_prod_lock() {
        assert!(!symlink_can_submit("", "/etc/hosts", false, false));
        assert!(!symlink_can_submit("a/b", "/etc/hosts", false, false));
        assert!(!symlink_can_submit("link", "", false, false));
        assert!(!symlink_can_submit("link", "   ", false, false));
        assert!(symlink_can_submit("link", "../target", false, false));
        assert!(symlink_can_submit("link", "/abs/target", false, false));

        // Prod lock blocks until explicitly armed.
        assert!(!symlink_can_submit("link", "/abs/target", true, false));
        assert!(symlink_can_submit("link", "/abs/target", true, true));
    }

    #[test]
    fn symlink_preview_sanitizes_untrusted_text() {
        let folder = RemotePath::from(b"/srv/app".to_vec());
        assert_eq!(symlink_preview(&folder, "", "/etc/hosts"), None);
        assert_eq!(symlink_preview(&folder, "cur", ""), None);
        assert_eq!(
            symlink_preview(&folder, "current", "../releases/v2").as_deref(),
            Some("/srv/app/current \u{2192} ../releases/v2")
        );
        // Bidi/control characters in target are visibly escaped.
        let evil = symlink_preview(&folder, "cur", "a\u{202E}b").expect("preview");
        assert!(!evil.contains('\u{202E}'));

        // Very long (4096-byte) targets are bounded to fit the modal.
        let long_target = "x".repeat(4096);
        let bounded = symlink_preview(&folder, "cur", &long_target).expect("preview");
        assert!(
            bounded.chars().count() <= 201,
            "len={}",
            bounded.chars().count()
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn symlink_dialog_emits_once_and_respects_prod_lock(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let events: Rc<RefCell<Vec<SymlinkEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let evs = events.clone();
        let dialog = cx.new(|cx| {
            SymlinkDialog::new(
                RemotePath::from(b"/srv".to_vec()),
                "../releases/v1".into(),
                true,
                cx,
            )
        });
        cx.update(|cx| {
            cx.subscribe(&dialog, move |_d, ev: &SymlinkEvent, _cx| {
                evs.borrow_mut().push(ev.clone());
            })
            .detach();
        });

        // Set link name; still blocked because prod_lock is on and unarmed.
        dialog.update(cx, |d, cx| {
            d.link_field.update(cx, |f, cx| f.set_text("current", cx));
            d.opened = Instant::now() - std::time::Duration::from_secs(5);
            d.submit(cx);
        });
        assert!(
            events.borrow().is_empty(),
            "prod lock blocks unarmed submit"
        );

        // Arm and submit twice: emits exactly once with confirmed_for_prod = true.
        dialog.update(cx, |d, cx| {
            d.prod_armed = true;
            d.submit(cx);
            d.submit(cx);
        });
        assert_eq!(
            *events.borrow(),
            vec![SymlinkEvent::Create {
                link_name: "current".into(),
                target: "../releases/v1".into(),
                confirmed_for_prod: true,
            }]
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn symlink_dialog_set_prod_lock_disarms_mid_dialog(cx: &mut gpui::TestAppContext) {
        let dialog = cx.new(|cx| {
            SymlinkDialog::new(
                RemotePath::from(b"/srv".to_vec()),
                "target".into(),
                false,
                cx,
            )
        });
        dialog.update(cx, |d, cx| {
            d.link_field.update(cx, |f, cx| f.set_text("link", cx));
            assert!(d.can_submit(cx));
            d.set_prod_lock(true, cx);
            assert!(!d.prod_armed);
            assert!(!d.can_submit(cx));
        });
    }
}
