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
use crate::ui::widgets::{
    Btn, checkbox, form_row, form_row_stacked, message, section_title, segment, segmented,
};
use gpui::{AppContext, Context, Div, Entity, ParentElement, Styled, Subscription, div, px};
use nekoterm_store::model::{LogKind, LogSettings};
use nekoterm_store::settings::AppSettings;
use std::path::PathBuf;

pub struct LogUi {
    pub rotate: Entity<NumberField>,
    pub keep: Entity<NumberField>,
    /// Why the Browse picker could not be used, if it could not.
    pub dir_msg: Option<String>,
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
            rotate,
            keep,
            dir_msg: None,
            dir_shared: None,
            dir_checks,
            _subs: subs,
        }
    }

    pub fn push_palette(&self, p: Palette, cx: &mut Context<SettingsDialog>) {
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
        let mut dir_col = div().vbox().gap(px(2.0)).child(
            div()
                .hbox_center()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(folder_summary(&l.directory, &default_directory())),
                )
                .child(
                    Btn::secondary("log-dir-browse", "Browse...", p)
                        .on(cx.listener(|this, _e, _w, cx| this.browse_log_dir(cx))),
                )
                .child(
                    Btn::ghost("log-dir-default", "Use default", p)
                        .enabled(!l.directory.trim().is_empty())
                        .on(cx.listener(|this, _e, _w, cx| this.set_log_dir(String::new(), cx))),
                ),
        );
        if let Some(e) = &self.log_ui.dir_msg {
            dir_col = dir_col.child(message(e.clone(), p.danger));
        }
        dir_col = dir_col.child(
            div()
                .text_size(px(T_CAPTION))
                .text_color(hsla(p.text_dim))
                .child(format!("Default: {}", default_directory().display())),
        );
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
        let pat_col = div()
            .hbox_center()
            .gap(px(8.0))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(pattern_summary(&l.pattern)),
            )
            .child(
                Btn::secondary("log-pattern-edit", "Edit...", p)
                    .on(cx.listener(|this, _e, w, cx| this.edit_log_pattern(w, cx))),
            );
        let mut c = div()
            .vbox()
            .child(section_title("Session logs", p))
            .child(self.setting_row_stacked("session_log.mode", form_row_stacked("New sessions", Some("A bookmark can override this. \"Start / stop logging this tab\" in the command palette logs one tab.".into()), segmented("log-mode", p, modes), p), p, cx))
            .child(div().text_size(px(T_CAPTION)).text_color(hsla(p.text_dim)).child("Text: what the terminal showed, without escape sequences. Raw: the bytes as received."))
            .child(div().text_size(px(T_CAPTION)).text_color(hsla(p.text_dim)).child("A change applies to sessions started after it: tabs that are open keep what they started with, and a reconnect or a restarted shell counts as a new session. \"Stop logging this tab\" is remembered for that tab."))
            .child(self.setting_row("session_log.timestamps", form_row("Time stamps", Some("Text logs.".into()), checkbox("log-ts", "Start each line with the time it arrived (UTC)", ts, true, p, cx.listener(move |this, _e, _w, cx| { let v = !this.s.session_log.timestamps; this.queue("session_log.timestamps", move |s| s.session_log.timestamps = v, cx) })), p), p, cx))
            .child(section_title("Files", p))
            .child(self.setting_row_stacked("session_log.directory", form_row_stacked("Folder", None, dir_col, p), p, cx))
            .child(self.setting_row("session_log.pattern", form_row("File name", Some("Built from the parts you choose".into()), pat_col, p), p, cx))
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

/// The one-line text for the folder row: the folder chosen, or a word for the default.
pub fn folder_summary(directory: &str, default: &std::path::Path) -> String {
    let d = directory.trim();
    if d.is_empty() {
        format!("NekoTerm's own logs folder ({})", default.display())
    } else {
        d.to_string()
    }
}

/// The parts the file name editor offers: what a button inserts.
pub fn pattern_parts() -> Vec<crate::text_edit::Part> {
    [
        ("Date", "{date}"),
        ("Time", "{time}"),
        ("Host", "{host}"),
        ("Title", "{title}"),
        ("Type", "{kind}"),
        ("_", "_"),
        ("-", "-"),
    ]
    .iter()
    .map(|(label, insert)| crate::text_edit::Part {
        label: (*label).to_string(),
        insert: (*insert).to_string(),
    })
    .collect()
}

/// `Err(why)` in plain words when `pattern` cannot be a file name.
pub fn pattern_problem(pattern: &str) -> Result<(), String> {
    if pattern.trim().is_empty() {
        return Err("Enter a file name, or pick parts below.".into());
    }
    if pattern.chars().any(char::is_control) {
        return Err("A file name cannot hold a line break or other control characters.".into());
    }
    if pattern.contains(['/', '\\']) || pattern.contains("..") {
        return Err("Use a plain file name: no slashes and no \"..\".".into());
    }
    Ok(())
}

