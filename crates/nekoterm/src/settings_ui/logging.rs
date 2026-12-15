//! The "Logging" section of Settings: where session logs go and how they are written. A child of
//! the settings dialog so it uses its `queue` (debounced writes) and palette plumbing.
//!
//! Logs are machine-local settings (never exported or imported). Typed-input logging is off by default
//! and the section says why in plain words.

use super::SettingsDialog;
use crate::streams::logging::default_directory;
use crate::ui::flex::LayoutExt;
use crate::ui::number::{NumberEvent, NumberField};
use crate::ui::palette::{Palette, hsla};
use crate::ui::scale::T_CAPTION;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{
    Btn, checkbox, form_row, form_row_stacked, message, section_title, segment, segmented,
};
use gpui::{AppContext, Context, Div, Entity, ParentElement, Styled, Subscription, div, px};
use nekoterm_store::model::{LogKind, LogSettings};
use nekoterm_store::settings::AppSettings;
use std::path::PathBuf;

pub struct LogUi {
    pub directory: Entity<TextField>,
    pub pattern: Entity<TextField>,
    pub rotate: Entity<NumberField>,
    pub keep: Entity<NumberField>,
    pub dir_err: Option<String>,
    pub pattern_err: Option<String>,
    /// The folder logs go to and whether other accounts can read it (checked off the UI thread).
    pub dir_shared: Option<(PathBuf, bool)>,
    /// Numbers permission checks so a slow older check cannot overwrite a newer directory's result.
    pub dir_checks: crate::bg_image::Latest,
    pub _subs: Vec<Subscription>,
}

/// Look at the log folder's permissions in the background and remember the answer when `token` is
/// still current.
fn spawn_dir_exposure_check(dir: PathBuf, token: u64, cx: &mut Context<SettingsDialog>) {
    let rx = crate::streams::logging::dir_is_shared(dir.clone());
    cx.spawn(async move |this, cx| {
        if let Ok(shared) = rx.await {
            let _ = this.update(cx, |this, cx| {
                if !this.log_ui.dir_checks.is_current(token) {
                    return;
                }
                this.log_ui.dir_shared = Some((dir, shared));
                cx.notify();
            });
        }
    })
    .detach();
}

impl LogUi {
    pub fn new(s: &AppSettings, cx: &mut Context<SettingsDialog>) -> LogUi {
        let l = &s.session_log;
        let directory = cx.new(|cx| {
            TextField::new("settings-log-dir", cx)
                .placeholder("empty = NekoTerm's own logs folder")
                .with_text(&l.directory)
        });
        let pattern = cx.new(|cx| {
            TextField::new("settings-log-pattern", cx)
                .placeholder("{date}_{host}")
                .with_text(&l.pattern)
        });
        let rotate = cx.new(|cx| {
            NumberField::new(
                "settings-log-rotate",
                f64::from(l.rotate_mib),
                0.0,
                100_000.0,
                1.0,
                true,
                cx,
            )
        });
        let keep = cx.new(|cx| {
            NumberField::new(
                "settings-log-keep",
                f64::from(l.keep.max(1)),
                1.0,
                1000.0,
                1.0,
                true,
                cx,
            )
        });
        let mut subs = Vec::new();
        subs.push(cx.subscribe(
            &directory,
            |this: &mut SettingsDialog, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    let t = f.read(cx).text().trim().to_string();
                    let probe = LogSettings {
                        directory: t.clone(),
                        ..Default::default()
                    };
                    this.log_ui.dir_err = probe.validate().err();
                    if this.log_ui.dir_err.is_none() {
                        let dir = crate::streams::logging::directory(
                            &crate::streams::logging::effective(&probe, None),
                        );
                        this.check_log_dir_exposure(dir, cx);
                        this.queue(
                            "session_log.directory",
                            move |s| s.session_log.directory = t.clone(),
                            cx,
                        );
                    }
                    cx.notify();
                }
                FieldEvent::Submit => this.flush(cx),
                FieldEvent::Cancel => this.close(cx),
            },
        ));
        subs.push(cx.subscribe(
            &pattern,
            |this: &mut SettingsDialog, f, ev: &FieldEvent, cx| match ev {
                FieldEvent::Changed => {
                    let t = f.read(cx).text().trim().to_string();
                    let probe = LogSettings {
                        pattern: t.clone(),
                        ..Default::default()
                    };
                    this.log_ui.pattern_err = probe.validate().err();
                    if this.log_ui.pattern_err.is_none() {
                        this.queue(
                            "session_log.pattern",
                            move |s| s.session_log.pattern = t.clone(),
                            cx,
                        );
                    }
                    cx.notify();
                }
                FieldEvent::Submit => this.flush(cx),
                FieldEvent::Cancel => this.close(cx),
            },
        ));
        subs.push(cx.subscribe(
            &rotate,
            |this: &mut SettingsDialog, n, ev: &NumberEvent, cx| match ev {
                NumberEvent::Changed => {
                    if let Some(v) = n.read(cx).value(cx) {
                        this.queue(
                            "session_log.rotate_mib",
                            move |s| s.session_log.rotate_mib = v as u32,
                            cx,
                        );
                    }
                }
                NumberEvent::Submit => this.flush(cx),
                NumberEvent::Cancel => this.close(cx),
            },
        ));
        subs.push(cx.subscribe(
            &keep,
            |this: &mut SettingsDialog, n, ev: &NumberEvent, cx| match ev {
                NumberEvent::Changed => {
                    if let Some(v) = n.read(cx).value(cx) {
                        this.queue(
                            "session_log.keep",
                            move |s| s.session_log.keep = v as u32,
                            cx,
                        );
                    }
                }
                NumberEvent::Submit => this.flush(cx),
                NumberEvent::Cancel => this.close(cx),
            },
        ));
        let mut dir_checks = crate::bg_image::Latest::default();
        let initial_token = dir_checks.next();
        spawn_dir_exposure_check(
            crate::streams::logging::directory(&crate::streams::logging::effective(l, None)),
            initial_token,
            cx,
        );
        LogUi {
            directory,
            pattern,
            rotate,
            keep,
            dir_err: None,
            pattern_err: None,
            dir_shared: None,
            dir_checks,
            _subs: subs,
        }
    }

    pub fn push_palette(&self, p: Palette, cx: &mut Context<SettingsDialog>) {
        for f in [&self.directory, &self.pattern] {
            f.update(cx, |f, _| f.set_palette(p));
        }
        for n in [&self.rotate, &self.keep] {
            n.update(cx, |n, cx| n.set_palette(p, cx));
        }
    }
}

