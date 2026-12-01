//! The details dialog: version, the release notes as plain text (scrollable, bounded, control and
//! bidi characters already written out by the core), and the choices Install (only where this
//! build can install), Later (the default) and Skip this version. While downloading it shows
//! progress and Cancel; when the installer is verified it says the installer will start and
//! NekoTerm will close.
//!
//! Built like the app's other dialogs (an entity that emits `AppRequest::CloseDialog`, drawn
//! through `modal_frame`). Notes are never markup and never a link; the only address shown is the
//! fixed releases page of the app, as text.

use super::UpdateController;
use super::state::Phase;
use crate::app::AppRequest;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::widgets::{ButtonKind, button};
use gpui::{
    ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Subscription, Window,
    div, px,
};

pub struct UpdateDialog {
    ctl: Entity<UpdateController>,
    focus: FocusHandle,
    /// The default button: Later.
    later_focus: FocusHandle,
    install_focus: FocusHandle,
    skip_focus: FocusHandle,
    scroll: ScrollHandle,
    _obs: Subscription,
}

impl EventEmitter<AppRequest> for UpdateDialog {}

impl Focusable for UpdateDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl UpdateDialog {
    pub fn new(
        ctl: Entity<UpdateController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> UpdateDialog {
        let later_focus = cx.focus_handle().tab_stop(true);
        // Default focus is Later: a stray Enter or Space cannot start a download.
        window.focus(&later_focus);
        // The controller changes while the dialog is open (progress, a failed download).
        let obs = cx.observe(&ctl, |_this, _ctl, cx| cx.notify());
        if let Some(o) = ctl.read(cx).offer() {
            // What the dialog will show (already written out by the core): the end-to-end script reads it.
            let shown: String = o.notes.chars().take(160).collect();
            // How many characters of the notes as shown are controls or invisible: must be 0.
            let unsafe_n = o
                .notes
                .chars()
                .filter(|c| {
                    (c.is_control() && *c != '\n')
                        || nekoterm_core::stream::text::is_hidden_char(*c)
                })
                .count();
            eprintln!(
                "nekoterm: update: details opened for {} (notes_unsafe={unsafe_n}, notes: {shown:?})",
                o.version
            );
        }
        UpdateDialog {
            ctl,
            focus: cx.focus_handle(),
            later_focus,
            install_focus: cx.focus_handle().tab_stop(true),
            skip_focus: cx.focus_handle().tab_stop(true),
            scroll: ScrollHandle::new(),
            _obs: obs,
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        cx.emit(AppRequest::CloseDialog);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.close(cx);
            cx.stop_propagation();
        }
    }
}

fn megabytes(n: u64) -> String {
    format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
}

impl Render for UpdateDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let ctl = self.ctl.clone();
        let c = ctl.read(cx);
        let phase = c.phase();
        let ready = c.ready();
        let checking = c.checking();
        let cancellable = c.cancellable();
        let installable = c.installable();
        let problem = c.problem().map(str::to_string);
        let (done, total) = c.progress();
        let running = c.running();
        let reopen_tabs = crate::app::settings(cx).reopen_tabs_after_update;
        let (version, title, notes) = match c.offer() {
            Some(o) => (Some(o.version), o.title.clone(), o.notes.clone()),
            None => (None, String::new(), String::new()),
        };
        let heading = match version {
            Some(v) => format!("NekoTerm {v} is available"),
            None => "No update".to_string(),
        };

        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .text_color(hsla(p.text));
        body = body.child(div().child(match version {
            Some(v) => match running {
                Some(r) => format!("Version {v} is available. You have {r}."),
                None => format!("Version {v} is available."),
            },
            None => "There is no new version.".to_string(),
        }));
        if !title.is_empty() {
            body = body.child(div().text_color(hsla(p.text_dim)).child(title));
        }
        // The notes: plain text, one block per line, in a box that scrolls.
        let mut lines = div().flex().flex_col().px_2().py_1().text_size(px(12.0));
        for line in notes.lines() {
            lines = lines.child(div().min_h(px(8.0)).child(line.to_string()));
        }
        if !notes.is_empty() {
            body = body.child(
                scroll_container("update-notes", &self.scroll, &p)
                    .max_h(px(220.0))
                    .border_1()
                    .border_color(hsla(p.border))
                    .rounded(px(4.0))
                    .child(lines),
            );
        }
        if notes.is_empty() && version.is_some() {
            body = body.child(
                div()
                    .text_color(hsla(p.text_dim))
                    .child("This release has no notes."),
            );
        }
        if installable && version.is_some() {
            let line = if reopen_tabs {
                "After the update NekoTerm reopens your tabs as Reconnect tabs (nothing connects by itself) and opens a What's new tab. Change this in Settings, General."
            } else {
                "After the update NekoTerm opens a What's new tab. Your tabs are not reopened (Settings, General)."
            };
            body = body.child(div().text_color(hsla(p.text_dim)).child(line));
        }
        match phase {
            Phase::Downloading => {
                let frac = if total > 0 {
                    (done as f32 / total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                body = body
                    .child(div().child(format!(
                        "Downloading and checking the installer: {} of {}",
                        megabytes(done),
                        megabytes(total)
                    )))
                    .child(
                        div()
                            .h(px(8.0))
                            .w_full()
                            .bg(hsla(p.border))
                            .rounded(px(4.0))
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative(frac))
                                    .bg(hsla(p.accent))
                                    .rounded(px(4.0)),
                            ),
                    );
            }
            Phase::Quitting | Phase::Started => {
                body = body.child(
                    div().child("NekoTerm is closing. The installer starts when it has closed."),
                );
            }
            _ => {
                if ready {
                    body = body.child(div().child(
                        "The installer was downloaded and its signature checked. Install and close starts it and closes NekoTerm.",
                    ));
                } else if checking {
                    body = body.child(div().text_color(hsla(p.text_dim)).child(
                        "NekoTerm is checking for updates. Install is available when that is done.",
                    ));
                }
                if !installable && version.is_some() {
                    body = body.child(div().text_color(hsla(p.text_dim)).child(format!(
                        "NekoTerm cannot install this itself on this computer yet. Get the new version from {}",
                        UpdateController::releases_page()
                    )));
                }
            }
        }
        if let Some(why) = problem {
            body = body.child(div().text_color(hsla(p.danger)).child(why));
        }

