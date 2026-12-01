//! SSH shells as GUI sessions: the established shell is adopted into the unified session
//! (`nekoterm_core::stream::adopt_ssh_shell`), so the terminal view cannot tell it from a local
//! shell, a telnet or a serial session. Connecting, authentication and prompts stay in the SSH layer.

use crate::session::Connected;
use crate::streams::adapter::{self, Flavour};
use nekoterm_core::ssh::SshConnection;
use std::sync::Arc;

/// Open the login shell on an established connection.
pub async fn open_with(
    conn: &Arc<SshConnection>,
    cols: u16,
    rows: u16,
    detect_inband: bool,
) -> Result<Connected, nekoterm_core::ssh::SshError> {
    let mut opts = conn.shell_defaults();
    opts.cols = cols;
    opts.rows = rows;
    let (shell, rx) = conn.open_shell_owned(&opts).await?;
    let (byte, events) = nekoterm_core::stream::adopt_ssh_shell(shell, rx);
    adapter::connected_with_detect(byte, events, Flavour::Ssh, detect_inband)
        .map_err(nekoterm_core::ssh::SshError::ConnectionLost)
}
