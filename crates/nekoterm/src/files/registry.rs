//! The app-wide registry of remote edit sessions: which file browser edits which remote file.
//!
//! Each browser has its own edit manager, so two browsers (two windows, or two panes) of one
//! server could edit the same remote file. The second one would then see the first one's upload
//! as "changed on the server". A claim is taken when an edit starts and kept as long as the
//! edit lives (a download under way, or a running session), so the second edit is refused and
//! the message names the browser that has the file.

use nekoterm_core::ssh::sftp::RemotePath;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// One edit manager's identity in the registry.
pub type OwnerId = u64;

/// A new owner id (unique in the process).
pub fn next_owner() -> OwnerId {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The server a connection belongs to: `host:port` of `user@host:port`, lowercase. Another user
/// on the same server edits the same files, so the user is not part of it. With no known
/// connection (not yet attached) the browser's host label stands in.
pub fn server_key(connection: &str, host_label: &str) -> String {
    let c = connection.trim();
    let server = c.rsplit_once('@').map_or(c, |(_, s)| s);
    if server.is_empty() {
        host_label.trim().to_lowercase()
    } else {
        server.to_lowercase()
    }
}

/// What a refused claim says about the browser that holds the file.
pub fn already_editing_text(file: &str, holder: &str) -> String {
    format!(
        "{file} is already being edited from another file browser ({holder}). Stop that edit first."
    )
}

#[derive(Debug)]
struct Claim {
    owner: OwnerId,
    server: String,
    path: RemotePath,
    holder: String,
}

/// The claims, one per (server, remote path).
#[derive(Debug, Default)]
pub struct Registry {
    claims: Vec<Claim>,
}

impl Registry {
    /// Take the claim for `owner`. `Err(holder)` names the browser that has it already. A claim
    /// the owner already has stays as it is.
    pub fn claim(
        &mut self,
        owner: OwnerId,
        server: &str,
        path: &RemotePath,
        holder: &str,
    ) -> Result<(), String> {
        if let Some(c) = self
            .claims
            .iter()
            .find(|c| c.server == server && &c.path == path)
        {
            return if c.owner == owner {
                Ok(())
            } else {
                Err(c.holder.clone())
            };
        }
        self.claims.push(Claim {
            owner,
            server: server.to_string(),
            path: path.clone(),
            holder: holder.to_string(),
        });
        Ok(())
    }

    /// The browser `owner` is now called `holder` (its bookmark was renamed, or it learned the
    /// connection): what another browser's refusal says follows it (audit 5 B8).
    pub fn relabel(&mut self, owner: OwnerId, holder: &str) {
        for c in self.claims.iter_mut().filter(|c| c.owner == owner) {
            c.holder = holder.to_string();
        }
    }

    /// Give up the claim of `owner` on `path` (any server: an owner has one per path).
    pub fn release(&mut self, owner: OwnerId, path: &RemotePath) {
        self.claims
            .retain(|c| !(c.owner == owner && &c.path == path));
    }

    /// Give up every claim of `owner`.
    pub fn release_owner(&mut self, owner: OwnerId) {
        self.claims.retain(|c| c.owner != owner);
    }

    /// How many files are claimed (all owners).
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.claims.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.claims.is_empty()
    }
}

/// The registry as the browsers share it: one per app (a gpui global), one per manager when a
/// manager is made alone (tests).
#[derive(Clone, Default)]
pub struct SharedRegistry(Arc<Mutex<Registry>>);

impl gpui::Global for SharedRegistry {}

impl SharedRegistry {
    pub fn with<R>(&self, f: impl FnOnce(&mut Registry) -> R) -> R {
        // A panic while holding the lock leaves plain data: carry on with it.
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut g)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> RemotePath {
        RemotePath::from(s)
    }

    #[test]
    fn a_second_owner_is_refused_and_told_who_has_the_file() {
        let mut r = Registry::default();
        assert!(r.claim(1, "srv:22", &p("/etc/a"), "Web box").is_ok());
        assert_eq!(
            r.claim(2, "srv:22", &p("/etc/a"), "Other"),
            Err("Web box".to_string())
        );
        // the same owner again, other files, and other servers are fine
        assert!(r.claim(1, "srv:22", &p("/etc/a"), "Web box").is_ok());
        assert!(r.claim(2, "srv:22", &p("/etc/b"), "Other").is_ok());
        assert!(r.claim(2, "srv2:22", &p("/etc/a"), "Other").is_ok());
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn a_refusal_names_the_holder_as_it_is_called_now() {
        let mut r = Registry::default();
        r.claim(1, "srv:22", &p("/etc/a"), "Old name").unwrap();
        r.claim(1, "srv:22", &p("/etc/b"), "Old name").unwrap();
        r.claim(3, "srv:22", &p("/etc/c"), "Third").unwrap();
        r.relabel(1, "New name");
        assert_eq!(
            r.claim(2, "srv:22", &p("/etc/a"), "Other"),
            Err("New name".to_string())
        );
        assert_eq!(
            r.claim(2, "srv:22", &p("/etc/b"), "Other"),
            Err("New name".to_string())
        );
        // Another owner's claim keeps its own label.
        assert_eq!(
            r.claim(2, "srv:22", &p("/etc/c"), "Other"),
            Err("Third".to_string())
        );
    }

    #[test]
    fn releasing_lets_the_next_owner_in() {
        let mut r = Registry::default();
        r.claim(1, "srv:22", &p("/etc/a"), "Web box").unwrap();
        r.claim(1, "srv:22", &p("/etc/b"), "Web box").unwrap();
        r.release(1, &p("/etc/a"));
        assert!(r.claim(2, "srv:22", &p("/etc/a"), "Other").is_ok());
        assert!(r.claim(2, "srv:22", &p("/etc/b"), "Other").is_err());
        r.release_owner(1);
        assert!(r.claim(2, "srv:22", &p("/etc/b"), "Other").is_ok());
        // releasing what is not held changes nothing
        r.release(9, &p("/etc/b"));
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn the_server_key_ignores_the_user_and_the_case() {
        assert_eq!(server_key("root@Web.example:22", "x"), "web.example:22");
        assert_eq!(server_key("amy@web.example:22", "x"), "web.example:22");
        assert_eq!(server_key("web.example:22", "x"), "web.example:22");
        assert_eq!(server_key("", " Label "), "label");
        assert_eq!(server_key("amy@", "Label"), "label");
    }

    #[test]
    fn the_refusal_names_the_file_and_the_holder() {
        let t = already_editing_text("notes.txt", "Web box");
        assert!(t.contains("notes.txt") && t.contains("Web box"), "{t}");
    }
}
