//! The SFTP test server shared by the tests of `ops` and `flight_undo`.

use nekoterm_core::ssh::sftp::{SftpClient, SftpOptions};

/// OpenSSH's `sftp-server` over pipes: the "server" is this machine's file system, so what
/// the walk did can be looked at on disk.
pub(crate) async fn server() -> Option<(SftpClient, tokio::process::Child)> {
    let found = [
        "/usr/lib/openssh/sftp-server",
        "/usr/libexec/openssh/sftp-server",
        "/usr/lib/ssh/sftp-server",
        "/usr/libexec/sftp-server",
    ]
    .into_iter()
    .find(|p| std::path::Path::new(p).exists());
    let Some(bin) = found else {
        assert!(
            std::env::var("NEKOTERM_SSH_TESTS").is_ok_and(|v| v == "skip"),
            "sftp-server not found (set NEKOTERM_SSH_TESTS=skip to run without it)"
        );
        return None;
    };
    let mut child = tokio::process::Command::new(bin)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let (r, w) = (child.stdout.take()?, child.stdin.take()?);
    let c = SftpClient::from_stream(tokio::io::join(r, w), SftpOptions::default())
        .await
        .ok()?;
    Some((c, child))
}
