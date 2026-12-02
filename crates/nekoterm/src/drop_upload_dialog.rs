//! Confirmation dialog before uploading dropped local file(s) to an SSH host.
//!
//! # Security invariant
//! A remote shell's OSC 7 / 9;9 working directory report is untrusted server text and must never
//! silently decide where NekoTerm uploads files. This modal always shows the target host, file
//! summary, and editable remote folder (labelling where the suggestion came from) and requires an
//! explicit Upload or Paste choice.

use crate::app::AppRequest;
use crate::drop_escape::{DropDirSource, DropTargetDir, validate_upload_target_dir};
use crate::ui::display::title_text;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{ButtonKind, button, message_slot};
use gpui::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, Styled, Subscription, Window, div, px,
};
use std::rc::Rc;

/// Callback invoked when the user confirms Upload (`None` = remote SFTP home folder).
pub type DropUploadThen = Rc<dyn Fn(Option<String>, &mut Window, &mut gpui::App)>;
/// Callback invoked when the user chooses to paste the POSIX-escaped local path(s) instead.
pub type DropPasteThen = Rc<dyn Fn(&mut Window, &mut gpui::App)>;

/// Everything the SSH drop-upload confirmation dialog needs.
#[derive(Clone)]
pub struct DropUploadSpec {
    pub host_label: String,
    /// Pre-sanitized summary of dropped item(s) (`drop_escape::drop_summary_label`).
    pub summary: String,
    /// Number of dropped items that are local directories.
    pub folder_count: usize,
    /// Pre-filled remote folder suggestion and where it came from.
    pub initial_dir: DropTargetDir,
    pub on_upload: DropUploadThen,
    pub on_paste: DropPasteThen,
}

/// Pure dialog title (`"Upload to <host>?"`), with untrusted host text sanitized.
pub fn dialog_title(host_label: &str) -> String {
    let host = title_text(host_label, "remote host");
    format!("Upload to {host}?")
}

/// Pure hint explaining where the Remote folder came from, plus whether it should be highlighted
/// as an untrusted warning. Once the user edits the field, the warning updates to reflect a
/// user-entered path.
pub fn source_hint(source: DropDirSource, edited: bool) -> (&'static str, bool) {
    if edited {
        return (
            "User-entered path (leave empty or '~' to use SFTP home).",
            false,
        );
    }
    match source {
        DropDirSource::ReportedCwd => (
            "Reported by remote shell (untrusted \u{2014} verify before uploading).",
            true,
        ),
        DropDirSource::FilesPaneCwd => ("Open Files pane folder.", false),
        DropDirSource::RemoteHome => (
            "Remote home folder (leave empty or '~' to use SFTP home).",
            false,
        ),
    }
}

/// Pure file summary line, noting folders when any are included.
pub fn files_summary_line(summary: &str, folder_count: usize) -> String {
    if folder_count == 0 {
        summary.to_string()
    } else if folder_count == 1 {
        format!("{summary} (includes 1 folder)")
    } else {
        format!("{summary} (includes {folder_count} folders)")
    }
}

/// Outcome of attempting to submit or cancel [`DropUploadState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DropUploadAction {
    Upload(Option<String>),
    Paste,
}

/// Pure validation & submission state for [`DropUploadDialog`], unit-tested without a window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropUploadState {
    pub dir_input: String,
    pub edited: bool,
    pub error: Option<&'static str>,
    pub answered: bool,
}

impl DropUploadState {
    pub fn new(initial: &DropTargetDir) -> Self {
        Self {
            dir_input: initial.path.clone(),
            edited: false,
            error: None,
            answered: false,
        }
    }

    pub fn set_input(&mut self, text: impl Into<String>) {
        let next = text.into();
        if next != self.dir_input {
            self.edited = true;
            self.dir_input = next;
        }
        self.error = None;
    }