        let has_offer = version.is_some();
        let later = button(
            "update-dlg-later",
            if has_offer { "Later" } else { "Close" },
            ButtonKind::Secondary,
            true,
            &p,
            cx.listener(move |this, _e: &gpui::ClickEvent, _w, cx| {
                if has_offer {
                    this.ctl.update(cx, |c, cx| c.later(cx));
                }
                this.close(cx);
            }),
        )
        .track_focus(&self.later_focus);
        let footer = match phase {
            Phase::Downloading => div().flex().gap(px(8.0)).child(button(
                "update-dlg-cancel",
                "Cancel",
                ButtonKind::Secondary,
                cancellable,
                &p,
                cx.listener(|this, _e: &gpui::ClickEvent, _w, cx| {
                    this.ctl.update(cx, |c, cx| c.cancel_download(cx))
                }),
            )),
            _ => {
                let mut f = div().flex().gap(px(8.0));
                if version.is_some() {
                    if ready || installable {
                        f = f.child(
                            button(
                                "update-dlg-install",
                                if ready {
                                    "Install and close"
                                } else {
                                    "Install"
                                },
                                ButtonKind::Primary,
                                !checking && matches!(phase, Phase::Idle | Phase::Checking { .. }),
                                &p,
                                cx.listener(|this, _e: &gpui::ClickEvent, _w, cx| {
                                    this.ctl.update(cx, |c, cx| c.install(cx))
                                }),
                            )
                            .track_focus(&self.install_focus),
                        );
                    } else {
                        f = f.child(button(
                            "update-dlg-copy",
                            "Copy address",
                            ButtonKind::Primary,
                            true,
                            &p,
                            cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    UpdateController::releases_page().to_string(),
                                ));
                            }),
                        ));
                    }
                }
                f = f.child(later);
                if phase == Phase::Idle && version.is_some() {
                    f = f.child(
                        button(
                            "update-dlg-skip",
                            "Skip this version",
                            ButtonKind::Secondary,
                            true,
                            &p,
                            cx.listener(|this, _e: &gpui::ClickEvent, _w, cx| {
                                this.ctl.update(cx, |c, cx| c.skip(cx));
                                this.close(cx);
                            }),
                        )
                        .track_focus(&self.skip_focus),
                    );
                }
                f
            }
        };
        div()
            .id("update-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                heading,
                560.0,
                body.into_any_element(),
                Some(footer.into_any_element()),
            ))
    }
}