impl SettingsDialog {
    pub(super) fn check_log_dir_exposure(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        let token = self.log_ui.dir_checks.next();
        spawn_dir_exposure_check(dir, token, cx);
    }

    pub(super) fn recheck_log_dir_exposure(&mut self, cx: &mut Context<Self>) {
        let dir = crate::streams::logging::directory(&crate::streams::logging::effective(
            &self.s.session_log,
            None,
        ));
        self.check_log_dir_exposure(dir, cx);
    }

    pub(super) fn render_logging(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let l = self.s.session_log.clone();
        let mode = |id: &'static str,
                    label: &'static str,
                    v: LogKind,
                    cx: &mut Context<Self>|
         -> crate::ui::widgets::Seg {
            segment(
                id,
                label,
                l.mode == v,
                p,
                cx.listener(move |this, _e, _w, cx| {
                    this.queue("session_log.mode", move |s| s.session_log.mode = v, cx)
                }),
            )
        };
        let modes = vec![
            mode("log-off", "Off", LogKind::Off, cx),
            mode("log-text", "Text", LogKind::Text, cx),
            mode("log-raw", "Raw", LogKind::Raw, cx),
        ];
        let (ts, inp) = (l.timestamps, l.log_input);
        let mut dir_col = div()
            .vbox()
            .gap(px(2.0))
            .child(self.log_ui.directory.clone());
        dir_col = dir_col.child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(format!("Default: {}", default_directory().display())),
        );
        if let Some(e) = &self.log_ui.dir_err {
            dir_col = dir_col.child(message(e.clone(), p.danger));
        }
        let current =
            crate::streams::logging::directory(&crate::streams::logging::effective(&l, None));
        if let Some((d, true)) = &self.log_ui.dir_shared
            && *d == current
        {
            dir_col = dir_col.child(message(
                "Other accounts on this computer can read this folder. NekoTerm does not change the permissions of a folder it did not create; the log files themselves are private to you, but their names can be seen. Pick a private folder if that matters.",
                p.danger,
            ));
        }
        let mut pat_col = div().vbox().gap(px(2.0)).child(self.log_ui.pattern.clone());
        if let Some(e) = &self.log_ui.pattern_err {
            pat_col = pat_col.child(message(e.clone(), p.danger));
        }
        let mut c = div()
            .vbox()
            .child(section_title("Session logs", p))
            .child(self.setting_row_stacked("session_log.mode", form_row_stacked("New sessions", Some("A bookmark can override this. \"Start / stop logging this tab\" in the command palette logs one tab.".into()), segmented("log-mode", p, modes), p), p, cx))
            .child(div().text_size(px(T_CAPTION)).text_color(hsla(p.text_dim)).child("Text: what the terminal showed, without escape sequences. Raw: the bytes as received."))
            .child(div().text_size(px(T_CAPTION)).text_color(hsla(p.text_dim)).child("A change applies to sessions started after it: tabs that are open keep what they started with, and a reconnect or a restarted shell counts as a new session. \"Stop logging this tab\" is remembered for that tab."))
            .child(self.setting_row("session_log.timestamps", form_row("Time stamps", Some("Text logs.".into()), checkbox("log-ts", "Start each line with the time it arrived (UTC)", ts, true, p, cx.listener(move |this, _e, _w, cx| { let v = !this.s.session_log.timestamps; this.queue("session_log.timestamps", move |s| s.session_log.timestamps = v, cx) })), p), p, cx))
            .child(section_title("Files", p))
            .child(self.setting_row("session_log.directory", form_row("Folder", None, dir_col, p), p, cx))
            .child(self.setting_row("session_log.pattern", form_row("File name", Some("{date} {time} {host} {title} {kind}".into()), pat_col, p), p, cx))
            .child(self.setting_row("session_log.rotate_mib", form_row("Rotate at (MiB)", Some("0 = never".into()), self.log_ui.rotate.clone(), p), p, cx))
            .child(self.setting_row("session_log.keep", form_row("Rotated files kept", Some("At least 1".into()), self.log_ui.keep.clone(), p), p, cx))
            .child(div().text_size(px(T_CAPTION)).text_color(hsla(p.text_dim)).child("Every session writes its own file. When the name is already taken (two tabs to the same host, or an earlier log), a short unique part is added: name-3fa09c.log. Rotation is per session: a full file becomes name.log.1, the older ones shift up."))
            .child(div().flex().py(px(4.0)).child(Btn::secondary("log-open", "Open the log folder", p).on(cx.listener(|this, _e, _w, cx| this.open_log_dir(cx)))))
            .child(section_title("Typed input", p))
            .child(self.setting_row("session_log.log_input", form_row("Log what I type", None, checkbox("log-input", "Also write my keystrokes to the log", inp, true, p, cx.listener(move |this, _e, _w, cx| { let v = !this.s.session_log.log_input; this.queue("session_log.log_input", move |s| s.session_log.log_input = v, cx) })), p), p, cx));
        if inp {
            c = c.child(message("Warning: what you type is written to the log file in plain text. It is skipped while the terminal hides it. Protected: a local shell on Linux and macOS while it hides typing itself (sudo, read -s), NekoTerm's own password prompts, and telnet logins NekoTerm automates. Everywhere else protection is by the wording of the prompt only (the word password, passphrase or passcode on the prompt line) and can miss: that includes inside programs that take over the terminal (ssh to another host, tmux, screen), telnet, serial, and a local shell on Windows. Not protected: a password typed before its prompt appears, a prompt worded differently, and secrets typed into a program that shows them.", p.danger));
        } else {
            c = c.child(div().text_size(px(T_CAPTION)).text_color(hsla(p.text_dim)).child("Off. When on, what you type is written to the log, except while the terminal hides it (password prompts); see the warning that appears."));
        }
        c.child(div().text_size(px(T_CAPTION)).text_color(hsla(p.text_dim)).child("Log files are private to your account. A folder NekoTerm creates is private too; a folder that already exists is left as it is. Logs are never exported with bookmarks, and an imported bookmark cannot turn on typed-input logging."))
    }

    fn open_log_dir(&mut self, cx: &mut Context<Self>) {
        let l = self.s.session_log.clone();
        let eff = crate::streams::logging::effective(&l, None);
        let dir = crate::streams::logging::directory(&eff);
        // Off the UI thread: looking at a folder on a network share can hang.
        let done = crate::streams::logging::open_folder(dir.clone());
        cx.spawn(async move |this, cx| {
            let msg = match done.await {
                Ok(Ok(())) => return,
                Ok(Err(e)) => format!("Could not open {}: {e}", dir.display()),
                Err(_) => format!("Could not open {}", dir.display()),
            };
            let _ = this.update(cx, |this, cx| {
                this.toast(crate::ui::toast::ToastLevel::Error, msg, cx)
            });
        })
        .detach();
    }
}
