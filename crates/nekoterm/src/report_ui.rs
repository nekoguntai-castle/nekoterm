//! The "Report a problem" dialog: shows the redacted report and a Copy button. Nothing is sent.
//! The text is made by `report` (pure); this file only gathers its inputs and draws it.
//! It reads the database's bookmark list (titles, hosts, user names, to remove them from the
//! text) and never the vault.

use crate::app::{AppRequest, with_store};
use crate::report::{self, Facts, Sections};
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_SMALL};
use crate::ui::scroll::scroll_container;
use crate::ui::widgets::{Btn, checkbox, message};
use gpui::{
    ClipboardItem, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, ScrollHandle, Styled, Window, div, px,
};
use nekoterm_store::settings::AppSettings;

/// "Adapter name (driver, version)", with a note for a software renderer.
pub fn gpu_text(g: &gpui::GpuSpecs) -> String {
    let mut s = g.device_name.trim().to_string();
    let drv = [g.driver_name.trim(), g.driver_info.trim()]
        .iter()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    if !drv.is_empty() {
        s.push_str(&format!(" ({drv})"));
    }
    if g.is_software_emulated {
        s.push_str(", software rendering");
    }
    if s.is_empty() { "unknown".into() } else { s }
}

/// The data folder, where a crash report is kept. None when it is unknown.
fn crash_dir() -> Option<std::path::PathBuf> {
    nekoterm_store::default_data_dir().ok()
}

fn facts(gpu: Option<String>) -> Facts {
    let (has_uninstaller, has_manifest) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(std::path::Path::to_path_buf))
        .map_or((false, false), |d| {
            (
                d.join("uninstall.exe").is_file(),
                d.join("install-manifest.txt").is_file(),
            )
        });
    let version = env!("CARGO_PKG_VERSION").to_string();
    Facts {
        commit: option_env!("NEKOTERM_GIT_COMMIT")
            .filter(|c| !c.is_empty())
            .map(str::to_string),
        test_hooks: crate::update::hooks_banner().map(str::to_string),
        debug_build: cfg!(debug_assertions),
        arch: std::env::consts::ARCH.to_string(),
        install: report::install_kind(cfg!(windows), has_uninstaller, has_manifest),
        os: nekoterm_core::platform::os_description(),
        gpu,
        version,
    }
}

/// One line of the preview, as drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewLine {
    pub text: String,
    /// A long line continues on the next row instead of being cut off at the edge.
    pub wrap: bool,
}

/// The lines the preview draws for `text`. Joined with newlines they are `text` without its last
/// newline, so nothing that is copied is hidden.
pub fn preview_lines(text: &str) -> Vec<PreviewLine> {
    text.lines()
        .map(|l| PreviewLine {
            text: l.to_string(),
            wrap: true,
        })
        .collect()
}

/// Everything the dialog shows and copies, without the window. The preview and Copy both read
/// [`Model::text`], so they cannot differ.
pub struct Model {
    facts: Facts,
    settings: Vec<(String, String, bool)>,
    log: Vec<String>,
    /// The crash report the last run left (its lines), empty when there is none.
    crash: Vec<String>,
    machine: report::Machine,
    seen: report::seen::Seen,
    /// `None` until the bookmark list has been read (or failed to be).
    bookmarks: Option<Result<Vec<nekoterm_store::model::BookmarkSummary>, ()>>,
    pub sections: Sections,
}

impl Model {
    pub fn new(
        facts: Facts,
        settings: Vec<(String, String, bool)>,
        log: Vec<String>,
        crash: Vec<String>,
        machine: report::Machine,
        seen: report::seen::Seen,
    ) -> Model {
        Model {
            facts,
            settings,
            log,
            crash,
            machine,
            seen,
            bookmarks: None,
            sections: Sections::default(),
        }
    }

    /// The store's answer: the bookmarks, or `None` when it could not be read.
    pub fn set_bookmarks(&mut self, b: Option<Vec<nekoterm_store::model::BookmarkSummary>>) {
        self.bookmarks = Some(b.ok_or(()));
    }

