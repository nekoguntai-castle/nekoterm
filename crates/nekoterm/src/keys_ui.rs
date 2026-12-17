//! The SSH key list (`DialogKind::Keys`, opened from Settings > Security): private key files and
//! the keys the SSH agent offers, read-only, each with a Copy public key button.
//!
//! The files are read and the agent is asked when the dialog opens, off the UI thread, never
//! earlier. Nothing is decrypted. Every text from a file or the agent (paths, comments) is
//! neutralised with [`display_text`] before it is drawn.

use crate::app::{AppRequest, with_store};
use crate::ui::display::display_text;
use crate::ui::flex::LayoutExt;
use crate::ui::modal::{ModalKey, dialog_key, dialog_root, modal_frame};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::scale::T_SMALL;
use crate::ui::toast::ToastLevel;
use crate::ui::widgets::{Btn, message};
use gpui::{
    AnyElement, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled, Window, div, px,
};
use nekoterm_core::ssh::key_list::{AgentKeys, KeyEntry, KeySource};
use nekoterm_store::model::{Bookmark, JumpHost, Session};

const DIALOG_W: f32 = 760.0;
const LIST_MAX_H: f32 = 420.0;

/// Everything the list shows.
#[derive(Debug, Clone)]
pub(crate) struct KeyListData {
    pub files: Vec<KeyEntry>,
    /// The agent's keys, or one line saying why the agent could not be asked.
    pub agent: Result<AgentKeys, String>,
}

/// The state of the list.
#[derive(Debug, Default)]
pub(crate) enum KeyListState {
    #[default]
    Loading,
    Loaded(KeyListData),
    /// The store could not be reached, so there was nothing to read the bookmarks from.
    Failed,
}

/// The key files saved bookmarks point at (the key file of the bookmark and of its inline jump
/// hosts), in bookmark order, empty paths left out.
pub(crate) fn referenced_key_paths(bookmarks: &[Bookmark]) -> Vec<String> {
    let mut out = Vec::new();
    for b in bookmarks {
        if let Session::Ssh(s) = &b.session {
            out.extend(s.key_path.iter().cloned());
            for h in &s.jump_chain {
                if let JumpHost::Inline(h) = h {
                    out.extend(h.key_path.clone());
                }
            }
        }
    }
    out.retain(|p| !p.trim().is_empty());
    out
}

/// Blocking: read the key files and ask the agent.
pub(crate) fn gather(referenced: &[String]) -> KeyListData {
    let files = nekoterm_core::ssh::key_list::list_key_files(
        nekoterm_core::platform::ssh_dir().as_deref(),
        referenced,
    );
    let agent = match nekoterm_core::ssh::runtime::handle() {
        Ok(h) => h.block_on(nekoterm_core::ssh::key_list::list_agent_keys()),
        Err(e) => Err(e.to_string()),
    };
    KeyListData { files, agent }
}

/// The first line of a row: the file (as the path is stored) or the agent.
pub(crate) fn row_title(e: &KeyEntry) -> String {
    match &e.source {
        KeySource::File(p) => p.display().to_string(),
        KeySource::Agent if e.comment.is_empty() => "Key in the SSH agent".to_string(),
        KeySource::Agent => e.comment.clone(),
    }
}

/// The second line: type, size, fingerprint (as `ssh-keygen -lf` writes it), comment and whether
/// a passphrase protects the file.
pub(crate) fn row_detail(e: &KeyEntry) -> String {
    let mut parts: Vec<String> = Vec::new();
    match &e.fingerprint {
        Some(fp) => {
            let kind = match e.bits {
                Some(b) => format!("{} {b}", e.kind),
                None => e.kind.clone(),
            };
            parts.push(kind);
            parts.push(fp.clone());
        }
        None => parts.push(
            "Fingerprint not shown: the key is encrypted and has no .pub file next to it".into(),
        ),
    }
    if matches!(e.source, KeySource::File(_)) && !e.comment.is_empty() {
        parts.push(e.comment.clone());
    }
    match e.passphrase {
        Some(true) => parts.push("passphrase set".into()),
        Some(false) => parts.push("no passphrase".into()),
        None => {}
    }
    parts.join("  \u{b7}  ")
}

/// The line under "Keys on this computer" when there is nothing to list.
pub(crate) fn files_empty_text() -> &'static str {
    "No private key files found in your .ssh folder or in your bookmarks."
}

