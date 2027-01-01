//! Lightweight built-in remote file editor (`FilesView`).
//!
//! Complements external local editing (`files/edit.rs`): keeps the file strictly in memory (zero
//! local temp files, so it works even in Private tabs or without a local GUI editor), registers
//! in `files/registry.rs::SharedRegistry` to prevent concurrent external+inline edit races,
//! guards against remote conflicts using a `(size, mtime, SHA-256)` baseline, enforces Prod-Lock
//! arming + grace period, and writes atomically via `write_file_atomic`.

use super::model::{format_size, safe_text};
use super::registry::{OwnerId, SharedRegistry};
use crate::confirm::in_grace;
use crate::flight_recorder::UndoBytes;
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer_centered, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, checkbox};
use gpui::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement,
    KeyDownEvent, ParentElement, Render, Styled, Subscription, Window, div, px,
};
use nekoterm_core::ssh::sftp::{FileType, RemotePath, SftpClient, SftpError, write_file_atomic};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Maximum remote file size accepted by the built-in editor (512 KiB).
pub const MAX_INLINE_EDIT_BYTES: u64 = 512 * 1024;

/// Remote file state captured at load and updated after every successful save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineBaseline {
    pub size: u64,
    pub mtime: Option<u64>,
    pub sha256: [u8; 32],
}

/// SHA-256 digest of a byte buffer (used for remote conflict detection).
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

/// Validate raw remote bytes for built-in editing: enforces [`MAX_INLINE_EDIT_BYTES`], rejects
/// NUL bytes, and requires valid UTF-8.
pub fn validate_inline_bytes(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() as u64 > MAX_INLINE_EDIT_BYTES {
        return Err(format!(
            "File is larger than {} (the built-in editor limit).",
            format_size(MAX_INLINE_EDIT_BYTES)
        ));
    }
    if bytes.contains(&0) {
        return Err("Binary files (containing NUL bytes) cannot be edited in NekoTerm.".into());
    }
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .map_err(|_| "File is not valid UTF-8 text and cannot be edited in NekoTerm.".to_string())
}

/// True if the remote file's current metadata or hash differs from the captured baseline.
pub fn baseline_conflict(
    base: &InlineBaseline,
    now_size: u64,
    now_mtime: Option<u64>,
    now_sha256: &[u8; 32],
) -> bool {
    now_size != base.size || now_mtime != base.mtime || now_sha256 != &base.sha256
}

/// Pure check: whether the Save action is currently enabled.
pub fn inline_can_save(dirty: bool, saving: bool, prod_lock: bool, prod_armed: bool) -> bool {
    dirty && !saving && (!prod_lock || prod_armed)
}

/// Pure check enforced right before publishing bytes to the remote host (TOCTOU guard):
/// returns `false` if Prod-Lock is live and the write was NOT confirmed for Production.
pub fn prod_write_allowed(confirmed_for_prod: bool, live_prod_lock: bool) -> bool {
    !live_prod_lock || confirmed_for_prod
}

/// Events emitted by [`InlineEditDialog`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineEditEvent {
    Saved {
        path: RemotePath,
        bytes: u64,
        /// What an undo of this save needs, when the earlier content is small enough to keep.
        prior: Option<InlinePrior>,
    },
    Closed,
}

/// The content a save replaced, and what it wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlinePrior {
    pub prior: UndoBytes,
    pub post_sha256: [u8; 32],
    pub post_size: u64,
}

pub struct InlineEditDialog {
    path: RemotePath,
    title: String,
    client: SftpClient,
    registry: SharedRegistry,
    owner: OwnerId,
    baseline: InlineBaseline,
    saved_text: String,
    editor: Entity<TextField>,
    _editor_sub: Subscription,
    dirty: bool,
    saving: bool,
    confirm_discard: bool,
    prod_lock: bool,
    prod_lock_live: Arc<AtomicBool>,
    prod_armed: bool,
    opened: Instant,
    status: Option<String>,
    error: Option<String>,
    focus: FocusHandle,
    did_focus: bool,
}

