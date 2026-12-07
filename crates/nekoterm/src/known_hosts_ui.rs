//! Modal dialog for viewing and removing entries in the SSH `known_hosts` file.
//!
//! Reads and removes entries through `nekoterm_core::ssh::known_hosts` on a background thread so
//! large files or filesystem locks never stall the UI thread. Every untrusted string from
//! `known_hosts` is neutralised with [`crate::ui::display::display_text`] before rendering.

use crate::app::{AppRequest, ConfirmSpec, DialogKind, bg};
use crate::ui::display::{display_text, message_text};
use crate::ui::list::virtual_list;
use crate::ui::modal::{ModalKey, dialog_key, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{ButtonKind, button, message, message_slot};
use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, Styled, Subscription,
    UniformListScrollHandle, Window, div, px,
};
use nekoterm_core::ssh::known_hosts::{KnownHostEntry, list_entries, remove_entry};
use std::path::PathBuf;
use std::rc::Rc;

const ROW_H: f32 = 44.0;
const LIST_MIN_H: f32 = 140.0;
const LIST_MAX_ROWS: usize = 7;
const DIALOG_W: f32 = 760.0;

/// Host text shown for a `known_hosts` entry: hashed hosts stay masked, plain patterns are
/// neutralised so control/bidi characters from an edited file cannot spoof UI text.
pub fn display_host(entry: &KnownHostEntry) -> String {
    if entry.hashed {
        "(hashed host)".to_string()
    } else {
        let shown = display_text(&entry.host_pattern, 200);
        if shown.trim().is_empty() {
            "(invalid host)".to_string()
        } else {
            shown
        }
    }
}

pub fn display_key_type(entry: &KnownHostEntry) -> String {
    display_text(&entry.key_type, 80)
}

pub fn display_fingerprint(entry: &KnownHostEntry) -> String {
    display_text(&entry.fingerprint, 120)
}

/// Filter `entries` by case-insensitive substring match against sanitized host, key type,
/// fingerprint, or 1-based line number.
pub fn filter_entries(entries: &[KnownHostEntry], query: &str) -> Vec<KnownHostEntry> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return entries.to_vec();
    }
    entries
        .iter()
        .filter(|e| {
            display_host(e).to_lowercase().contains(&q)
                || e.key_type.to_lowercase().contains(&q)
                || e.fingerprint.to_lowercase().contains(&q)
                || e.line_number.to_string().contains(&q)
        })
        .cloned()
        .collect()
}

/// Confirmation message shown before deleting a `known_hosts` entry.
pub fn removal_confirmation_message(entry: &KnownHostEntry) -> String {
    format!(
        "Remove the {} host key for {} (line {})?\n\nFingerprint: {}\n\nSSH will ask you to verify the host key again on the next connection.",
        display_key_type(entry),
        display_host(entry),
        entry.line_number,
        display_fingerprint(entry),
    )
}

fn list_height(n: usize) -> f32 {
    let rows = n.clamp(1, LIST_MAX_ROWS) as f32;
    rows * ROW_H + 2.0
}

pub struct KnownHostsDialog {
    path: PathBuf,
    filter: Entity<TextField>,
    _sub: Subscription,
    entries: Vec<KnownHostEntry>,
    filtered: Vec<KnownHostEntry>,
    loading: bool,
    load_error: Option<String>,
    status: Option<(bool, String)>,
    removing: bool,
    load_gen: u64,
    list: UniformListScrollHandle,
    focus: FocusHandle,
}

impl EventEmitter<AppRequest> for KnownHostsDialog {}

