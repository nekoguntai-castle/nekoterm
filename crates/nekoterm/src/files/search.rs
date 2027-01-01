//! Pure-SFTP Remote Search modal (`FilesView`).
//!
//! Runs `nekoterm_core::ssh::sftp::search_remote` (BFS, no symlink follow, hard depth/entry/match
//! caps, optional bounded UTF-8 content search) and lets the user click any match to navigate
//! `FilesView` to its parent folder and select it.

use super::model::{format_size, kind_label, safe_text};
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_footer, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, checkbox};
use gpui::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled,
    Subscription, Window, div, px,
};
use nekoterm_core::ssh::sftp::{
    CancellationToken, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ENTRIES, DEFAULT_MAX_MATCHES, RemotePath,
    SearchHit, SearchOptions, SearchReport, SftpClient, search_remote,
};
use std::sync::Arc;

/// Result emitted by [`RemoteSearchDialog`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteSearchEvent {
    /// Navigate `FilesView` to `parent` and select `name`.
    Select {
        parent: RemotePath,
        name: Vec<u8>,
    },
    Cancel,
}

/// Format a relative display path of `hit` under `root`, sanitized for untrusted server bytes.
pub fn format_hit_path(root: &RemotePath, hit: &SearchHit) -> String {
    let full = hit.parent.join(&hit.name);
    let root_bytes = root.as_bytes();
    let full_bytes = full.as_bytes();
    let rel = if full_bytes.starts_with(root_bytes) {
        let rest = &full_bytes[root_bytes.len()..];
        rest.strip_prefix(b"/").unwrap_or(rest)
    } else {
        full_bytes
    };
    display_text(
        &safe_text(if rel.is_empty() { &hit.name } else { rel }),
        160,
    )
}

/// Format a concise status line summarizing a finished [`SearchReport`].
pub fn format_search_summary(rep: &SearchReport) -> String {
    let mut parts = vec![format!(
        "{} match{} ({} entries scanned)",
        rep.hits.len(),
        if rep.hits.len() == 1 { "" } else { "es" },
        rep.scanned_entries
    )];
    if rep.cancelled {
        parts.push("cancelled".into());
    }
    if rep.truncated_by_matches {
        parts.push(format!("stopped at {DEFAULT_MAX_MATCHES} matches"));
    } else if rep.truncated_by_entries {
        parts.push(format!("stopped at {DEFAULT_MAX_ENTRIES} entries"));
    }
    if rep.truncated_by_content_budget {
        parts.push("content read budget reached (16 MiB)".into());
    }
    parts.join(" \u{2014} ")
}

/// Pure check: whether a search can be started (at least one of filename or content query set).
pub fn can_start_search(name_query: &str, content_query: &str) -> bool {
    !name_query.trim().is_empty() || !content_query.trim().is_empty()
}

pub struct RemoteSearchDialog {
    root: RemotePath,
    root_display: String,
    client: SftpClient,
    name_field: Entity<TextField>,
    content_field: Entity<TextField>,
    _name_sub: Subscription,
    _content_sub: Subscription,
    include_hidden: bool,
    searching: bool,
    cancel_token: Option<CancellationToken>,
    search_gen: u64,
    hits: Vec<SearchHit>,
    status: String,
    error: Option<String>,
    focus: FocusHandle,
    did_focus: bool,
}

impl EventEmitter<RemoteSearchEvent> for RemoteSearchDialog {}

impl Focusable for RemoteSearchDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for RemoteSearchDialog {
    fn drop(&mut self) {
        if let Some(tok) = self.cancel_token.take() {
            tok.cancel();
        }
    }
}

impl RemoteSearchDialog {
    pub fn new(root: RemotePath, client: SftpClient, cx: &mut Context<Self>) -> Self {
        let root_display = display_text(&safe_text(root.as_bytes()), 160);
        let name_field = cx.new(|cx| {
            TextField::new("sftp-search-name", cx)
                .placeholder("Filename or glob (e.g. *.conf, nginx)")
                .with_max_chars(256)
        });
        let content_field = cx.new(|cx| {
            TextField::new("sftp-search-content", cx)
                .placeholder("Optional text inside files (<= 512 KiB, UTF-8 only)")
                .with_max_chars(256)
        });
        let name_sub = cx.subscribe(&name_field, |this, _, ev: &FieldEvent, cx| match ev {
            FieldEvent::Submit => this.start_search(cx),
            FieldEvent::Cancel => this.close(cx),
            FieldEvent::Changed => cx.notify(),
        });
        let content_sub = cx.subscribe(&content_field, |this, _, ev: &FieldEvent, cx| match ev {
            FieldEvent::Submit => this.start_search(cx),
            FieldEvent::Cancel => this.close(cx),
            FieldEvent::Changed => cx.notify(),
        });
        Self {
            root,
            root_display,
            client,
            name_field,
            content_field,
            _name_sub: name_sub,
            _content_sub: content_sub,
            include_hidden: true,
            searching: false,
            cancel_token: None,
            search_gen: 0,
            hits: Vec::new(),
            status: "Enter a filename pattern or text to search recursively over SFTP.".into(),
            error: None,
            focus: cx.focus_handle(),
            did_focus: false,
        }
    }

