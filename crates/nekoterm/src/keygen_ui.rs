//! Built-in SSH keypair generator and `ssh-copy-id` dialog (`DialogKind::Keygen`, `Action::GenerateSshKey`).

use crate::app::{AppRequest, ConfirmSpec, DialogKind, bg};
use crate::ui::display::display_text;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{ButtonKind, button, checkbox, form_row, message, segment, segmented};
use gpui::{
    App, AppContext, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, ScrollHandle, Styled,
    Subscription, Window, div, px,
};
use nekoterm_core::ssh::SshConnection;
use nekoterm_core::ssh::keygen::{self, CopyKeyOutcome, GeneratedKey, KeyAlgorithm, KeygenSpec};
use std::path::PathBuf;
use std::sync::Weak;
use zeroize::Zeroizing;

/// Live SSH session available for `"Install on active SSH host..."`.
#[derive(Clone)]
pub struct ActiveSshTarget {
    pub label: String,
    pub conn: Weak<SshConnection>,
}

pub struct KeygenDialog {
    algorithm: KeyAlgorithm,
    comment: Entity<TextField>,
    passphrase: Entity<TextField>,
    passphrase_confirm: Entity<TextField>,
    path: Entity<TextField>,
    path_edited: bool,
    overwrite: bool,
    generating: bool,
    copying: bool,
    error: Option<String>,
    status: Option<(bool, String)>,
    generated: Option<GeneratedKey>,
    active_ssh: Option<ActiveSshTarget>,
    scroll: ScrollHandle,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl EventEmitter<AppRequest> for KeygenDialog {}

impl Focusable for KeygenDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn default_path_text(alg: KeyAlgorithm) -> String {
    keygen::default_key_path(alg)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("~/.ssh/{}", alg.default_filename()))
}

