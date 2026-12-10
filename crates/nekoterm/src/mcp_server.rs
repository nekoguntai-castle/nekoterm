//! Headless, read-only stdio MCP server backed by [`nekoterm_store::Store`].
//!
//! Security posture:
//! * Exposes strictly non-secret metadata (`list_bookmarks`, `search_bookmarks`, `list_profiles`,
//!   `list_quick_commands`: name, description and the Enter flag, never the command text, which
//!   the store treats as possibly holding a secret).
//! * NEVER touches the password vault, OS keychain, private key paths, proxy commands, or
//!   bookmark `extra`/`overrides`.
//! * Logs diagnostics only to `stderr`; `stdout` is strictly line-delimited JSON-RPC 2.0.

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter};
use std::process::ExitCode;

use nekoterm_core::mcp::{McpBookmark, McpDataSource, McpProfile, McpQuickCommand, McpServer};
use nekoterm_store::{Bookmark, Session, Store};

pub struct StoreDataSource {
    store: Store,
}

impl StoreDataSource {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    fn group_map(&self) -> HashMap<String, String> {
        self.store
            .list_groups()
            .unwrap_or_default()
            .into_iter()
            .map(|g| (g.id, g.name))
            .collect()
    }

    fn scrub_bookmark(b: &Bookmark, groups: &HashMap<String, String>) -> McpBookmark {
        let port = match &b.session {
            Session::Ssh(s) => Some(s.port),
            Session::Telnet(t) => Some(t.port),
            Session::Rdp(r) => Some(r.port),
            Session::Vnc(v) => Some(v.port),
            Session::Local(_) | Session::Serial(_) | Session::Unknown(_) => None,
        };
        let group = b.group_id.as_ref().and_then(|id| groups.get(id).cloned());
        McpBookmark {
            id: b.id.clone(),
            title: b.title.clone(),
            protocol: b.session.kind_str(),
            host: b.session.host().to_string(),
            port,
            user: b.session.username().to_string(),
            group,
            tags: b.tags.clone(),
        }
    }
}

impl McpDataSource for StoreDataSource {
    fn list_bookmarks(&self) -> Result<Vec<McpBookmark>, String> {
        let groups = self.group_map();
        let list = self.store.list_bookmarks().map_err(|e| e.to_string())?;
        Ok(list
            .iter()
            .map(|b| Self::scrub_bookmark(b, &groups))
            .collect())
    }

    fn search_bookmarks(&self, query: &str) -> Result<Vec<McpBookmark>, String> {
        let groups = self.group_map();
        let q = query.trim().to_lowercase();
        let list = self.store.list_bookmarks().map_err(|e| e.to_string())?;
        Ok(list
            .iter()
            .filter(|b| {
                if q.is_empty() {
                    return true;
                }
                let group_name = b
                    .group_id
                    .as_ref()
                    .and_then(|id| groups.get(id))
                    .map(String::as_str)
                    .unwrap_or("");
                b.title.to_lowercase().contains(&q)
                    || b.session.host().to_lowercase().contains(&q)
                    || b.session.username().to_lowercase().contains(&q)
                    || b.session.kind_str().to_lowercase().contains(&q)
                    || group_name.to_lowercase().contains(&q)
                    || b.tags.iter().any(|t| t.to_lowercase().contains(&q))
            })
            .map(|b| Self::scrub_bookmark(b, &groups))
            .collect())
    }