/// The line for the agent part: the reason it could not be asked, or that it holds nothing.
pub(crate) fn agent_note(agent: &Result<AgentKeys, String>) -> Option<String> {
    match agent {
        Ok(k) if k.keys.is_empty() => Some("The SSH agent has no keys loaded.".into()),
        Ok(k) if k.more > 0 => Some(format!("and {} more in the SSH agent", k.more)),
        Ok(_) => None,
        Err(why) => Some(format!("No SSH agent to ask ({why}).")),
    }
}

/// The state once a read is done: `None` is a store that could not be reached.
pub(crate) fn state_after_read(read: Option<KeyListData>) -> KeyListState {
    match read {
        Some(d) => KeyListState::Loaded(d),
        None => KeyListState::Failed,
    }
}

pub struct KeysDialog {
    state: KeyListState,
    focus: FocusHandle,
}

impl EventEmitter<AppRequest> for KeysDialog {}

impl Focusable for KeysDialog {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl KeysDialog {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut d = Self {
            state: KeyListState::Loading,
            focus: cx.focus_handle(),
        };
        d.load(cx);
        d
    }

    /// Read the key files and ask the agent, off the UI thread.
    fn load(&mut self, cx: &mut Context<Self>) {
        with_store(
            cx,
            move |svc| {
                let referenced = svc
                    .store()
                    .list_bookmarks()
                    .map(|b| referenced_key_paths(&b))
                    .unwrap_or_default();
                gather(&referenced)
            },
            move |this, r, cx| {
                this.state = state_after_read(r);
                cx.notify();
            },
        );
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if dialog_key(ev, window, cx) == Some(ModalKey::Cancel) {
            cx.emit(AppRequest::CloseDialog);
            cx.stop_propagation();
        }
    }

    fn section(
        &self,
        title: &str,
        entries: &[KeyEntry],
        first_id: usize,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut col = div()
            .vbox()
            .gap(px(6.0))
            .child(div().text_color(hsla(p.text)).child(title.to_string()));
        for (i, e) in entries.iter().enumerate() {
            let mut row = div().flex_items_center().gap(px(8.0)).child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .vbox()
                    .child(
                        div()
                            .truncate()
                            .text_color(hsla(p.text))
                            .child(display_text(&row_title(e), 100)),
                    )
                    .child(
                        div()
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text_dim))
                            .child(display_text(&row_detail(e), 200)),
                    ),
            );
            if let Some(line) = e.public_line.clone() {
                row = row.child(
                    Btn::secondary(("copy-pubkey", first_id + i), "Copy public key", p).on(cx
                        .listener(move |_this, _e, _w, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(line.clone()));
                            cx.emit(AppRequest::Toast(
                                ToastLevel::Info,
                                "Public key copied.".into(),
                            ));
                        })),
                );
            }
            col = col.child(row);
        }
        col
    }
}