impl KeygenDialog {
    pub fn new(
        active_ssh: Option<ActiveSshTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let user = nekoterm_core::platform::user_name();
        let comment = cx.new(|cx| {
            TextField::new("keygen-comment", cx)
                .placeholder("user@host")
                .with_text(&format!("{user}@nekoterm"))
        });
        let passphrase = cx.new(|cx| {
            TextField::new("keygen-pass", cx)
                .placeholder("optional passphrase")
                .masked()
        });
        let passphrase_confirm = cx.new(|cx| {
            TextField::new("keygen-pass-confirm", cx)
                .placeholder("confirm passphrase")
                .masked()
        });
        let path = cx.new(|cx| {
            TextField::new("keygen-path", cx)
                .placeholder("~/.ssh/id_ed25519")
                .with_text(&default_path_text(KeyAlgorithm::Ed25519))
        });

        let mut subs = Vec::new();
        for f in [&comment, &passphrase, &passphrase_confirm] {
            subs.push(cx.subscribe(f, |this, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    this.error = None;
                    cx.notify();
                }
                FieldEvent::Submit => this.generate(cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            }));
        }
        subs.push(
            cx.subscribe(&path, |this, _f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    this.path_edited = true;
                    this.error = None;
                    cx.notify();
                }
                FieldEvent::Submit => this.generate(cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
            }),
        );

        comment.update(cx, |f, _| f.focus(window));
        KeygenDialog {
            algorithm: KeyAlgorithm::Ed25519,
            comment,
            passphrase,
            passphrase_confirm,
            path,
            path_edited: false,
            overwrite: false,
            generating: false,
            copying: false,
            error: None,
            status: None,
            generated: None,
            active_ssh,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            _subs: subs,
        }
    }

    fn set_algorithm(&mut self, alg: KeyAlgorithm, cx: &mut Context<Self>) {
        if self.algorithm == alg {
            return;
        }
        self.algorithm = alg;
        if !self.path_edited {
            self.path
                .update(cx, |f, cx| f.set_text(&default_path_text(alg), cx));
        }
        self.error = None;
        cx.notify();
    }

    fn generate(&mut self, cx: &mut Context<Self>) {
        if self.generating {
            return;
        }
        let pass = Zeroizing::new(self.passphrase.read(cx).text().to_string());
        let confirm = Zeroizing::new(self.passphrase_confirm.read(cx).text().to_string());
        if *pass != *confirm {
            self.error = Some("Passphrases do not match.".into());
            cx.notify();
            return;
        }
        let path_text = self.path.read(cx).text().trim().to_string();
        if path_text.is_empty() {
            self.error = Some("Output path must not be empty.".into());
            cx.notify();
            return;
        }
        let spec = KeygenSpec {
            algorithm: self.algorithm,
            comment: self.comment.read(cx).text().to_string(),
            passphrase: (!pass.is_empty()).then_some(pass),
            private_path: PathBuf::from(&path_text),
            overwrite: self.overwrite,
        };
        if self.overwrite {
            let expanded = nekoterm_core::platform::expand_tilde(&path_text);
            let pub_path = keygen::public_path_for(&expanded);
            if expanded.symlink_metadata().is_ok() || pub_path.symlink_metadata().is_ok() {
                let me = cx.entity().downgrade();
                let pending = std::rc::Rc::new(std::cell::RefCell::new(Some(spec)));
                cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
                    title: "Overwrite existing SSH key".into(),
                    message: format!(
                        "Overwrite existing key files at \"{}\"?",
                        display_text(&expanded.display().to_string(), 100)
                    ),
                    confirm_label: "Overwrite".into(),
                    danger: true,
                    starts_on_confirm: false,
                    unattended: false,
                    quiet_period: false,
                    alt: None,
                    details: Vec::new(),
                    require_phrase: None,
                    then: std::rc::Rc::new(move |_w, cx| {
                        if let Some(spec) = pending.borrow_mut().take() {
                            let _ = me.update(cx, |this, cx| this.start_generate(spec, cx));
                        }
                    }),
                })));
                return;
            }
        }
        self.start_generate(spec, cx);
    }

    fn start_generate(&mut self, spec: KeygenSpec, cx: &mut Context<Self>) {
        if self.generating {
            return;
        }
        self.generating = true;
        self.error = None;
        self.status = None;
        cx.notify();

        bg(
            cx,
            move || keygen::generate_and_write(&spec),
            |this, res, cx| {
                this.generating = false;
                match res {
                    Ok(gen_key) => {
                        this.passphrase.update(cx, |f, cx| f.set_text("", cx));
                        this.passphrase_confirm
                            .update(cx, |f, cx| f.set_text("", cx));
                        this.status = Some((
                            true,
                            format!("Generated keypair at {}", gen_key.private_path.display()),
                        ));
                        this.generated = Some(gen_key);
                    }
                    Err(e) => {
                        this.error = Some(e.to_string());
                    }
                }
                cx.notify();
            },
        );
    }

    fn ask_install_on_host(&mut self, cx: &mut Context<Self>) {
        if self.copying {
            return;
        }
        let Some(gen_key) = &self.generated else {
            return;
        };
        let Some(target) = &self.active_ssh else {
            return;
        };
        let Some(_) = target.conn.upgrade().filter(|c| !c.is_closed()) else {
            self.error = Some("The active SSH connection is closed.".into());
            cx.notify();
            return;
        };

        let me = cx.entity();
        let pub_line = gen_key.public_key_line.clone();
        let fp = gen_key.fingerprint.clone();
        let label = display_text(&target.label, 80);
        let conn_weak = target.conn.clone();
        cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
            title: "Install SSH public key".into(),
            message: format!("Append public key ({fp}) to ~/.ssh/authorized_keys on \"{label}\"?"),
            confirm_label: "Install key".into(),
            danger: true,
            starts_on_confirm: true,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: std::rc::Rc::new(move |_w, cx| {
                let pub_line = pub_line.clone();
                let conn_weak = conn_weak.clone();
                let label = label.clone();
                me.update(cx, |this, cx| {
                    this.run_install(conn_weak, pub_line, label, cx);
                });
            }),
        })));
    }

    fn run_install(
        &mut self,
        conn_weak: Weak<SshConnection>,
        pub_line: String,
        label: String,
        cx: &mut Context<Self>,
    ) {
        if self.copying {
            return;
        }
        let Some(conn) = conn_weak.upgrade().filter(|c| !c.is_closed()) else {
            self.error = Some("The active SSH connection is no longer open.".into());
            cx.notify();
            return;
        };
        self.copying = true;
        self.error = None;
        cx.notify();

        let task = nekoterm_core::ssh::runtime::spawn(async move {
            keygen::copy_public_key(&conn, &pub_line).await
        });
        cx.spawn(async move |this, cx| {
            let res = match task {
                Ok(h) => match h.await {
                    Ok(r) => r,
                    Err(e) => Err(keygen::KeygenError::Crypto(format!("task failed: {e}"))),
                },
                Err(e) => Err(keygen::KeygenError::Ssh(e)),
            };
            let toast_fallback = match &res {
                Ok(CopyKeyOutcome::Added) => (
                    ToastLevel::Success,
                    format!("Public key installed on {label}."),
                ),
                Ok(CopyKeyOutcome::AlreadyPresent) => (
                    ToastLevel::Info,
                    format!("Public key is already installed on {label}."),
                ),
                Err(e) => (
                    ToastLevel::Error,
                    format!("Failed to install public key on {label}: {e}"),
                ),
            };
            let updated = this.update(cx, |this, cx| {
                this.copying = false;
                match res {
                    Ok(CopyKeyOutcome::Added) => {
                        let msg = format!("Public key installed on {label}.");
                        this.status = Some((true, msg.clone()));
                        cx.emit(AppRequest::Toast(ToastLevel::Success, msg));
                    }
                    Ok(CopyKeyOutcome::AlreadyPresent) => {
                        let msg = format!("Public key is already installed on {label}.");
                        this.status = Some((true, msg.clone()));
                        cx.emit(AppRequest::Toast(ToastLevel::Info, msg));
                    }
                    Err(e) => {
                        this.error = Some(e.to_string());
                    }
                }
                cx.notify();
            });
            if updated.is_err() {
                let _ = cx.update(|cx| {
                    crate::app::push_toast(cx, toast_fallback.0, toast_fallback.1);
                });
            }
        })
        .detach();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }
}

