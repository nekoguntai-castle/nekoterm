//! SSH shells as GUI sessions: the established shell is adopted into the unified session
//! (`nekoterm_core::stream::adopt_ssh_shell`), so the terminal view cannot tell it from a local
//! shell, a telnet or a serial session. Connecting, authentication and prompts stay in the SSH layer.

use crate::session::Connected;
use crate::streams::adapter::{self, Flavour};
use nekoterm_core::ssh::{SharedSshLease, ShellOptions};

/// Open a shell on a leased SSH connection, consuming `lease` directly into the shell owner slot
/// so `lease_count()` never spikes by `+1` during channel setup.
pub async fn open_leased(
    lease: SharedSshLease,
    opts: &ShellOptions,
    detect_inband: bool,
    tmux_mode: crate::tmux_ui::TmuxCcMode,
) -> Result<Connected, nekoterm_core::ssh::SshError> {
    let (shell, rx) = lease.into_open_shell(opts).await?;
    let (byte, events) = nekoterm_core::stream::adopt_ssh_shell(shell, rx);
    adapter::connected_with_options(byte, events, Flavour::Ssh, detect_inband, tmux_mode)
        .map_err(nekoterm_core::ssh::SshError::ConnectionLost)
}