    pub fn ready(&self) -> bool {
        self.bookmarks.is_some()
    }

    /// The bookmark list could not be read: the log is left out.
    pub fn bookmarks_unreadable(&self) -> bool {
        matches!(self.bookmarks, Some(Err(())))
    }

    /// The report as shown and as copied; `None` while it is not ready.
    pub fn text(&self) -> Option<String> {
        let list = match self.bookmarks.as_ref()? {
            Ok(b) => report::BookmarkList::Read(b),
            Err(()) => report::BookmarkList::Unreadable,
        };
        Some(report::report_text(
            &self.facts,
            &self.settings,
            &self.log,
            &self.crash,
            &self.machine,
            &list,
            &self.seen,
            self.sections,
        ))
    }

    /// What Copy puts on the clipboard.
    pub fn copy_text(&self) -> Option<String> {
        self.text()
    }

    /// What the preview draws.
    pub fn shown(&self) -> Option<Vec<PreviewLine>> {
        self.text().map(|t| preview_lines(&t))
    }
}

pub struct ReportDialog {
    model: Model,
    focus: FocusHandle,
    scroll: ScrollHandle,
    copied: bool,
    /// A crash report was found when the dialog opened (the delete button shows).
    has_crash: bool,
}

impl EventEmitter<AppRequest> for ReportDialog {}

impl Focusable for ReportDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ReportDialog {
    pub fn new(gpu: Option<String>, cx: &mut Context<Self>) -> ReportDialog {
        let settings: std::sync::Arc<AppSettings> = crate::app::settings(cx);
        let machine = report::Machine {
            home: nekoterm_core::platform::home_dir().map(|h| h.display().to_string()),
            user: nekoterm_core::platform::user_name(),
            host: nekoterm_core::platform::local_hostname(),
        };
        // Shown now: not offered at the next start again (it stays here until deleted).
        let crash = crash_dir()
            .and_then(|d| {
                let lines = crate::crash_report::read_lines(&d);
                crate::crash_report::mark_seen(&d);
                lines
            })
            .unwrap_or_default();
        let has_crash = !crash.is_empty();
        let d = ReportDialog {
            model: Model::new(
                facts(gpu),
                report::settings_rows(&settings),
                crate::diag_log::recent(report::LOG_LINES),
                crash,
                machine,
                report::seen::snapshot(),
            ),
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            copied: false,
            has_crash,
        };
        with_store(
            cx,
            |svc| svc.store().list_summaries().ok(),
            |this: &mut ReportDialog, r, cx| {
                // No store at all counts as unreadable too: the saved names are unknown.
                this.model.set_bookmarks(r.flatten());
                cx.notify();
            },
        );
        d
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if let Some(t) = self.model.copy_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(t));
            self.copied = true;
            cx.notify();
        }
    }

    /// Remove the crash report file; the section goes with it.
    fn delete_crash(&mut self, cx: &mut Context<Self>) {
        if let Some(d) = crash_dir() {
            crate::crash_report::delete(&d);
        }
        self.has_crash = false;
        self.model.crash.clear();
        cx.notify();
    }

    fn toggle(&mut self, which: fn(&mut Sections) -> &mut bool, cx: &mut Context<Self>) {
        let b = which(&mut self.model.sections);
        *b = !*b;
        self.copied = false;
        cx.notify();
    }
}