impl Render for KeygenDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let locale = crate::i18n::from_settings(&crate::app::settings(cx));
        for f in [
            &self.comment,
            &self.passphrase,
            &self.passphrase_confirm,
            &self.path,
        ] {
            f.update(cx, |f, _| f.set_palette(p));
        }

        let alg_segs = vec![
            segment(
                "kg-ed25519",
                "Ed25519",
                self.algorithm == KeyAlgorithm::Ed25519,
                &p,
                cx.listener(|this, _e, _w, cx| this.set_algorithm(KeyAlgorithm::Ed25519, cx)),
            ),
            segment(
                "kg-ecdsa",
                "ECDSA P-256",
                self.algorithm == KeyAlgorithm::EcdsaP256,
                &p,
                cx.listener(|this, _e, _w, cx| this.set_algorithm(KeyAlgorithm::EcdsaP256, cx)),
            ),
        ];

        let mut inner = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .pr(px(crate::ui::list::SCROLLBAR_GUTTER))
            .child(form_row(
                "Algorithm",
                None,
                segmented("kg-alg", &p, alg_segs),
                &p,
            ))
            .child(form_row("Comment", None, self.comment.clone(), &p))
            .child(form_row(
                "Passphrase",
                Some("Optional encryption for the private key".into()),
                self.passphrase.clone(),
                &p,
            ))
            .child(form_row(
                "Confirm passphrase",
                None,
                self.passphrase_confirm.clone(),
                &p,
            ))
            .child(form_row(
                "Private key path",
                Some("Created atomically with owner-only permissions (0600)".into()),
                self.path.clone(),
                &p,
            ))
            .child(checkbox(
                "kg-overwrite",
                "Overwrite existing key file if present",
                self.overwrite,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.overwrite = !this.overwrite;
                    cx.notify();
                }),
            ));

        if let Some(err) = &self.error {
            inner = inner.child(message(err.clone(), p.danger));
        }
        if let Some((ok, msg)) = &self.status {
            inner = inner.child(message(msg.clone(), if *ok { p.ok } else { p.danger }));
        }

        if let Some(gen_key) = &self.generated {
            let pub_copy = gen_key.public_key_line.clone();
            let host_live = self.active_ssh.as_ref().and_then(|t| {
                t.conn
                    .upgrade()
                    .filter(|c| !c.is_closed())
                    .map(|_| t.label.clone())
            });
            let install_label = match &host_live {
                Some(h) => format!("Install on {}...", display_text(h, 28)),
                None => "Install on active SSH host...".to_string(),
            };
            inner = inner.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(hsla(p.border))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text_dim))
                            .child(format!("Fingerprint: {}", gen_key.fingerprint)),
                    )
                    .child(
                        div()
                            .p(px(6.0))
                            .rounded(px(4.0))
                            .bg(hsla(p.bg))
                            .font_family("monospace")
                            .text_size(px(11.5))
                            .child(display_text(&gen_key.public_key_line, 240)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(8.0))
                            .child(button(
                                "kg-copy-pub",
                                "Copy Public Key",
                                ButtonKind::Secondary,
                                true,
                                &p,
                                cx.listener(move |_this, _e, _w, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        pub_copy.clone(),
                                    ));
                                    cx.emit(AppRequest::Toast(
                                        ToastLevel::Success,
                                        "Public key copied to clipboard.".into(),
                                    ));
                                }),
                            ))
                            .child(button(
                                "kg-install-host",
                                if self.copying {
                                    gpui::SharedString::from("Installing...")
                                } else {
                                    install_label.into()
                                },
                                ButtonKind::Secondary,
                                host_live.is_some() && !self.copying,
                                &p,
                                cx.listener(|this, _e, _w, cx| this.ask_install_on_host(cx)),
                            )),
                    ),
            );
        }

        let body = scroll_container("keygen-body", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .w_full()
            .child(inner);

        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(button(
                "kg-generate",
                if self.generating {
                    "Generating..."
                } else {
                    "Generate"
                },
                ButtonKind::Primary,
                !self.generating,
                &p,
                cx.listener(|this, _e, _w, cx| this.generate(cx)),
            ))
            .child(button(
                "kg-close",
                crate::i18n::t(locale, crate::i18n::Msg::BtnClose),
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
            ));

        div()
            .id("keygen-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                crate::i18n::t(locale, crate::i18n::Msg::KeygenTitle),
                560.0,
                body.into_any_element(),
                Some(footer.into_any_element()),
            ))
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use crate::ui::modal::backdrop;
    use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, point, size};

    struct Host {
        dialog: Entity<KeygenDialog>,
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

    #[gpui::test]
    fn keygen_dialog_fits_640x480_without_overflow(cx: &mut TestAppContext) {
        let (host, cx): (_, &mut VisualTestContext) = cx.add_window_view(|window, cx| {
            let dialog = cx.new(|cx| {
                let mut d = KeygenDialog::new(None, window, cx);
                d.generated = Some(GeneratedKey {
                    private_path: PathBuf::from("/tmp/id_ed25519"),
                    public_path: PathBuf::from("/tmp/id_ed25519.pub"),
                    fingerprint: "SHA256:abcdef123456".into(),
                    public_key_line: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAItest user@host".into(),
                });
                d.status = Some((true, "Generated keypair".into()));
                d
            });
            Host { dialog }
        });
        cx.simulate_resize(size(px(640.0), px(480.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        let _ = host;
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
    }

    #[gpui::test]
    fn overwrite_existing_file_or_symlink_opens_danger_confirm(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let priv_path = dir.path().join("id_ed25519");
        std::fs::write(&priv_path, b"existing-key").unwrap();

        let (dialog, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| KeygenDialog::new(None, window, cx));
        let confirms: std::rc::Rc<std::cell::RefCell<Vec<ConfirmSpec>>> = Default::default();
        let confirms_c = confirms.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| {
                if let AppRequest::Open(DialogKind::Confirm(spec)) = req {
                    confirms_c.borrow_mut().push(spec.clone());
                }
            })
            .detach();
        });

        let priv_str = priv_path.to_string_lossy().into_owned();
        dialog.update(cx, |d, cx| {
            d.path.update(cx, |f, cx| f.set_text(&priv_str, cx));
            d.overwrite = true;
            d.generate(cx);
        });
        cx.run_until_parked();

        let list = confirms.borrow();
        assert_eq!(list.len(), 1, "expected danger Confirm before overwriting");
        assert!(list[0].danger, "overwrite confirm must set danger: true");
        // Existing file must remain untouched until user confirms.
        assert_eq!(std::fs::read(&priv_path).unwrap(), b"existing-key");
    }

    #[gpui::test]
    fn copying_guard_prevents_overlapping_install_and_push_toast_works_without_dialog(
        cx: &mut TestAppContext,
    ) {
        let (dialog, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| KeygenDialog::new(None, window, cx));
        let opened = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let opened_c = opened.clone();
        cx.update(|_, app| {
            app.subscribe(&dialog, move |_d, req: &AppRequest, _cx| {
                if matches!(req, AppRequest::Open(_)) {
                    opened_c.set(opened_c.get() + 1);
                }
            })
            .detach();
        });

        dialog.update(cx, |d, cx| {
            d.copying = true;
            d.generated = Some(GeneratedKey {
                private_path: PathBuf::from("/tmp/id_ed25519"),
                public_path: PathBuf::from("/tmp/id_ed25519.pub"),
                fingerprint: "SHA256:test".into(),
                public_key_line: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAItest user@host".into(),
            });
            d.ask_install_on_host(cx);
            d.run_install(Weak::new(), "ssh-ed25519 AAAA".into(), "host".into(), cx);
            assert!(d.error.is_none(), "copying guard must return early");
        });
        cx.run_until_parked();
        assert_eq!(opened.get(), 0);

        // Verify ToastHostGlobal / push_toast works when KeygenDialog is already gone.
        let host = cx.update(|_, app| {
            let p = palette::current(app);
            let t = app.new(|_| crate::ui::toast::ToastHost::new(p));
            app.set_global(crate::app::ToastHostGlobal(t.downgrade()));
            crate::app::push_toast(app, ToastLevel::Success, "Public key installed on host.");
            t
        });
        cx.run_until_parked();
        let count = host.read_with(cx, |h, _| h.len());
        assert_eq!(count, 1);
    }
}
