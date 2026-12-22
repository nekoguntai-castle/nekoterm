//! Headless stdio MCP server backed by [`nekoterm_store::Store`] and the optional live IPC bridge
//! to a running NekoTerm window.
//!
//! Security posture:
//! * Offline metadata tools (`list_bookmarks`, `search_bookmarks`, `list_profiles`,
//!   `list_quick_commands`) expose strictly non-secret metadata and NEVER touch the password vault,
//!   OS keychain, private key paths, proxy commands, or bookmark `extra`/`overrides`.
//! * When the user enables the machine-local Live MCP bridge (`ui.mcp_bridge_mode = "read"`),
//!   connects over the authenticated local bridge (`nekoterm_ipc::mcp_bridge`) to expose
//!   `list_panes`, `read_pane_output`, and `read_last_command` on non-Private tabs.
//! * Gracefully falls back to offline metadata whenever no GUI window is running or the bridge is
//!   disabled/disconnected, emitting `notifications/tools/list_changed` cleanly via a single
//!   serialized stdout writer.
//! * Logs diagnostics only to `stderr`; `stdout` is strictly line-delimited JSON-RPC 2.0.

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use nekoterm_core::mcp::{
    McpBookmark, McpBridgeMode, McpBridgeStatus, McpDataSource, McpLastCommand, McpLiveProvider,
    McpPaneOutput, McpPaneSummary, McpProfile, McpQuickCommand, McpServer, McpToolError,
    tools_list_changed_notification, write_notification,
};
use nekoterm_ipc::mcp_bridge::{
    BridgeClient, BridgeClientError, BridgeMode, BridgePush, BridgeRequest, BridgeResponse,
    BridgeStatus, LastCommandResult, PaneOutputResult, PaneSummary,
};
use nekoterm_store::{Bookmark, Session, Store};

const BRIDGE_STATUS_TIMEOUT: Duration = Duration::from_secs(2);
const BRIDGE_CALL_TIMEOUT: Duration = Duration::from_secs(5);
const BRIDGE_RECONNECT_INTERVAL: Duration = Duration::from_secs(2);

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

// ---------------------------------------------------------------------------
// Live IPC Bridge Provider
// ---------------------------------------------------------------------------

fn map_mode(mode: BridgeMode) -> McpBridgeMode {
    match mode {
        BridgeMode::Off => McpBridgeMode::Off,
        BridgeMode::Read => McpBridgeMode::Read,
    }
}

fn map_status(st: BridgeStatus) -> McpBridgeStatus {
    McpBridgeStatus {
        live_connected: st.live_connected,
        mode: map_mode(st.mode),
        capabilities: st.capabilities,
    }
}

fn map_pane(p: PaneSummary) -> McpPaneSummary {
    McpPaneSummary {
        pane_id: p.pane_id,
        window_number: p.window_number,
        tab_title: p.tab_title,
        protocol: p.protocol,
        bookmark_id: p.bookmark_id,
        host: p.host,
        user: p.user,
        env_label: p.env_label,
        observe_mode: p.observe_mode,
        cwd: p.cwd,
        last_exit_code: p.last_exit_code,
        connected: p.connected,
    }
}

fn map_output(o: PaneOutputResult) -> McpPaneOutput {
    McpPaneOutput {
        pane_id: o.pane_id,
        text: o.text,
        truncated: o.truncated,
        lines_returned: o.lines_returned,
    }
}

fn map_last_cmd(c: LastCommandResult) -> McpLastCommand {
    McpLastCommand {
        pane_id: c.pane_id,
        has_mark: c.has_mark,
        exit_code: c.exit_code,
        text: c.text,
        truncated: c.truncated,
    }
}

struct LiveConnState {
    client: Option<Arc<BridgeClient>>,
    mode: McpBridgeMode,
    pending_push_rx: Option<mpsc::Receiver<BridgePush>>,
    stopped: bool,
}

struct LiveBridgeInner {
    data_dir: PathBuf,
    state: Mutex<LiveConnState>,
    wake: Condvar,
    on_tools_changed: Arc<dyn Fn() + Send + Sync>,
}