    pub fn try_upload(&mut self) -> Option<DropUploadAction> {
        if self.answered {
            return None;
        }
        match validate_upload_target_dir(&self.dir_input) {
            Ok(dir) => {
                self.error = None;
                self.answered = true;
                Some(DropUploadAction::Upload(dir))
            }
            Err(msg) => {
                self.error = Some(msg);
                None
            }
        }
    }

    pub fn try_paste(&mut self) -> Option<DropUploadAction> {
        if self.answered {
            return None;
        }
        self.answered = true;
        Some(DropUploadAction::Paste)
    }
}

pub struct DropUploadDialog {
    spec: DropUploadSpec,
    state: DropUploadState,
    field: Entity<TextField>,
    focus: FocusHandle,
    cancel_focus: FocusHandle,
    paste_focus: FocusHandle,
    upload_focus: FocusHandle,
    _sub: Subscription,
}

impl EventEmitter<AppRequest> for DropUploadDialog {}

impl Focusable for DropUploadDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DropUploadDialog {
    pub fn new(spec: DropUploadSpec, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = DropUploadState::new(&spec.initial_dir);
        let initial = state.dir_input.clone();
        let field = cx.new(|cx| {
            TextField::new("drop-upload-dir", cx)
                .with_text(&initial)
                .placeholder("~ (remote home folder)")
        });
        let sub = cx.subscribe_in(
            &field,
            window,
            |this, f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Submit => this.submit_upload(window, cx),
                FieldEvent::Cancel => cx.emit(AppRequest::CloseDialog),
                FieldEvent::Changed => {
                    let text = f.read(cx).text().to_string();
                    this.state.set_input(text);
                    f.update(cx, |f, cx| f.set_invalid(false, cx));
                    cx.notify();
                }
            },
        );
        field.update(cx, |f, cx| {
            f.select_all(cx);
            f.focus(window);
        });
        Self {
            spec,
            state,
            field,
            focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle().tab_stop(true),
            paste_focus: cx.focus_handle().tab_stop(true),
            upload_focus: cx.focus_handle().tab_stop(true),
            _sub: sub,
        }
    }

    fn submit_upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.field.read(cx).text().to_string();
        self.state.set_input(text);
        match self.state.try_upload() {
            Some(DropUploadAction::Upload(dir)) => {
                self.field.update(cx, |f, cx| f.set_invalid(false, cx));
                let then = self.spec.on_upload.clone();
                cx.emit(AppRequest::CloseDialog);
                window.defer(cx, move |window, cx| then(dir, window, cx));
            }
            Some(DropUploadAction::Paste) | None => {
                let invalid = self.state.error.is_some();
                self.field.update(cx, |f, cx| f.set_invalid(invalid, cx));
                cx.notify();
            }
        }
    }

    fn submit_paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.try_paste().is_some() {
            let then = self.spec.on_paste.clone();
            cx.emit(AppRequest::CloseDialog);
            window.defer(cx, move |window, cx| then(window, cx));
        }
    }
}