    fn cancel_in_flight(&mut self) {
        if let Some(tok) = self.cancel_token.take() {
            tok.cancel();
        }
        self.searching = false;
    }

    fn start_search(&mut self, cx: &mut Context<Self>) {
        let name_q = self.name_field.read(cx).text().trim().to_string();
        let content_q = self.content_field.read(cx).text().trim().to_string();
        if !can_start_search(&name_q, &content_q) {
            self.error = Some("Enter a filename pattern or content query.".into());
            cx.notify();
            return;
        }
        self.cancel_in_flight();
        self.search_gen += 1;
        let run_gen = self.search_gen;
        let tok = CancellationToken::new();
        self.cancel_token = Some(tok.clone());
        self.searching = true;
        self.hits.clear();
        self.error = None;
        self.status = "Searching over SFTP...".into();
        cx.notify();

        let opts = SearchOptions {
            query: name_q,
            content_query: (!content_q.is_empty()).then_some(content_q),
            max_depth: DEFAULT_MAX_DEPTH,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_matches: DEFAULT_MAX_MATCHES,
            include_hidden: self.include_hidden,
        };
        let client = self.client.clone();
        let root = self.root.clone();
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<SearchHit>();
        let tx = Arc::new(tx);

        let tx_bg = tx.clone();
        let Ok(job) = nekoterm_core::ssh::runtime::spawn(async move {
            search_remote(&client, root, opts, tok, move |hit| {
                let _ = tx_bg.unbounded_send(hit.clone());
            })
            .await
        }) else {
            self.searching = false;
            self.cancel_token = None;
            self.error = Some("Background SSH runtime is unavailable.".into());
            cx.notify();
            return;
        };
        drop(tx);

        cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            while let Some(hit) = rx.next().await {
                let ok = this.update(cx, |d, cx| {
                    if d.search_gen == run_gen {
                        d.hits.push(hit);
                        d.status = format!(
                            "Searching... ({} match{})",
                            d.hits.len(),
                            if d.hits.len() == 1 { "" } else { "es" }
                        );
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    return;
                }
            }
            let res = cx.background_spawn(job).await;
            let _ = this.update(cx, |d, cx| {
                if d.search_gen != run_gen {
                    return;
                }
                d.searching = false;
                d.cancel_token = None;
                match res {
                    Ok(Ok(rep)) => {
                        d.hits = rep.hits.clone();
                        d.status = format_search_summary(&rep);
                    }
                    Ok(Err(e)) => {
                        d.error = Some(format!("Search failed: {e}"));
                        d.status = "Search stopped with an error.".into();
                    }
                    Err(_) => {
                        d.status = "Search cancelled.".into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.cancel_in_flight();
        cx.emit(RemoteSearchEvent::Cancel);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            if self.searching {
                self.cancel_in_flight();
                self.status = "Search cancelled.".into();
                cx.notify();
            } else {
                self.close(cx);
            }
            cx.stop_propagation();
        }
    }
}

impl Render for RemoteSearchDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.did_focus {
            self.did_focus = true;
            let f = self.name_field.clone();
            f.update(cx, |f, cx| {
                f.select_all(cx);
                f.focus(window);
            });
        }
        let p = palette::current(cx);
        self.name_field.update(cx, |f, _| f.set_palette(p));
        self.content_field.update(cx, |f, _| f.set_palette(p));

        let can_run = can_start_search(
            self.name_field.read(cx).text(),
            self.content_field.read(cx).text(),
        );

        let mut list = div()
            .id("sftp-search-results")
            .vbox()
            .gap(px(2.0))
            .max_h(px(260.0))
            .overflow_y_scroll()
            .border_1()
            .border_color(hsla(p.border))
            .rounded(px(R_CONTROL))
            .bg(hsla(p.bg))
            .p(px(4.0));

        if self.hits.is_empty() {
            list = list.child(
                div()
                    .px(px(6.0))
                    .py(px(12.0))
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(if self.searching {
                        "Scanning remote directories..."
                    } else {
                        "No matches yet."
                    }),
            );
        } else {
            let root = self.root.clone();
            for (idx, hit) in self.hits.iter().take(200).enumerate() {
                let shown = format_hit_path(&root, hit);
                let meta = match hit.size {
                    Some(sz) => format!("{} \u{00B7} {}", kind_label(hit.kind), format_size(sz)),
                    None => kind_label(hit.kind).to_string(),
                };
                let snippet = hit
                    .matched_line
                    .as_ref()
                    .map(|(ln, txt)| format!("L{ln}: {}", display_text(txt, 120)));
                let parent = hit.parent.clone();
                let name = hit.name.clone();
                let hover = p.hover;
                let mut row = div()
                    .id(("sftp-hit", idx))
                    .vbox()
                    .gap(px(2.0))
                    .px(px(6.0))
                    .py(px(4.0))
                    .rounded(px(R_CONTROL))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(hover)))
                    .on_click(cx.listener(move |this, _e, _w, cx| {
                        this.cancel_in_flight();
                        cx.emit(RemoteSearchEvent::Select {
                            parent: parent.clone(),
                            name: name.clone(),
                        });
                    }))
                    .child(
                        div()
                            .hbox_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .min_w(px(0.0))
                                    .flex_1()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(T_SMALL))
                                    .text_color(hsla(p.text))
                                    .child(shown),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(T_CAPTION))
                                    .text_color(hsla(p.text_dim))
                                    .child(meta),
                            ),
                    );
                if let Some(sn) = snippet {
                    row = row.child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.accent_fg))
                            .child(sn),
                    );
                }
                list = list.child(row);
            }
            if self.hits.len() > 200 {
                list = list.child(
                    div()
                        .px(px(6.0))
                        .py(px(4.0))
                        .text_size(px(T_CAPTION))
                        .text_color(hsla(p.text_dim))
                        .child(format!(
                            "Showing first 200 of {} matches. Refine your query to narrow results.",
                            self.hits.len()
                        )),
                );
            }
        }

        let mut body = div()
            .vbox()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(format!("Folder: {}", self.root_display)),
            )
            .child(
                div()
                    .vbox()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child("Filename pattern"),
                    )
                    .child(self.name_field.clone()),
            )
            .child(
                div()
                    .vbox()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(T_CAPTION))
                            .text_color(hsla(p.text_dim))
                            .child("Text inside files (optional)"),
                    )
                    .child(self.content_field.clone()),
            )
            .child(checkbox(
                "sftp-search-hidden",
                "Include hidden files and folders",
                self.include_hidden,
                !self.searching,
                &p,
                cx.listener(|this, _e, _w, cx| {
                    this.include_hidden = !this.include_hidden;
                    cx.notify();
                }),
            ))
            .child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(if self.error.is_some() {
                        p.danger
                    } else {
                        p.text_dim
                    }))
                    .child(self.error.clone().unwrap_or_else(|| self.status.clone())),
            )
            .child(list);

        let _ = &mut body;

        let mut footer = dialog_footer();
        if self.searching {
            footer = footer.child(
                Btn::secondary("sftp-search-stop", "Stop", &p).on(cx.listener(
                    |this, _e, _w, cx| {
                        this.cancel_in_flight();
                        this.status = "Search cancelled.".into();
                        cx.notify();
                    },
                )),
            );
        }
        footer = footer
            .child(
                Btn::secondary("sftp-search-close", "Close", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.close(cx))),
            )
            .child(
                Btn::primary("sftp-search-go", "Search", &p)
                    .enabled(can_run && !self.searching)
                    .on(cx.listener(|this, _e, _w, cx| this.start_search(cx))),
            );

        dialog_root("sftp-search-dialog", &self.focus, cx.listener(Self::on_key)).child(
            modal_frame(
                &p,
                window,
                "Search remote folder",
                560.0,
                body.into_any_element(),
                Some(footer.into_any_element()),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_core::ssh::sftp::FileType;

    #[test]
    fn search_query_validation_and_hit_path_formatting() {
        assert!(!can_start_search("", ""));
        assert!(!can_start_search("   ", "  "));
        assert!(can_start_search("*.rs", ""));
        assert!(can_start_search("", "timeout"));

        let root = RemotePath::new("/var/www");
        let hit = SearchHit {
            parent: RemotePath::new("/var/www/app"),
            name: b"config.toml".to_vec(),
            kind: FileType::File,
            size: Some(42),
            mtime: None,
            matched_line: Some((3, "port = 8080".into())),
        };
        assert_eq!(format_hit_path(&root, &hit), "app/config.toml");

        let rep = SearchReport {
            hits: vec![hit],
            scanned_entries: 12,
            truncated_by_entries: true,
            ..Default::default()
        };
        let s = format_search_summary(&rep);
        assert!(s.contains("1 match") && s.contains("12 entries"), "{s}");
    }
}