impl LiveBridgeInner {
    fn try_connect(&self, notify_on_connect: bool) -> Option<Arc<BridgeClient>> {
        {
            let guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stopped {
                return None;
            }
            if let Some(c) = &guard.client
                && c.is_connected()
            {
                return Some(c.clone());
            }
        }

        let Ok((client, push_rx)) = BridgeClient::connect(&self.data_dir) else {
            return None;
        };
        let status = match client.call(BridgeRequest::GetStatus, BRIDGE_STATUS_TIMEOUT) {
            Ok(BridgeResponse::Status(st)) => st,
            _ => return None,
        };
        let mode = map_mode(status.mode);
        let client = Arc::new(client);

        let installed = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stopped {
                false
            } else {
                guard.client = Some(client.clone());
                guard.mode = mode;
                guard.pending_push_rx = Some(push_rx);
                self.wake.notify_all();
                true
            }
        };
        if !installed {
            return None;
        }
        if notify_on_connect {
            (self.on_tools_changed)();
        }
        Some(client)
    }

    fn clear_connection(&self, notify: bool) {
        let had = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let had = guard.client.take().is_some() || guard.mode != McpBridgeMode::Off;
            guard.mode = McpBridgeMode::Off;
            had
        };
        if had && notify {
            (self.on_tools_changed)();
        }
    }

    fn call_bridge(
        &self,
        req: BridgeRequest,
        timeout: Duration,
    ) -> Result<BridgeResponse, McpToolError> {
        let Some(client) = self.try_connect(true) else {
            return Err(McpToolError::new(
                "not_connected",
                "Live MCP bridge is not connected to a running NekoTerm window.",
            ));
        };
        match client.call(req, timeout) {
            Ok(resp) => Ok(resp),
            Err(BridgeClientError::Disconnected) => {
                self.clear_connection(true);
                Err(McpToolError::new(
                    "not_connected",
                    "Live MCP bridge disconnected from the NekoTerm window.",
                ))
            }
            Err(BridgeClientError::Timeout) => Err(McpToolError::new(
                "internal_error",
                "Timed out waiting for the NekoTerm window.",
            )),
            Err(BridgeClientError::Oversized) => Err(McpToolError::new(
                "invalid_params",
                "Request exceeded maximum bridge frame size.",
            )),
            Err(BridgeClientError::Io(why)) => {
                self.clear_connection(true);
                Err(McpToolError::new("not_connected", why))
            }
        }
    }
}

/// Live workspace bridge client backing [`McpServer`] in `nekoterm --mcp`.
pub struct LiveBridgeProvider {
    inner: Arc<LiveBridgeInner>,
    watcher: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl LiveBridgeProvider {
    pub fn start(data_dir: PathBuf, on_tools_changed: Arc<dyn Fn() + Send + Sync>) -> Self {
        let inner = Arc::new(LiveBridgeInner {
            data_dir,
            state: Mutex::new(LiveConnState {
                client: None,
                mode: McpBridgeMode::Off,
                pending_push_rx: None,
                stopped: false,
            }),
            wake: Condvar::new(),
            on_tools_changed,
        });
        // Attempt an initial connection before serving requests so the first `tools/list`
        // immediately reflects a running GUI bridge without an extra notification.
        let _ = inner.try_connect(false);

        let watch_inner = inner.clone();
        let watcher = std::thread::Builder::new()
            .name("mcp-bridge-watch".into())
            .spawn(move || watch_loop(watch_inner))
            .ok();

        Self {
            inner,
            watcher: Mutex::new(watcher),
        }
    }
}

impl Drop for LiveBridgeProvider {
    fn drop(&mut self) {
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.stopped = true;
            guard.client = None;
            guard.pending_push_rx = None;
            self.inner.wake.notify_all();
        }
        if let Some(handle) = self
            .watcher
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }
}