impl Focusable for KnownHostsDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl KnownHostsDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_for_path(nekoterm_core::platform::default_known_hosts(), window, cx)
    }

    pub fn new_for_path(path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| {
            TextField::new("known-hosts-filter", cx)
                .placeholder("Filter by host, key type, or fingerprint...")
        });
        let sub = cx.subscribe_in(
            &filter,
            window,
            |this, _f, ev: &FieldEvent, window, cx| match ev {
                FieldEvent::Changed => this.apply_filter(cx),
                FieldEvent::Cancel => {
                    if !this.filter.read(cx).text().is_empty() {
                        this.filter.update(cx, |f, cx| f.set_text("", cx));
                        this.apply_filter(cx);
                    } else {
                        cx.emit(AppRequest::CloseDialog);
                    }
                }
                FieldEvent::Submit => {
                    let _ = window;
                }
            },
        );
        filter.update(cx, |f, _| f.focus(window));
        let mut d = Self {
            path,
            filter,
            _sub: sub,
            entries: Vec::new(),
            filtered: Vec::new(),
            loading: true,
            load_error: None,
            status: None,
            removing: false,
            load_gen: 0,
            list: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
        };
        d.refresh(cx);
        d
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load_gen = self.load_gen.wrapping_add(1);
        let generation = self.load_gen;
        let path = self.path.clone();
        self.loading = true;
        self.load_error = None;
        bg(
            cx,
            move || list_entries(&path),
            move |this, res, cx| {
                if this.load_gen != generation {
                    return;
                }
                this.loading = false;
                match res {
                    Ok(entries) => {
                        this.entries = entries;
                        this.apply_filter(cx);
                    }
                    Err(e) => {
                        this.entries.clear();
                        this.filtered.clear();
                        this.load_error = Some(message_text(&e.to_string()));
                    }
                }
                cx.notify();
            },
        );
    }

    fn on_refresh(&mut self, cx: &mut Context<Self>) {
        self.status = None;
        self.refresh(cx);
    }

    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        let q = self.filter.read(cx).text().to_string();
        self.filtered = filter_entries(&self.entries, &q);
        cx.notify();
    }

    fn ask_remove(&mut self, entry: KnownHostEntry, cx: &mut Context<Self>) {
        if self.loading || self.removing {
            return;
        }
        let me = cx.entity().downgrade();
        let entry_for_cb = entry.clone();
        cx.emit(AppRequest::Open(DialogKind::Confirm(ConfirmSpec {
            title: "Remove known host key?".into(),
            message: removal_confirmation_message(&entry),
            confirm_label: "Remove".into(),
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(move |_window, cx| {
                if let Some(d) = me.upgrade() {
                    let target = entry_for_cb.clone();
                    d.update(cx, |d, cx| d.do_remove(target, cx));
                }
            }),
        })));
    }

    fn do_remove(&mut self, entry: KnownHostEntry, cx: &mut Context<Self>) {
        if self.removing {
            return;
        }
        self.removing = true;
        self.status = None;
        let path = self.path.clone();
        let line = entry.line_number;
        let fp = entry.fingerprint.clone();
        let host_label = display_host(&entry);
        cx.notify();
        bg(
            cx,
            move || remove_entry(&path, line, &fp),
            move |this, res, cx| {
                this.removing = false;
                match res {
                    Ok(true) => {
                        let msg = format!("Removed host key for {host_label}.");
                        this.status = Some((true, msg.clone()));
                        cx.emit(AppRequest::Toast(ToastLevel::Info, msg));
                        this.refresh(cx);
                    }
                    Ok(false) => {
                        this.status = Some((
                            false,
                            "The known_hosts file changed on disk; entry was not removed. Refreshed list.".into(),
                        ));
                        this.refresh(cx);
                    }
                    Err(e) => {
                        this.status = Some((
                            false,
                            message_text(&format!("Could not remove host key: {e}")),
                        ));
                    }
                }
                cx.notify();
            },
        );
    }

    fn rows_in(
        &mut self,
        range: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let p = palette::current(cx);
        let mut out = Vec::new();
        for ix in range {
            let Some(entry) = self.filtered.get(ix).cloned() else {
                continue;
            };
            let host = display_host(&entry);
            let key_type = display_key_type(&entry);
            let fp = display_fingerprint(&entry);
            let line_label = format!("line {}", entry.line_number);
            let disabled = self.loading || self.removing;
            out.push(
                div()
                    .id(("known-host-row", ix))
                    .w_full()
                    .h(px(ROW_H))
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .border_b_1()
                    .border_color(hsla(p.border))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .justify_center()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(div().truncate().text_color(hsla(p.text)).child(host))
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(12.0))
                                            .text_color(hsla(p.accent_fg))
                                            .child(key_type),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(11.0))
                                            .text_color(hsla(p.text_dim))
                                            .child(line_label),
                                    ),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.0))
                                    .text_color(hsla(p.text_dim))
                                    .child(fp),
                            ),
                    )
                    .child(button(
                        ("known-host-remove", ix),
                        "Remove",
                        ButtonKind::Danger,
                        !disabled,
                        &p,
                        cx.listener(move |this, _e, _w, cx| this.ask_remove(entry.clone(), cx)),
                    ))
                    .into_any_element(),
            );
        }
        out
    }

    fn status_line(&self, p: &Palette) -> AnyElement {
        message_slot(
            self.status.as_ref().map(|(ok, t)| {
                (
                    message_text(t).into(),
                    if *ok { p.text_dim } else { p.danger },
                )
            }),
            2,
        )
        .into_any_element()
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }
}