impl Render for DropUploadDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.field.update(cx, |f, _| f.set_palette(p));
        let (hint_text, is_warning) = source_hint(self.spec.initial_dir.source, self.state.edited);
        let hint_color = if is_warning { p.warn } else { p.text_dim };
        let summary_line = files_summary_line(&self.spec.summary, self.spec.folder_count);

        let body = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .child("Files to upload"),
                    )
                    .child(div().text_color(hsla(p.text)).child(summary_line)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(hsla(p.text))
                            .child("Remote folder"),
                    )
                    .child(self.field.clone())
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(hsla(hint_color))
                            .child(hint_text),
                    ),
            )
            .child(message_slot(
                self.state.error.map(|e| (e.into(), p.danger)),
                1,
            ));

        let footer = div()
            .flex()
            .gap(px(8.0))
            .child(
                button(
                    "drop-upload-cancel",
                    "Cancel",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
                )
                .track_focus(&self.cancel_focus),
            )
            .child(
                button(
                    "drop-upload-paste",
                    "Paste path(s)",
                    ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(|this, _e, window, cx| this.submit_paste(window, cx)),
                )
                .track_focus(&self.paste_focus),
            )
            .child(
                button(
                    "drop-upload-confirm",
                    "Upload",
                    ButtonKind::Primary,
                    true,
                    &p,
                    cx.listener(|this, _e, window, cx| this.submit_upload(window, cx)),
                )
                .track_focus(&self.upload_focus),
            )
            .into_any_element();

        div()
            .id("drop-upload-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|_this, ev: &KeyDownEvent, window, cx| {
                if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
                    cx.emit(AppRequest::CloseDialog);
                    cx.stop_propagation();
                }
            }))
            .child(modal_frame(
                &p,
                window,
                dialog_title(&self.spec.host_label),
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
    fn title_sanitizes_host_label() {
        assert_eq!(dialog_title("web-01"), "Upload to web-01?");
        let clean = dialog_title("srv\u{202E}\x1b[31m\nprod");
        assert!(!clean.contains('\u{202E}'));
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\n'));
        assert_eq!(dialog_title("   "), "Upload to remote host?");
    }

    #[test]
    fn source_hint_marks_reported_cwd_as_untrusted_warning_until_edited() {
        let (msg, warn) = source_hint(DropDirSource::ReportedCwd, false);
        assert!(warn);
        assert!(msg.to_lowercase().contains("untrusted"));

        let (edited_msg, edited_warn) = source_hint(DropDirSource::ReportedCwd, true);
        assert!(!edited_warn);
        assert!(!edited_msg.to_lowercase().contains("untrusted"));

        let (_, warn_files) = source_hint(DropDirSource::FilesPaneCwd, false);
        assert!(!warn_files);

        let (_, warn_home) = source_hint(DropDirSource::RemoteHome, false);
        assert!(!warn_home);
    }

    #[test]
    fn summary_line_notes_folders() {
        assert_eq!(files_summary_line("a.txt", 0), "a.txt");
        assert_eq!(files_summary_line("logs", 1), "logs (includes 1 folder)");
        assert_eq!(
            files_summary_line("3 items (logs, ...)", 2),
            "3 items (logs, ...) (includes 2 folders)"
        );
    }

    #[test]
    fn state_validates_edits_and_prevents_double_submit() {
        let initial = DropTargetDir {
            path: "/var/tmp".into(),
            source: DropDirSource::ReportedCwd,
        };
        let mut st = DropUploadState::new(&initial);
        assert!(!st.edited);

        // Setting the exact same value does not mark the field edited.
        st.set_input("/var/tmp");
        assert!(!st.edited);

        // Relative path is rejected with inline error and stays open for correction.
        st.set_input("relative/dir");
        assert!(st.edited);
        assert_eq!(st.try_upload(), None);
        assert!(st.error.is_some());
        assert!(!st.answered);

        // Editing clears the error; valid path submits once and blocks subsequent submits.
        st.set_input("/opt/app/");
        assert!(st.error.is_none());
        assert_eq!(
            st.try_upload(),
            Some(DropUploadAction::Upload(Some("/opt/app".into())))
        );
        assert!(st.answered);
        assert_eq!(st.try_upload(), None);
        assert_eq!(st.try_paste(), None);
    }

    #[test]
    fn state_allows_empty_or_tilde_for_remote_home_and_paste_blocks_upload() {
        let initial = DropTargetDir {
            path: String::new(),
            source: DropDirSource::RemoteHome,
        };
        let mut st = DropUploadState::new(&initial);
        assert_eq!(st.try_upload(), Some(DropUploadAction::Upload(None)));

        let mut st2 = DropUploadState::new(&initial);
        st2.set_input("~");
        assert_eq!(st2.try_upload(), Some(DropUploadAction::Upload(None)));

        let mut st3 = DropUploadState::new(&initial);
        assert_eq!(st3.try_paste(), Some(DropUploadAction::Paste));
        assert_eq!(st3.try_upload(), None);
    }
}