/// A file name made from `pattern` for an imaginary SSH tab, with the extension a text log gets.
pub fn pattern_example(pattern: &str) -> String {
    let stem = crate::streams::logging::expand_pattern(
        pattern,
        "server.example",
        "build",
        "ssh",
        std::time::SystemTime::now(),
    );
    format!("Example: {stem}.log")
}

/// The one-line text for the file name row: the pattern and what it makes.
pub fn pattern_summary(pattern: &str) -> String {
    format!(
        "{}   ({})",
        pattern.trim(),
        pattern_example(pattern).replacen("Example: ", "e.g. ", 1)
    )
}

impl SettingsDialog {
    pub(super) fn set_log_dir(&mut self, dir: String, cx: &mut Context<Self>) {
        self.log_ui.dir_msg = None;
        let probe = LogSettings {
            directory: dir.clone(),
            ..Default::default()
        };
        if let Err(e) = probe.validate() {
            self.log_ui.dir_msg = Some(e);
            cx.notify();
            return;
        }
        let shown =
            crate::streams::logging::directory(&crate::streams::logging::effective(&probe, None));
        self.check_log_dir_exposure(shown, cx);
        self.queue(
            "session_log.directory",
            move |s| s.session_log.directory = dir.clone(),
            cx,
        );
        self.flush(cx);
    }

    pub(super) fn browse_log_dir(&mut self, cx: &mut Context<Self>) {
        crate::path_pick::browse_path(
            cx,
            false,
            true,
            "Choose the folder for session logs",
            |this: &mut Self, path, cx| this.set_log_dir(path.to_string_lossy().to_string(), cx),
            |this: &mut Self, why, cx| {
                this.log_ui.dir_msg = Some(why);
                cx.notify();
            },
        );
    }

    pub(super) fn edit_log_pattern(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        crate::text_edit::open_text_editor(
            crate::text_edit::TextEditSpec {
                title: "Log file name".into(),
                hint: "The name of each log file. Choose parts with the buttons, or type your own text between them.".into(),
                placeholder: "{date}_{host}".into(),
                initial: self.s.session_log.pattern.clone(),
                rows: 1,
                max_chars: 255,
                parts: pattern_parts(),
                validate: pattern_problem,
                preview: Some(pattern_example),
            },
            |this: &mut SettingsDialog, text, cx| {
                let t = text.trim().to_string();
                this.queue(
                    "session_log.pattern",
                    move |s| s.session_log.pattern = t.clone(),
                    cx,
                );
                this.flush(cx);
            },
            window,
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_row_names_the_default_when_nothing_is_chosen() {
        let d = std::path::Path::new("/data/logs");
        assert!(folder_summary("", d).contains("/data/logs"));
        assert!(folder_summary("  ", d).starts_with("NekoTerm's own"));
        assert_eq!(folder_summary(" /var/log/nt ", d), "/var/log/nt");
    }

    #[test]
    fn every_part_button_inserts_a_token_the_expander_knows() {
        let parts = pattern_parts();
        let tokens: Vec<&str> = parts
            .iter()
            .map(|p| p.insert.as_str())
            .filter(|i| i.starts_with('{'))
            .collect();
        assert_eq!(tokens, ["{date}", "{time}", "{host}", "{title}", "{kind}"]);
        for t in tokens {
            let stem = crate::streams::logging::expand_pattern(
                t,
                "h",
                "t",
                "k",
                std::time::SystemTime::UNIX_EPOCH,
            );
            assert!(!stem.contains('{'), "{t} -> {stem}");
        }
    }

    #[test]
    fn a_pattern_is_refused_in_words_before_it_is_saved() {
        assert!(pattern_problem("{date}_{host}").is_ok());
        assert!(
            pattern_problem("  ")
                .unwrap_err()
                .contains("Enter a file name")
        );
        assert!(
            pattern_problem("a/b")
                .unwrap_err()
                .contains("plain file name")
        );
        assert!(
            pattern_problem("..x")
                .unwrap_err()
                .contains("plain file name")
        );
        assert!(pattern_problem("a\nb").unwrap_err().contains("control"));
        // What the store would refuse is refused here too.
        for bad in ["a/b", "..", "a\\b", "", "x\u{7}"] {
            let store = LogSettings {
                pattern: bad.into(),
                ..Default::default()
            };
            assert!(
                store.validate().is_err() && pattern_problem(bad).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_example_and_the_row_show_the_name_a_pattern_makes() {
        let e = pattern_example("{host}-{kind}");
        assert_eq!(e, "Example: server.example-ssh.log");
        let s = pattern_summary("{host}-{kind}");
        assert!(s.starts_with("{host}-{kind}"), "{s}");
        assert!(s.contains("e.g. server.example-ssh.log"), "{s}");
    }
}