impl Render for KnownHostsDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.filter.update(cx, |f, _| f.set_palette(p));

        let path_note = display_text(&self.path.display().to_string(), 160);
        let list_box = div()
            .min_h(px(LIST_MIN_H))
            .border_1()
            .border_color(hsla(p.border))
            .rounded(px(4.0));

        let list: AnyElement = if self.loading && self.entries.is_empty() {
            list_box
                .p(px(10.0))
                .text_color(hsla(p.text_dim))
                .child("Reading known_hosts...")
                .into_any_element()
        } else if let Some(err) = &self.load_error {
            list_box
                .p(px(10.0))
                .child(message(
                    format!("Could not read known_hosts: {}", message_text(err)),
                    p.danger,
                ))
                .into_any_element()
        } else if self.entries.is_empty() {
            list_box
                .p(px(10.0))
                .text_color(hsla(p.text_dim))
                .child("No trusted SSH host keys are stored in known_hosts yet.")
                .into_any_element()
        } else if self.filtered.is_empty() {
            list_box
                .p(px(10.0))
                .text_color(hsla(p.text_dim))
                .child("No known_hosts entries match that filter.")
                .into_any_element()
        } else {
            let this = cx.entity();
            let n = self.filtered.len();
            div()
                .min_h(px(LIST_MIN_H.min(ROW_H * 2.0)))
                .flex_shrink()
                .h(px(list_height(n)))
                .border_1()
                .border_color(hsla(p.border))
                .rounded(px(4.0))
                .child(virtual_list(
                    "known-hosts-list",
                    n,
                    &self.list,
                    &p,
                    move |range, _w, cx| this.update(cx, |d, cx| d.rows_in(range, cx)),
                ))
                .into_any_element()
        };

        let body = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(hsla(p.text_dim))
                    .child(format!("File: {path_note}")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().flex_1().child(self.filter.clone()))
                    .child(button(
                        "known-hosts-refresh",
                        "Refresh",
                        ButtonKind::Secondary,
                        !self.loading && !self.removing,
                        &p,
                        cx.listener(|this, _e, _w, cx| this.on_refresh(cx)),
                    )),
            )
            .child(list)
            .child(self.status_line(&p));

        let footer = button(
            "known-hosts-close",
            "Close",
            ButtonKind::Primary,
            true,
            &p,
            cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog)),
        )
        .into_any_element();

        div()
            .id("known-hosts-dialog")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .child(modal_frame(
                &p,
                window,
                "Known SSH hosts",
                DIALOG_W,
                body.into_any_element(),
                Some(footer),
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(windows))]
    use nekoterm_core::ssh::known_hosts::{list_entries, remove_entry};

    fn entry(line: usize, host: &str, hashed: bool, key_type: &str, fp: &str) -> KnownHostEntry {
        KnownHostEntry {
            line_number: line,
            host_pattern: host.into(),
            hashed,
            key_type: key_type.into(),
            fingerprint: fp.into(),
            raw_key_b64: "AAAA".into(),
        }
    }

    #[test]
    fn display_host_neutralises_control_and_masks_hashed() {
        let h = entry(1, "|1|abc=|def=", true, "ssh-ed25519", "SHA256:aaa");
        assert_eq!(display_host(&h), "(hashed host)");

        let plain = entry(
            2,
            "prod.example\x1b[31m",
            false,
            "ssh-ed25519",
            "SHA256:bbb",
        );
        let shown = display_host(&plain);
        assert!(!shown.contains('\x1b'));
        assert!(shown.contains("prod.example"));
    }

    #[test]
    fn filter_entries_matches_host_type_and_fingerprint() {
        let items = vec![
            entry(1, "alpha.example", false, "ssh-ed25519", "SHA256:111aaa"),
            entry(2, "|1|abc=|def=", true, "ssh-rsa", "SHA256:222bbb"),
        ];
        assert_eq!(filter_entries(&items, "").len(), 2);
        assert_eq!(filter_entries(&items, "ALPHA").len(), 1);
        assert_eq!(filter_entries(&items, "rsa").len(), 1);
        assert_eq!(filter_entries(&items, "222bbb").len(), 1);
        assert_eq!(filter_entries(&items, "hashed").len(), 1);
        assert_eq!(filter_entries(&items, "missing").len(), 0);
    }

    #[test]
    fn removal_confirmation_mentions_host_and_fingerprint() {
        let e = entry(4, "db.internal", false, "ssh-ed25519", "SHA256:xyz987");
        let msg = removal_confirmation_message(&e);
        assert!(msg.contains("db.internal"));
        assert!(msg.contains("ssh-ed25519"));
        assert!(msg.contains("SHA256:xyz987"));
        assert!(msg.contains("line 4"));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn known_hosts_dialog_lists_filters_and_removes_entry(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let key1 = "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
        let key2 = "AAAAC3NzaC1lZDI1NTE5AAAAIFhH1xM0eZ8V4N2M3V7d8mG2N5Q1yZ3v6x8K9L0P1Q2R";
        std::fs::write(
            &path,
            format!("alpha.example ssh-ed25519 {key1}\nbeta.example ssh-ed25519 {key2}\n"),
        )
        .unwrap();

        let (dialog, _cx) =
            cx.add_window_view(|w, cx| KnownHostsDialog::new_for_path(path.clone(), w, cx));
        cx.run_until_parked();

        let entries = dialog.read_with(cx, |d, _| d.entries.clone());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].host_pattern, "alpha.example");
        assert_eq!(entries[1].host_pattern, "beta.example");

        // Filter down to beta.example
        dialog.update(cx, |d, cx| {
            d.filter.update(cx, |f, cx| f.set_text("beta", cx));
            d.apply_filter(cx);
        });
        let filtered = dialog.read_with(cx, |d, _| d.filtered.clone());
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].host_pattern, "beta.example");

        // Trigger removal directly through do_remove and wait for background task
        let to_remove = entries[0].clone();
        dialog.update(cx, |d, cx| d.do_remove(to_remove, cx));
        cx.run_until_parked();

        let on_disk = list_entries(&path).unwrap();
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk[0].host_pattern, "beta.example");
        assert!(!remove_entry(&path, 1, "SHA256:mismatch").unwrap());

        // Clicking Refresh clears status and reloads from disk.
        assert!(dialog.read_with(cx, |d, _| d.status.is_some()));
        dialog.update(cx, |d, cx| d.on_refresh(cx));
        assert!(dialog.read_with(cx, |d, _| d.status.is_none()));
        cx.run_until_parked();
        assert_eq!(dialog.read_with(cx, |d, _| d.entries.len()), 1);
    }

    #[test]
    fn display_host_falls_back_when_empty_after_sanitization() {
        for raw in ["", "   ", "\u{200B}\u{202E}\x07\x1b[31m"] {
            let e = entry(1, raw, false, "ssh-ed25519", "SHA256:ccc");
            let shown = display_host(&e);
            if raw.contains("[31m") {
                // `\x1b[31m` leaves `[31m` after stripping ESC; test pure control/bidi separately.
                assert!(!shown.contains('\x1b'));
            }
        }
        for empty_raw in ["", "   ", "\u{200B}\u{202E}\x07\x00"] {
            let e = entry(1, empty_raw, false, "ssh-ed25519", "SHA256:ccc");
            assert_eq!(display_host(&e), "(invalid host)");
        }
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn known_hosts_dialog_focus_handle_returns_container_not_filter(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let (dialog, cx) =
            cx.add_window_view(|w, cx| KnownHostsDialog::new_for_path(path.clone(), w, cx));
        cx.run_until_parked();

        dialog.read_with(cx, |d, app| {
            let dialog_focus = d.focus_handle(app);
            let filter_focus = d.filter.read(app).focus_handle(app);
            assert_eq!(dialog_focus, d.focus);
            assert_ne!(dialog_focus, filter_focus);
        });

        cx.update(|window, app| {
            let d = dialog.read(app);
            let dialog_focus = d.focus_handle(app);
            let filter_focus = d.filter.read(app).focus_handle(app);
            assert!(filter_focus.is_focused(window));
            assert!(dialog_focus.contains_focused(window, app));
        });
    }
}