impl Render for KeysDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let mut body = div().vbox().gap(px(10.0));
        match &self.state {
            KeyListState::Loading => {
                body = body.child(message("Looking for keys...", p.text_dim));
            }
            KeyListState::Failed => {
                body = body.child(message("Could not read the key list.", p.danger));
            }
            KeyListState::Loaded(data) => {
                let data = data.clone();
                if data.files.is_empty() {
                    body = body.child(message(files_empty_text(), p.text_dim));
                } else {
                    body = body.child(self.section("Key files", &data.files, 0, &p, cx));
                }
                if let Ok(agent) = &data.agent
                    && !agent.keys.is_empty()
                {
                    body = body.child(self.section(
                        "Keys in the SSH agent",
                        &agent.keys,
                        data.files.len(),
                        &p,
                        cx,
                    ));
                }
                if let Some(note) = agent_note(&data.agent) {
                    body = body.child(message(note, p.text_dim));
                }
            }
        }
        let scroll: AnyElement = div()
            .id("keys-list")
            .max_h(px(LIST_MAX_H))
            .overflow_y_scroll()
            .child(body)
            .into_any_element();
        let footer = Btn::primary("keys-close", "Close", &p)
            .on(cx.listener(|_t, _e, _w, cx| cx.emit(AppRequest::CloseDialog)))
            .into_any_element();
        dialog_root("keys-dialog", &self.focus, cx.listener(Self::on_key)).child(modal_frame(
            &p,
            window,
            "SSH keys",
            DIALOG_W,
            scroll,
            Some(footer),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::model::{InlineHost, SshSession};
    use std::path::PathBuf;

    fn file_entry(fp: Option<&str>, pass: Option<bool>, comment: &str) -> KeyEntry {
        KeyEntry {
            source: KeySource::File(PathBuf::from("/home/u/.ssh/id_ed25519")),
            kind: "ED25519".into(),
            bits: Some(256),
            fingerprint: fp.map(str::to_string),
            comment: comment.into(),
            passphrase: pass,
            public_line: fp.map(|_| "ssh-ed25519 AAAA".into()),
        }
    }

    #[test]
    fn a_row_shows_type_bits_fingerprint_comment_and_passphrase() {
        let e = file_entry(Some("SHA256:abc"), Some(true), "me@host");
        assert_eq!(
            row_detail(&e),
            "ED25519 256  \u{b7}  SHA256:abc  \u{b7}  me@host  \u{b7}  passphrase set"
        );
        let e = file_entry(Some("SHA256:abc"), Some(false), "");
        assert_eq!(
            row_detail(&e),
            "ED25519 256  \u{b7}  SHA256:abc  \u{b7}  no passphrase"
        );
    }

    #[test]
    fn a_key_without_a_public_part_says_why_there_is_no_fingerprint() {
        let e = file_entry(None, Some(true), "");
        let d = row_detail(&e);
        assert!(d.contains("encrypted") && d.contains(".pub"), "{d}");
        assert!(d.ends_with("passphrase set"), "{d}");
    }

    #[test]
    fn an_agent_row_is_named_by_its_comment_and_has_no_passphrase_part() {
        let mut e = file_entry(Some("SHA256:abc"), None, "work laptop");
        e.source = KeySource::Agent;
        assert_eq!(row_title(&e), "work laptop");
        assert_eq!(row_detail(&e), "ED25519 256  \u{b7}  SHA256:abc");
        e.comment.clear();
        assert_eq!(row_title(&e), "Key in the SSH agent");
    }

    #[test]
    fn a_store_that_cannot_be_reached_is_a_failed_state_not_a_list_that_never_arrives() {
        assert!(matches!(state_after_read(None), KeyListState::Failed));
        let d = KeyListData {
            files: vec![],
            agent: Err("x".into()),
        };
        assert!(matches!(state_after_read(Some(d)), KeyListState::Loaded(_)));
    }

    #[test]
    fn the_agent_note_covers_an_empty_agent_and_a_missing_one() {
        assert_eq!(
            agent_note(&Ok(AgentKeys {
                keys: vec![file_entry(Some("x"), None, "")],
                more: 0
            })),
            None
        );
        assert_eq!(
            agent_note(&Ok(AgentKeys {
                keys: vec![],
                more: 0
            }))
            .as_deref(),
            Some("The SSH agent has no keys loaded.")
        );
        assert_eq!(
            agent_note(&Ok(AgentKeys {
                keys: vec![file_entry(Some("x"), None, "")],
                more: 5
            }))
            .as_deref(),
            Some("and 5 more in the SSH agent")
        );
        let n = agent_note(&Err("agent: none running (Pageant)".into())).expect("note");
        assert!(n.starts_with("No SSH agent to ask"), "{n}");
    }

    #[test]
    fn bookmark_key_files_and_jump_host_key_files_are_collected() {
        let direct = SshSession {
            key_path: Some("~/keys/a".into()),
            jump_chain: vec![JumpHost::Inline(InlineHost {
                key_path: Some("~/keys/jump".into()),
                ..serde_json::from_str(r#"{"host":"j"}"#).expect("inline host")
            })],
            ..Default::default()
        };
        let mut b1 = Bookmark::new("a", Session::Local(Default::default()));
        b1.session = Session::Ssh(direct);
        let blank = SshSession {
            key_path: Some("  ".into()),
            ..Default::default()
        };
        let mut b2 = Bookmark::new("b", Session::Local(Default::default()));
        b2.session = Session::Ssh(blank);
        assert_eq!(
            referenced_key_paths(&[b1, b2]),
            vec!["~/keys/a".to_string(), "~/keys/jump".to_string()]
        );
    }
}