fn watch_loop(inner: Arc<LiveBridgeInner>) {
    let mut active_rx: Option<mpsc::Receiver<BridgePush>> = None;
    loop {
        if active_rx.is_none() {
            let mut guard = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stopped {
                return;
            }
            if let Some(rx) = guard.pending_push_rx.take() {
                active_rx = Some(rx);
            } else {
                let (g, _) = inner
                    .wake
                    .wait_timeout(guard, BRIDGE_RECONNECT_INTERVAL)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = g;
                if guard.stopped {
                    return;
                }
                if let Some(rx) = guard.pending_push_rx.take() {
                    active_rx = Some(rx);
                } else {
                    drop(guard);
                    let _ = inner.try_connect(true);
                    let mut g2 = inner
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    active_rx = g2.pending_push_rx.take();
                }
            }
        }

        if let Some(rx) = active_rx.as_ref() {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(BridgePush::ToolsChanged { mode }) => {
                    let next = map_mode(mode);
                    let changed = {
                        let mut guard = inner
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if guard.stopped {
                            return;
                        }
                        let diff = guard.mode != next;
                        guard.mode = next;
                        diff
                    };
                    if changed {
                        (inner.on_tools_changed)();
                    }
                }
                Ok(BridgePush::Revoked { .. }) => {
                    active_rx = None;
                    inner.clear_connection(true);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let mut guard = inner
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.stopped {
                        return;
                    }
                    if let Some(newer) = guard.pending_push_rx.take() {
                        active_rx = Some(newer);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    active_rx = None;
                    inner.clear_connection(true);
                }
            }
        }
    }
}

impl McpLiveProvider for LiveBridgeProvider {
    fn bridge_status(&self) -> McpBridgeStatus {
        let Some(client) = self.inner.try_connect(false) else {
            return McpBridgeStatus::offline();
        };
        match client.call(BridgeRequest::GetStatus, BRIDGE_STATUS_TIMEOUT) {
            Ok(BridgeResponse::Status(st)) => {
                let mapped = map_status(st);
                let mut guard = self
                    .inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.mode = mapped.mode;
                mapped
            }
            Ok(BridgeResponse::Error(_)) => McpBridgeStatus::offline(),
            _ => {
                self.inner.clear_connection(false);
                McpBridgeStatus::offline()
            }
        }
    }

    fn list_panes(&self) -> Result<Vec<McpPaneSummary>, McpToolError> {
        match self
            .inner
            .call_bridge(BridgeRequest::ListPanes, BRIDGE_CALL_TIMEOUT)?
        {
            BridgeResponse::Panes { panes } => Ok(panes.into_iter().map(map_pane).collect()),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn read_pane_output(
        &self,
        pane_id: u64,
        max_lines: Option<usize>,
        max_bytes: Option<usize>,
        raw_ansi: bool,
    ) -> Result<McpPaneOutput, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::ReadPaneOutput {
                pane_id,
                max_lines,
                max_bytes,
                raw_ansi,
            },
            BRIDGE_CALL_TIMEOUT,
        )? {
            BridgeResponse::PaneOutput(out) => Ok(map_output(out)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }

    fn read_last_command(
        &self,
        pane_id: u64,
        max_bytes: Option<usize>,
        raw_ansi: bool,
    ) -> Result<McpLastCommand, McpToolError> {
        match self.inner.call_bridge(
            BridgeRequest::ReadLastCommand {
                pane_id,
                max_bytes,
                raw_ansi,
            },
            BRIDGE_CALL_TIMEOUT,
        )? {
            BridgeResponse::LastCommand(cmd) => Ok(map_last_cmd(cmd)),
            BridgeResponse::Error(err) => Err(McpToolError::new(err.code.as_str(), err.message)),
            _ => Err(McpToolError::new(
                "internal_error",
                "Unexpected response from live MCP bridge.",
            )),
        }
    }
}

/// Entry point for `nekoterm --mcp`: opens the store, connects to the live bridge when available,
/// and serves stdio JSON-RPC 2.0.
pub fn run_stdio() -> ExitCode {
    let dir = match nekoterm_store::default_data_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("nekoterm --mcp: could not locate data folder: {e}");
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

    let stdout_writer = Arc::new(Mutex::new(BufWriter::new(io::stdout())));
    let notify_writer = stdout_writer.clone();
    let on_tools_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let line = tools_list_changed_notification();
        let _ = write_notification(&notify_writer, &line);
    });

