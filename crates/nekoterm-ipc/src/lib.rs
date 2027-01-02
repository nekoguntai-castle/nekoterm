//! Single-instance hand-over IPC, live MCP bridge IPC, and strict deep-link / target parsing for NekoTerm.

pub mod deep_link;
pub mod mcp_bridge;
pub mod single_instance;

use std::path::PathBuf;

/// What the user asked for on the command line or in quick connect.
#[derive(Clone, Debug, Default)]
pub struct SshArgs {
    /// `[user@]host[:port]` or an ssh_config alias.
    pub target: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub identity_files: Vec<PathBuf>,
    /// `--mosh` or `--et`; plain SSH otherwise.
    pub transport: nekoterm_store::model::SshTransport,
}
