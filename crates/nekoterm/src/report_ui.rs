//! The "Report a problem" dialog: shows the redacted report and a Copy button. Nothing is sent.
//! The text is made by `report` (pure); this file only gathers its inputs and draws it.
//! It reads the database's bookmark list (titles, hosts, user names, to remove them from the
//! text) and never the vault.

use crate::app::{AppRequest, with_store};
use crate::report::{self, Facts};
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::widgets::{ButtonKind, button};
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

pub struct ReportDialog {
    facts: Facts,
    settings: Vec<(String, String, bool)>,
    log: Vec<String>,
    /// The redacted report; `None` until the bookmark list has been read.
    text: Option<String>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    copied: bool,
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
        let d = ReportDialog {
            facts: facts(gpu),
            settings: report::settings_rows(&settings),
            log: crate::diag_log::recent(report::LOG_LINES),
            text: None,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            copied: false,
        };
        with_store(
            cx,
            |svc| svc.store().list_summaries().ok(),
            |this: &mut ReportDialog, r, cx| {
                let bookmarks = r.flatten().unwrap_or_default();
                this.finish(&bookmarks, cx);
            },
        );
        d
    }

    fn finish(
        &mut self,
        bookmarks: &[nekoterm_store::model::BookmarkSummary],
        cx: &mut Context<Self>,
    ) {
        let ctx = report::redaction_context(
            nekoterm_core::platform::home_dir().map(|h| h.display().to_string()),
            nekoterm_core::platform::user_name(),
            nekoterm_core::platform::local_hostname(),
            bookmarks,
        );
        let red = report::redact::Redactor::new(ctx);
        self.text = Some(report::render(&self.facts, &self.settings, &self.log, &red));
        cx.notify();
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if let Some(t) = &self.text {
            cx.write_to_clipboard(ClipboardItem::new_string(t.clone()));
            self.copied = true;
            cx.notify();
        }
    }
}

impl Render for ReportDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let mut text = scroll_container("report-text", &self.scroll, &p)
            .flex_1()
            .min_h_0()
            .max_h(px(380.0))
            .flex()
            .flex_col()
            .p(px(8.0))
            .border_1()
            .border_color(hsla(p.border))
            .rounded(px(4.0))
            .bg(hsla(p.input_bg))
            .text_size(px(12.0))
            .text_color(hsla(p.text));
        match &self.text {
            Some(t) => {
                for line in t.lines() {
                    text = text.child(
                        div()
                            .min_h(px(15.0))
                            .whitespace_nowrap()
                            .child(line.to_string()),
                    );
                }
            }
            None => text = text.child("Preparing the report..."),
        }
        let body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(8.0))
            .child(div().child(
                "This is exactly what Copy puts on the clipboard. Host names, addresses, user \
                 names, bookmark titles, your profile folder and anything that looks like a \
                 secret were removed; terminal contents and session logs are never included. \
                 Nothing is sent anywhere: paste it into your report yourself.",
            ))
            .child(text)
            .child(div().text_color(hsla(p.text_dim)).child(
                "Read it through before you share it: the removal is automatic and cannot know \
                 every private word.",
            ))
            .into_any_element();
        let ready = self.text.is_some();
        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(button(
                "report-close",
                "Close",
                ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|_this, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
            ))
            .child(button(
                "report-copy",
                if self.copied {
                    "Copied"
                } else {
                    "Copy to clipboard"
                },
                ButtonKind::Primary,
                ready,
                &p,
                cx.listener(|this, _e, _w, cx| this.copy(cx)),
            ))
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
}