    let live = Arc::new(LiveBridgeProvider::start(dir, on_tools_changed));
    let srv = McpServer::with_live(StoreDataSource::new(store), live);
    let stdin = io::stdin();
    if let Err(e) = srv.serve_stdio_with_writer(BufReader::new(stdin.lock()), &stdout_writer) {
        eprintln!("nekoterm --mcp: stdio error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use nekoterm_ipc::mcp_bridge::{BridgeError, BridgeErrorCode, BridgeServer};
    use nekoterm_store::{Bookmark, SecretKey, SecretString, Session};
    use serde_json::Value;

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

    #[test]
    fn live_bridge_provider_roundtrips_and_falls_back_cleanly_on_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let _ = store
            .create_bookmark(Bookmark::ssh("Web", "web.example.invalid", "ops"))
            .unwrap();

        let (bridge, mut rx) = BridgeServer::start(dir.path()).unwrap();
        let dispatcher = std::thread::spawn(move || {
            futures::executor::block_on(async move {
                while let Some(req) = rx.next().await {
                    let resp = match req.request {
                        BridgeRequest::GetStatus => BridgeResponse::Status(BridgeStatus {
                            live_connected: true,
                            mode: BridgeMode::Read,
                            capabilities: vec!["offline_metadata".into(), "live_read".into()],
                        }),
                        BridgeRequest::ListPanes => BridgeResponse::Panes {
                            panes: vec![PaneSummary {
                                pane_id: 11,
                                window_number: 1,
                                tab_title: "web".into(),
                                protocol: "ssh".into(),
                                bookmark_id: None,
                                host: Some("web.example.invalid".into()),
                                user: Some("ops".into()),
                                env_label: Some("Production".into()),
                                observe_mode: false,
                                cwd: Some("/srv".into()),
                                last_exit_code: Some(0),
                                connected: true,
                            }],
                        },
                        BridgeRequest::ReadPaneOutput { pane_id: 11, .. } => {
                            BridgeResponse::PaneOutput(PaneOutputResult {
                                pane_id: 11,
                                text: "ready".into(),
                                truncated: false,
                                lines_returned: 1,
                            })
                        }
                        BridgeRequest::ReadPaneOutput { pane_id: 22, .. } => {
                            BridgeResponse::Error(BridgeError::new(
                                BridgeErrorCode::HiddenInput,
                                "Password prompt active.",
                            ))
                        }
                        BridgeRequest::ReadPaneOutput { .. } => BridgeResponse::Error(
                            BridgeError::new(BridgeErrorCode::PaneNotFound, "Pane not found."),
                        ),
                        BridgeRequest::ReadLastCommand { pane_id: 11, .. } => {
                            BridgeResponse::LastCommand(LastCommandResult {
                                pane_id: 11,
                                has_mark: false,
                                exit_code: None,
                                text: String::new(),
                                truncated: false,
                            })
                        }
                        BridgeRequest::ReadLastCommand { .. } => BridgeResponse::Error(
                            BridgeError::new(BridgeErrorCode::PaneNotFound, "Pane not found."),
                        ),
                    };
                    req.respond(resp);
                }
            });
        });

        let (notif_tx, notif_rx) = mpsc::channel::<()>();
        let live = Arc::new(LiveBridgeProvider::start(
            dir.path().to_path_buf(),
            Arc::new(move || {
                let _ = notif_tx.send(());
            }),
        ));
        let srv = McpServer::with_live(StoreDataSource::new(store), live);

        // Live tools are listed.
        let list: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
                .unwrap(),
        )
        .unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"list_panes"));
        assert!(names.contains(&"read_pane_output"));
        assert!(names.contains(&"read_last_command"));

        // list_panes works.
        let panes_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_panes","arguments":{}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(panes_resp["result"]["isError"], false);
        assert!(
            panes_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("web.example.invalid")
        );

        // Hidden input returns structured isError payload.
        let hidden_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_pane_output","arguments":{"pane_id":22}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(hidden_resp["result"]["isError"], true);
        assert!(
            hidden_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("hidden_input")
        );

        // Shutting down the GUI bridge notifies tools/list_changed and falls back to offline metadata.
        drop(bridge);
        notif_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("disconnect must trigger tools/list_changed");

        let offline_list: Value = serde_json::from_str(
            &srv.handle_message(r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(offline_list["result"]["tools"].as_array().unwrap().len(), 5);

        // Offline bookmark queries still succeed after GUI disconnect.
        let bm_resp: Value = serde_json::from_str(
            &srv.handle_message(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"list_bookmarks","arguments":{}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(bm_resp["result"]["isError"], false);
        assert!(
            bm_resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("web.example.invalid")
        );

        drop(srv);
        let _ = dispatcher.join();
    }
}