impl Render for ReportDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        // The padding is on a frame around the scrolling text, not on the scrolling element: padding
        // inside a scroll area scrolls away, leaving the first and last lines against the border.
        let mut text = scroll_container("report-text", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .vbox()
            .text_size(px(T_SMALL))
            .text_color(hsla(p.text));
        match self.model.shown() {
            Some(lines) => {
                for line in lines {
                    let row = div().min_h(px(15.0));
                    text = text.child(if line.wrap {
                        row.child(line.text)
                    } else {
                        row.whitespace_nowrap().child(line.text)
                    });
                }
            }
            None => text = text.child("Preparing the report..."),
        }
        let sec = self.model.sections;
        let unreadable = self.model.bookmarks_unreadable();
        let toggles = div()
            .flex()
            .gap(px(16.0))
            .child(checkbox(
                "report-sec-system",
                "System",
                sec.system,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| this.toggle(|s| &mut s.system, cx)),
            ))
            .child(checkbox(
                "report-sec-settings",
                "Settings",
                sec.settings,
                true,
                &p,
                cx.listener(|this, _e, _w, cx| this.toggle(|s| &mut s.settings, cx)),
            ))
            .children(self.has_crash.then(|| {
                checkbox(
                    "report-sec-crash",
                    "Last crash",
                    sec.crash && !unreadable,
                    !unreadable,
                    &p,
                    cx.listener(|this, _e, _w, cx| this.toggle(|s| &mut s.crash, cx)),
                )
            }))
            .child(checkbox(
                "report-sec-log",
                "Log",
                sec.log && !unreadable,
                !unreadable,
                &p,
                cx.listener(|this, _e, _w, cx| this.toggle(|s| &mut s.log, cx)),
            ));
        let mut body = div()
            .vbox()
            .flex_1()
            .min_h_0()
            .gap(px(8.0))
            .child(div().child(
                "This is exactly what Copy puts on the clipboard. Host names, addresses, user \
                 names, bookmark titles, your profile folder and anything that looks like a \
                 secret were removed; terminal contents and session logs are never included. \
                 Nothing is sent anywhere: paste it into your report yourself.",
            ))
            .child(div().child("Include:"))
            .child(toggles);
        if unreadable {
            body = body.child(message(
                "The saved bookmarks could not be read, so their names cannot be removed from \
                 the log. The log is left out.",
                p.warn,
            ));
        }
        let body = body
            .child(
                div()
                    .vbox()
                    .flex_1()
                    .min_h_0()
                    .max_h(px(340.0))
                    .p(px(8.0))
                    .border_1()
                    .border_color(hsla(p.border))
                    .rounded(px(R_CONTROL))
                    .bg(hsla(p.input_bg))
                    .child(text),
            )
            .child(div().text_color(hsla(p.text_dim)).child(
                "Read it through before you share it: the removal is automatic and cannot know \
                 every private word.",
            ))
            .into_any_element();
        let ready = self.model.ready();
        let mut footer = dialog_footer();
        if self.has_crash {
            footer = footer.child(
                Btn::secondary("report-delete-crash", "Delete crash report", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.delete_crash(cx))),
            );
        }
        let footer = footer
            .child(
                Btn::secondary("report-close", "Close", &p)
                    .on(cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog))),
            )
            .child(
                Btn::primary(
                    "report-copy",
                    if self.copied {
                        "Copied"
                    } else {
                        "Copy to clipboard"
                    },
                    &p,
                )
                .enabled(ready)
                .on(cx.listener(|this, _e, _w, cx| this.copy(cx))),
            )
            .into_any_element();
        div()
            .id("report-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_this, ev: &KeyDownEvent, w, cx| {
                if dialog_key(ev, w, cx) == Some(ModalKey::Cancel) {
                    cx.emit(AppRequest::CloseDialog);
                    cx.stop_propagation();
                }
            }))
            .child(modal_frame(
                &p,
                window,
                "Report a problem",
                680.0,
                body,
                Some(footer),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::InstallKind;

    #[test]
    fn gpu_text_forms() {
        let g = gpui::GpuSpecs {
            is_software_emulated: true,
            device_name: "Microsoft Basic Render Driver".into(),
            driver_name: "".into(),
            driver_info: "".into(),
        };
        assert_eq!(
            gpu_text(&g),
            "Microsoft Basic Render Driver, software rendering"
        );
        let g = gpui::GpuSpecs {
            is_software_emulated: false,
            device_name: "Adreno X1-85".into(),
            driver_name: "Qualcomm".into(),
            driver_info: "31.0.1".into(),
        };
        assert_eq!(gpu_text(&g), "Adreno X1-85 (Qualcomm, 31.0.1)");
        assert_eq!(gpu_text(&gpui::GpuSpecs::default()), "unknown");
    }

    #[test]
    fn facts_are_filled_from_the_build() {
        let f = facts(None);
        assert_eq!(f.version, env!("CARGO_PKG_VERSION"));
        assert!(!f.arch.is_empty());
        assert!(!f.os.is_empty());
        if !cfg!(windows) {
            assert_eq!(f.install, InstallKind::NotApplicable);
        }
    }

    fn model(log: Vec<String>) -> Model {
        Model::new(
            facts(None),
            report::settings_rows(&AppSettings::default()),
            log,
            Vec::new(),
            report::Machine {
                home: Some(r"C:\Users\alice".into()),
                user: "alice".into(),
                host: "ALICE-PC".into(),
            },
            report::seen::Seen::default(),
        )
    }

    #[test]
    fn every_copied_character_is_visible_in_the_preview() {
        // A long line is wrapped, not cut: the preview draws every line with wrapping on, and
        // the drawn lines are the copied text.
        let long = format!("nekoterm: {}", "word ".repeat(80));
        let mut m = model(vec![long.clone(), "short".into()]);
        m.set_bookmarks(Some(vec![]));
        let shown = m.shown().unwrap();
        assert!(
            shown.iter().all(|l| l.wrap),
            "a line is drawn without wrapping"
        );
        assert!(shown.iter().any(|l| l.text.len() > 300));
        let mut joined = shown
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        joined.push('\n');
        assert_eq!(Some(joined), m.copy_text());
    }

    #[test]
    fn a_crash_report_is_shown_and_copied_and_follows_its_toggle() {
        let mut m = model(vec![]);
        m.crash = vec!["NekoTerm crash report".into(), "Message: boom".into()];
        m.set_bookmarks(Some(vec![]));
        let t = m.copy_text().unwrap();
        assert!(t.contains("== Last crash") && t.contains("Message: boom"));
        let shown: Vec<_> = m.shown().unwrap().into_iter().map(|l| l.text).collect();
        assert_eq!(shown.join("\n") + "\n", t);
        m.sections.crash = false;
        assert!(!m.copy_text().unwrap().contains("Message: boom"));
    }

    #[test]
    fn preview_follows_the_toggles_like_copy() {
        let mut m = model(vec!["nekoterm: a log line".into()]);
        assert!(m.text().is_none() && !m.ready());
        m.set_bookmarks(Some(vec![]));
        for (sys, set, log) in [
            (true, true, true),
            (false, true, true),
            (true, false, false),
            (false, false, true),
        ] {
            m.sections = Sections {
                system: sys,
                settings: set,
                log,
                crash: true,
            };
            let t = m.text().unwrap();
            assert_eq!(t.contains("Version:"), sys);
            assert_eq!(t.contains("== Settings"), set);
            assert_eq!(t.contains("a log line"), log);
            let shown: Vec<_> = m.shown().unwrap().into_iter().map(|l| l.text).collect();
            assert_eq!(shown.join("\n") + "\n", m.copy_text().unwrap());
        }
    }

    #[test]
    fn unreadable_bookmarks_drop_the_log_from_view_and_copy() {
        let mut m = model(vec!["nekoterm: ssh to payroll-db failed".into()]);
        m.set_bookmarks(None);
        assert!(m.ready() && m.bookmarks_unreadable());
        let t = m.copy_text().unwrap();
        assert!(!t.contains("payroll-db") && !t.contains("== NekoTerm log"));
        let shown: Vec<_> = m.shown().unwrap().into_iter().map(|l| l.text).collect();
        assert!(!shown.join("\n").contains("payroll-db"));
    }
}
