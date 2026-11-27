//! The "Logging" section of Settings: where session logs go and how they are written. A child of
//! the settings dialog so it uses its `queue` (debounced writes) and palette plumbing.
//!
//! Logs are machine-local settings (never exported or imported). Typed-input logging is off by default
//! and the section says why in plain words.

use super::SettingsDialog;
use crate::streams::logging::default_directory;
use crate::ui::number::{NumberEvent, NumberField};
use crate::ui::palette::{Palette, hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{
    ButtonKind, button, checkbox, form_row, message, section_title, segment, segmented,
};
use gpui::{
    AnyElement, AppContext, Context, Div, Entity, ParentElement, Styled, Subscription, div, px,
};
use nekoterm_store::model::{LogKind, LogSettings};
use nekoterm_store::settings::AppSettings;

pub struct LogUi {
    pub directory: Entity<TextField>,
    pub pattern: Entity<TextField>,
    pub rotate: Entity<NumberField>,
    pub keep: Entity<NumberField>,
    pub dir_err: Option<String>,
    pub pattern_err: Option<String>,
    pub _subs: Vec<Subscription>,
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
                f64::from(l.keep),
                0.0,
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
        LogUi {
            directory,
            pattern,
            rotate,
            keep,
            dir_err: None,
            pattern_err: None,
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
    pub(super) fn render_logging(&mut self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let l = self.s.session_log.clone();
        let mode = |id: &'static str,
                    label: &'static str,
                    v: LogKind,
                    cx: &mut Context<Self>|
         -> AnyElement {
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
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(self.log_ui.directory.clone());
        dir_col = dir_col.child(
            div()
                .text_size(px(11.0))
                .text_color(hsla(p.text_dim))
                .child(format!("Default: {}", default_directory().display())),
        );
        if let Some(e) = &self.log_ui.dir_err {
            dir_col = dir_col.child(message(e.clone(), p.danger));
        }
        let mut pat_col = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(self.log_ui.pattern.clone());
        if let Some(e) = &self.log_ui.pattern_err {
            pat_col = pat_col.child(message(e.clone(), p.danger));
        }
        let mut c = div()
            .flex()
            .flex_col()
            .child(section_title("Session logs", p))
            .child(form_row("New sessions", Some("A bookmark can override this. \"Start / stop logging this tab\" in the command palette logs one tab.".into()), segmented("log-mode", p, modes), p))
            .child(div().text_size(px(11.0)).text_color(hsla(p.text_dim)).child("Text: what the terminal showed, without escape sequences. Raw: the bytes as received."))
            .child(form_row("Time stamps", Some("Text logs.".into()), checkbox("log-ts", "Start each line with the time it arrived (UTC)", ts, true, p, cx.listener(move |this, _e, _w, cx| this.queue("session_log.timestamps", move |s| s.session_log.timestamps = !ts, cx))), p))
            .child(section_title("Files", p))
            .child(form_row("Folder", None, dir_col, p))
            .child(form_row("File name", Some("{date} {time} {host} {title} {kind}".into()), pat_col, p))
            .child(form_row("Rotate at (MiB)", Some("0 = never".into()), self.log_ui.rotate.clone(), p))
            .child(form_row("Rotated files kept", None, self.log_ui.keep.clone(), p))
            .child(div().flex().py(px(4.0)).child(button("log-open", "Open the log folder", ButtonKind::Secondary, true, p, cx.listener(|this, _e, _w, cx| this.open_log_dir(cx)))))
            .child(section_title("Typed input", p))
            .child(form_row("Log what I type", None, checkbox("log-input", "Also write my keystrokes to the log", inp, true, p, cx.listener(move |this, _e, _w, cx| this.queue("session_log.log_input", move |s| s.session_log.log_input = !inp, cx))), p));
        if inp {
            c = c.child(message("Warning: passwords you type at prompts that do not echo are typed input too. With this on they are written to the log file in plain text.", p.danger));
        } else {
            c = c.child(div().text_size(px(11.0)).text_color(hsla(p.text_dim)).child("Off. Turn it on only when you need to record commands; it also records passwords typed at prompts."));
        }
        c.child(div().text_size(px(11.0)).text_color(hsla(p.text_dim)).child("Log files are private to your account. Logs are never exported with bookmarks."))
    }

    fn open_log_dir(&mut self, cx: &mut Context<Self>) {
        let l = self.s.session_log.clone();
        let eff = crate::streams::logging::effective(&l, None);
        let dir = crate::streams::logging::directory(&eff);
        if let Err(e) = crate::streams::logging::open_folder(&dir) {
            self.toast(
                crate::ui::toast::ToastLevel::Error,
                format!("Could not open {}: {e}", dir.display()),
                cx,
            );
        }
    }
}