    fn list_profiles(&self) -> Result<Vec<McpProfile>, String> {
        let list = self.store.list_profiles().map_err(|e| e.to_string())?;
        Ok(list
            .into_iter()
            .map(|p| McpProfile {
                id: p.id,
                name: p.name,
                theme_id: p
                    .values
                    .get("theme_id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                font_family: p
                    .values
                    .get("font_family")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                font_size: p
                    .values
                    .get("font_size")
                    .and_then(|v| v.as_f64())
                    .map(|n| n as f32),
            })
            .collect())
    }

    fn list_quick_commands(&self) -> Result<Vec<McpQuickCommand>, String> {
        let list = self
            .store
            .list_quick_commands()
            .map_err(|e| e.to_string())?;
        Ok(list
            .into_iter()
            .map(|q| McpQuickCommand {
                id: q.id,
                name: q.name,
                description: q.description,
                press_enter: q.enter,
            })
            .collect())
    }
}

/// Entry point for `nekoterm --mcp`: opens the store and serves stdio JSON-RPC 2.0.
pub fn run_stdio() -> ExitCode {
    let dir = match nekoterm_store::default_data_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("nekoterm --mcp: could not locate data directory: {e}");
            return ExitCode::FAILURE;
        }
    };
    let store = match Store::open_in_dir(&dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("nekoterm --mcp: could not open store: {e}");
            return ExitCode::FAILURE;
        }
    };
    let srv = McpServer::new(StoreDataSource::new(store));
    let stdin = io::stdin();
    let stdout = io::stdout();
    if let Err(e) = srv.serve_stdio(BufReader::new(stdin.lock()), BufWriter::new(stdout.lock())) {
        eprintln!("nekoterm --mcp: stdio error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use nekoterm_store::{Bookmark, SecretKey, SecretString, Session};

    #[test]
    fn store_data_source_scrubs_secrets_and_private_key_paths() {
        let store = Store::open_in_memory().unwrap();
        let vault = store
            .vault()
            .with_params(nekoterm_store::crypto::KdfParams::weak_for_tests());
        vault.init("master-pw-1234").unwrap();

        let grp = store.create_group("Ops", None).unwrap();
        let mut bm = Bookmark::ssh("Bastion", "bastion.example.invalid", "ops");
        bm.group_id = Some(grp.id.clone());
        bm.tags = vec!["prod".into()];
        if let Session::Ssh(ref mut ssh) = bm.session {
            ssh.port = 2222;
            ssh.key_path = Some("/home/owner/.ssh/secret_id_ed25519".into());
            ssh.startup_input = Some("echo super-secret-startup".into());
        } else {
            panic!("expected ssh");
        }
        let bm = store.create_bookmark(bm).unwrap();
        store
            .save_secret(
                &vault,
                &SecretKey::password(&bm.id),
                &SecretString::new("hunter2-ssh-pw"),
                None,
            )
            .unwrap();
        // Lock the vault to prove MCP server works with a locked vault and never reads secrets.
        vault.lock();

        let ds = StoreDataSource::new(store);
        let list = ds.list_bookmarks().unwrap();
        assert_eq!(list.len(), 1);
        let item = &list[0];
        assert_eq!(item.title, "Bastion");
        assert_eq!(item.protocol, "ssh");
        assert_eq!(item.host, "bastion.example.invalid");
        assert_eq!(item.port, Some(2222));
        assert_eq!(item.user, "ops");
        assert_eq!(item.group.as_deref(), Some("Ops"));
        assert_eq!(item.tags, vec!["prod".to_string()]);

        let json = serde_json::to_string(&list).unwrap();
        assert!(!json.contains("hunter2-ssh-pw"));
        assert!(!json.contains("secret_id_ed25519"));
        assert!(!json.contains("super-secret-startup"));

        let hits = ds.search_bookmarks("ops").unwrap();
        assert_eq!(hits.len(), 1);
        assert!(ds.search_bookmarks("nonexistent").unwrap().is_empty());
    }

    #[test]
    fn quick_command_text_never_leaves_over_mcp() {
        let store = Store::open_in_memory().unwrap();
        store
            .create_quick_command(&nekoterm_store::QuickCommandInput {
                name: "Deploy".into(),
                text: "echo hunter2-token".into(),
                enter: true,
                description: "Runs the deploy".into(),
                ..Default::default()
            })
            .unwrap();
        let srv = McpServer::new(StoreDataSource::new(store));
        let reply = srv
            .handle_message(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_quick_commands","arguments":{}}}"#,
            )
            .unwrap();
        assert!(!reply.contains("hunter2-token"), "{reply}");
        assert!(reply.contains("Deploy"));
        assert!(reply.contains("Runs the deploy"));
    }
}