impl EventEmitter<InlineEditEvent> for InlineEditDialog {}

impl Focusable for InlineEditDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for InlineEditDialog {
    fn drop(&mut self) {
        self.registry.with(|r| r.release(self.owner, &self.path));
    }
}

impl InlineEditDialog {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        path: RemotePath,
        initial_text: String,
        baseline: InlineBaseline,
        client: SftpClient,
        registry: SharedRegistry,
        owner: OwnerId,
        prod_lock: bool,
        mono_family: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let title = display_text(&safe_text(path.as_bytes()), 80);
        let init_clone = initial_text.clone();
        let editor = cx.new(|cx| {
            let mut f = TextField::new("inline-edit-body", cx)
                .multiline(18)
                .with_text(&init_clone)
                .with_max_chars(MAX_INLINE_EDIT_BYTES as usize)
                .with_a11y_label("File contents");
            if !mono_family.is_empty() {
                f = f.with_family(mono_family);
            }
            f
        });
        let editor_sub = cx.subscribe(&editor, |this, f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => {
                this.dirty = f.read(cx).text() != this.saved_text;
                this.confirm_discard = false;
                this.error = None;
                cx.notify();
            }
            FieldEvent::Submit => this.save(cx),
            FieldEvent::Cancel => this.request_close(cx),
        });
        Self {
            path,
            title,
            client,
            registry,
            owner,
            baseline,
            saved_text: initial_text,
            editor,
            _editor_sub: editor_sub,
            dirty: false,
            saving: false,
            confirm_discard: false,
            prod_lock,
            prod_lock_live: Arc::new(AtomicBool::new(prod_lock)),
            prod_armed: false,
            opened: Instant::now(),
            status: None,
            error: None,
            focus: cx.focus_handle(),
            did_focus: false,
        }
    }

    /// Update Prod-Lock state while the editor modal is open: activating it disarms Save and
    /// restarts the grace period (mid-dialog TOCTOU guard).
    pub fn set_prod_lock(&mut self, prod_lock: bool, cx: &mut Context<Self>) {
        self.prod_lock_live.store(prod_lock, Ordering::Release);
        if self.prod_lock != prod_lock {
            self.prod_lock = prod_lock;
            self.prod_armed = false;
            if prod_lock {
                self.opened = Instant::now();
            }
            cx.notify();
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if !inline_can_save(self.dirty, self.saving, self.prod_lock, self.prod_armed) {
            return;
        }
        if self.prod_lock && in_grace(self.opened, Instant::now()) {
            return;
        }
        let text = self.editor.read(cx).text().to_string();
        if text.len() as u64 > MAX_INLINE_EDIT_BYTES {
            self.error = Some(format!(
                "Content exceeds the {} built-in editor limit.",
                format_size(MAX_INLINE_EDIT_BYTES)
            ));
            cx.notify();
            return;
        }
        self.saving = true;
        self.error = None;
        self.status = Some("Checking remote file and saving...".into());
        self.confirm_discard = false;
        cx.notify();

        let client = self.client.clone();
        let path = self.path.clone();
        let base = self.baseline.clone();
        let confirmed_prod = self.prod_lock && self.prod_armed;
        let prod_live = self.prod_lock_live.clone();

        let payload = text.clone();
        // Kept only when it is byte for byte what the server holds (the save checks that too).
        let prior = (self.saved_text.len() <= crate::flight_recorder::MAX_UNDO_FILE_BYTES
            && sha256_bytes(self.saved_text.as_bytes()) == self.baseline.sha256)
            .then(|| {
                UndoBytes(Arc::new(zeroize::Zeroizing::new(
                    self.saved_text.as_bytes().to_vec(),
                )))
            });
        let Ok(job) = nekoterm_core::ssh::runtime::spawn(async move {
            save_with_conflict_check(
                &client,
                &path,
                &base,
                payload.as_bytes(),
                confirmed_prod,
                prod_live,
            )
            .await
        }) else {
            self.saving = false;
            self.error = Some("Background SSH runtime is unavailable.".into());
            cx.notify();
            return;
        };

        cx.spawn(async move |this, cx| {
            let res = cx.background_spawn(job).await;
            let _ = this.update(cx, |d, cx| {
                d.saving = false;
                // A save that reached the server is taken first: its baseline and its record must
                // not be lost to a lock that turned on while the answer came back.
                let locked =
                    super::dialogs::prod_lock_mid_dialog_aborted(confirmed_prod, d.prod_lock);
                if locked && !matches!(res, Ok(Ok(_))) {
                    d.error = Some(
                        "Production lock turned on while saving; arm the checkbox and save again."
                            .into(),
                    );
                    cx.notify();
                    return;
                }
                match res {
                    Ok(Ok(new_base)) => {
                        let bytes = new_base.size;
                        let prior = prior.map(|prior| InlinePrior {
                            prior,
                            post_sha256: new_base.sha256,
                            post_size: new_base.size,
                        });
                        d.baseline = new_base;
                        d.saved_text = text;
                        d.dirty = d.editor.read(cx).text() != d.saved_text;
                        d.status = Some(if locked {
                            "Saved. Production lock turned on while saving.".into()
                        } else {
                            "Saved atomically to remote host.".into()
                        });
                        d.error = None;
                        let p = d.path.clone();
                        cx.emit(InlineEditEvent::Saved {
                            path: p,
                            bytes,
                            prior,
                        });
                    }
                    Ok(Err(msg)) => {
                        d.error = Some(msg);
                        d.status = None;
                    }
                    Err(_) => {
                        d.error = Some("Save task was interrupted.".into());
                        d.status = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Replace the text and press Save, as the user would.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn type_and_save_for_test(&mut self, text: &str, cx: &mut Context<Self>) {
        self.editor.update(cx, |f, cx| f.set_text(text, cx));
        self.dirty = true;
        self.save(cx);
    }

    /// The line under the editor.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn status_for_test(&self) -> Option<String> {
        self.status.as_ref().map(ToString::to_string)
    }

    fn request_close(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        if self.dirty && !self.confirm_discard {
            self.confirm_discard = true;
            cx.notify();
            return;
        }
        cx.emit(InlineEditEvent::Closed);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if (ks.modifiers.control || ks.modifiers.platform)
            && !ks.modifiers.alt
            && ks.key.eq_ignore_ascii_case("s")
        {
            self.save(cx);
            cx.stop_propagation();
            return;
        }
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            self.request_close(cx);
            cx.stop_propagation();
        }
    }
}

/// Re-`lstat` and re-hash `path` to verify nobody modified it on the server since `baseline`,
/// then publish `data` atomically and return the updated [`InlineBaseline`]. Re-checks
/// `prod_lock_live` right before and inside `write_file_atomic`'s `before_publish` hook so zero
/// bytes ever land on Production if Prod-Lock turned on mid-save.
async fn save_with_conflict_check(
    client: &SftpClient,
    path: &RemotePath,
    baseline: &InlineBaseline,
    data: &[u8],
    confirmed_for_prod: bool,
    prod_lock_live: Arc<AtomicBool>,
) -> Result<InlineBaseline, String> {
    if !prod_write_allowed(confirmed_for_prod, prod_lock_live.load(Ordering::Acquire)) {
        return Err(
            "Production lock turned on before save could start; arm the checkbox and save again."
                .into(),
        );
    }
    let attrs = client
        .lstat(path.clone())
        .await
        .map_err(|e| format!("Could not stat remote file: {e}"))?;
    if attrs.file_type() != FileType::File {
        return Err("Remote path is no longer a regular file; save aborted.".into());
    }
    let now_size = attrs.size.unwrap_or(0);
    if now_size > MAX_INLINE_EDIT_BYTES {
        return Err(
            "Remote file grew beyond 512 KiB since opened; save aborted to prevent overwrite."
                .into(),
        );
    }
    let cur_bytes = read_remote_inline_file(client, path)
        .await
        .map_err(|e| format!("Could not verify remote file before saving: {e}"))?;
    let now_hash = sha256_bytes(&cur_bytes);
    let now_mtime = attrs.mtime.map(u64::from);
    if baseline_conflict(baseline, cur_bytes.len() as u64, now_mtime, &now_hash) {
        return Err(
            "Remote file changed on the server since you opened it. Save refused to avoid clobbering remote changes."
                .into(),
        );
    }

    if !prod_write_allowed(confirmed_for_prod, prod_lock_live.load(Ordering::Acquire)) {
        return Err(
            "Production lock turned on before publish; save aborted without modifying the server."
                .into(),
        );
    }
    let prod_check = prod_lock_live.clone();
    write_file_atomic(client, path.clone(), data, true, move || {
        if !prod_write_allowed(confirmed_for_prod, prod_check.load(Ordering::Acquire)) {
            Err(SftpError::Cancelled)
        } else {
            Ok(())
        }
    })
    .await
    .map_err(|e| {
        if matches!(e, SftpError::Cancelled)
            && !prod_write_allowed(confirmed_for_prod, prod_lock_live.load(Ordering::Acquire))
        {
            "Production lock turned on while writing; save aborted without modifying the server."
                .into()
        } else {
            format!("Could not save file: {e}")
        }
    })?;

    let post_mtime = client
        .try_lstat(path.clone())
        .await
        .ok()
        .flatten()
        .and_then(|a| a.mtime.map(u64::from));
    Ok(InlineBaseline {
        size: data.len() as u64,
        mtime: post_mtime,
        sha256: sha256_bytes(data),
    })
}

/// Read a remote regular file capped at [`MAX_INLINE_EDIT_BYTES`] for built-in editing.
pub async fn read_remote_inline_file(
    client: &SftpClient,
    path: &RemotePath,
) -> Result<Vec<u8>, SftpError> {
    let file = client.open_read(path.clone()).await?;
    let step = (client.limits().read_len as usize).clamp(4096, 64 * 1024);
    let mut out = Vec::new();
    let mut off = 0u64;
    let res: Result<Vec<u8>, SftpError> = async {
        loop {
            let chunk = file.read_at(off, step as u32).await?;
            if chunk.is_empty() {
                break;
            }
            if (out.len() as u64).saturating_add(chunk.len() as u64) > MAX_INLINE_EDIT_BYTES {
                return Err(SftpError::Limit(
                    "file exceeds 512 KiB built-in editor limit",
                ));
            }
            out.extend_from_slice(&chunk);
            off += chunk.len() as u64;
        }
        Ok(out)
    }
    .await;
    let _ = file.close().await;
    res
}

impl Render for InlineEditDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.did_focus {
            self.did_focus = true;
            let e = self.editor.clone();
            e.update(cx, |f, _| f.focus(window));
        }
        let p = palette::current(cx);
        self.editor.update(cx, |f, _| f.set_palette(p));

        let text = self.editor.read(cx).text();
        let bytes = text.len();
        let lines = text.split('\n').count();
        let meta = format!(
            "{} \u{00B7} {} line{}{}",
            format_size(bytes as u64),
            lines,
            if lines == 1 { "" } else { "s" },
            if self.dirty { " \u{00B7} Modified" } else { "" }
        );
        let can_save = inline_can_save(self.dirty, self.saving, self.prod_lock, self.prod_armed);

        let mut body = div().vbox().gap(px(8.0));
        if self.prod_lock {
            body = body.child(
                div()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.danger))
                    .bg(hsla(p.panel))
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.danger))
                    .child("PROD LOCK: Saving writes directly to a Production host."),
            );
        }
        body = body.child(self.editor.clone());
        if self.prod_lock {
            body = body.child(checkbox(
                "inline-edit-prod-arm",
                "Allow saving changes to Production",
                self.prod_armed,
                !self.saving,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.prod_armed = !this.prod_armed;
                    cx.notify();
                }),
            ));
        }
        if self.confirm_discard {
            body = body.child(
                div()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.warn))
                    .bg(hsla(p.panel))
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.warn))
                    .child("You have unsaved changes. Press Discard to close without saving, or Save to keep them."),
            );
        }
        if let Some(err) = &self.error {
            body = body.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.danger))
                    .child(err.clone()),
            );
        } else if let Some(st) = &self.status {
            body = body.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.ok))
                    .child(st.clone()),
            );
        }

        let close_label = if self.confirm_discard {
            "Discard"
        } else {
            "Close"
        };
        let footer = dialog_footer_centered()
            .justify_between()
            .w_full()
            .child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(meta),
            )
            .child(
                div()
                    .hbox_center()
                    .gap(px(8.0))
                    .child(if self.confirm_discard {
                        Btn::danger("inline-edit-close", close_label, &p)
                            .enabled(!self.saving)
                            .on(cx.listener(|this, _e, _w, cx| this.request_close(cx)))
                    } else {
                        Btn::secondary("inline-edit-close", close_label, &p)
                            .enabled(!self.saving)
                            .on(cx.listener(|this, _e, _w, cx| this.request_close(cx)))
                    })
                    .child(
                        Btn::primary(
                            "inline-edit-save",
                            if self.saving {
                                "Saving..."
                            } else {
                                "Save (Ctrl+S)"
                            },
                            &p,
                        )
                        .enabled(can_save)
                        .on(cx.listener(|this, _e, _w, cx| this.save(cx))),
                    ),
            );

        dialog_root("inline-edit-dialog", &self.focus, cx.listener(Self::on_key)).child(
            modal_frame(
                &p,
                window,
                format!("Edit {}", self.title),
                680.0,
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
    fn inline_validation_rejects_oversized_binary_and_invalid_utf8() {
        assert_eq!(
            validate_inline_bytes(b"hello\nworld").unwrap(),
            "hello\nworld"
        );
        assert!(validate_inline_bytes(b"has\x00nul").is_err());
        assert!(validate_inline_bytes(&[0xff, 0xfe]).is_err());
        let huge = vec![b'a'; (MAX_INLINE_EDIT_BYTES as usize) + 1];
        assert!(validate_inline_bytes(&huge).is_err());
    }

    #[test]
    fn baseline_conflict_and_prod_lock_save_guards() {
        let h1 = sha256_bytes(b"v1");
        let h2 = sha256_bytes(b"v2");
        let base = InlineBaseline {
            size: 2,
            mtime: Some(100),
            sha256: h1,
        };
        assert!(!baseline_conflict(&base, 2, Some(100), &h1));
        assert!(baseline_conflict(&base, 3, Some(100), &h1));
        assert!(baseline_conflict(&base, 2, Some(101), &h1));
        assert!(baseline_conflict(&base, 2, Some(100), &h2));

        assert!(!inline_can_save(false, false, false, false));
        assert!(inline_can_save(true, false, false, false));
        assert!(!inline_can_save(true, true, false, false));
        assert!(!inline_can_save(true, false, true, false));
        assert!(inline_can_save(true, false, true, true));

        // TOCTOU guard: unconfirmed save must be blocked the instant Prod-Lock flips on.
        let live = Arc::new(AtomicBool::new(false));
        assert!(prod_write_allowed(false, live.load(Ordering::Acquire)));
        live.store(true, Ordering::Release);
        assert!(!prod_write_allowed(false, live.load(Ordering::Acquire)));
        assert!(prod_write_allowed(true, live.load(Ordering::Acquire)));
    }
}
