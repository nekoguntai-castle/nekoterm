//! The read-only key list on the Security page: what is gathered and how each row reads.
//! Gathering runs off the UI thread; the row texts are pure so they can be tested.

use nekoterm_core::ssh::key_list::{KeyEntry, KeySource};
use nekoterm_store::model::{Bookmark, JumpHost, Session};

/// Everything the list shows.
#[derive(Debug, Clone)]
pub(super) struct KeyListData {
    pub files: Vec<KeyEntry>,
    /// The agent's keys, or one line saying why the agent could not be asked.
    pub agent: Result<Vec<KeyEntry>, String>,
}

/// The state of the list on the page.
#[derive(Debug, Default)]
pub(super) enum KeyListState {
    #[default]
    NotLoaded,
    Loading,
    Loaded(KeyListData),
}

/// The key files saved bookmarks point at (the key file of the bookmark and of its inline jump
/// hosts), in bookmark order, empty paths left out.
pub(super) fn referenced_key_paths(bookmarks: &[Bookmark]) -> Vec<String> {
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
pub(super) fn gather(referenced: &[String]) -> KeyListData {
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
pub(super) fn row_title(e: &KeyEntry) -> String {
    match &e.source {
        KeySource::File(p) => p.display().to_string(),
        KeySource::Agent if e.comment.is_empty() => "Key in the SSH agent".to_string(),
        KeySource::Agent => e.comment.clone(),
    }
}

/// The second line: type, size, fingerprint (as `ssh-keygen -lf` writes it), comment and whether
/// a passphrase protects the file.
pub(super) fn row_detail(e: &KeyEntry) -> String {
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
pub(super) fn files_empty_text() -> &'static str {
    "No private key files found in your .ssh folder or in your bookmarks."
}

/// The line for the agent part: the reason it could not be asked, or that it holds nothing.
pub(super) fn agent_note(agent: &Result<Vec<KeyEntry>, String>) -> Option<String> {
    match agent {
        Ok(k) if k.is_empty() => Some("The SSH agent has no keys loaded.".into()),
        Ok(_) => None,
        Err(why) => Some(format!("No SSH agent to ask ({why}).")),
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
    fn the_agent_note_covers_an_empty_agent_and_a_missing_one() {
        assert_eq!(agent_note(&Ok(vec![file_entry(Some("x"), None, "")])), None);
        assert_eq!(
            agent_note(&Ok(vec![])).as_deref(),
            Some("The SSH agent has no keys loaded.")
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
