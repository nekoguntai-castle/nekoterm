//! A session channel without russh types: for subsystems such as SFTP.

use super::error::SshError;
use super::flow::ChannelIo;
use super::shell::expect_reply;
use russh::Channel;
use russh::client::Msg;
use std::sync::Arc;

/// A freshly opened session channel. Request a subsystem or a command, then turn it into a
/// byte stream with [`into_stream`](Self::into_stream). Opened with
/// `SshConnection::open_session_channel_owned` it keeps the connection alive, so the
/// connection lasts as long as the last channel or shell using it.
pub struct SessionChannel {
    channel: Channel<Msg>,
    keep: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl SessionChannel {
    pub(crate) fn new(
        channel: Channel<Msg>,
        keep: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> SessionChannel {
        SessionChannel { channel, keep }
    }

    /// Start a subsystem (`"sftp"`) and wait for the server's answer.
    pub async fn request_subsystem(&mut self, name: &str) -> Result<(), SshError> {
        self.channel
            .request_subsystem(true, name)
            .await
            .map_err(SshError::from)?;
        expect_reply(&mut self.channel, "subsystem").await
    }

    /// Run a command without a PTY and wait for the server's answer.
    pub async fn exec(&mut self, command: &str) -> Result<(), SshError> {
        self.channel
            .exec(true, command.as_bytes().to_vec())
            .await
            .map_err(SshError::from)?;
        expect_reply(&mut self.channel, "exec").await
    }

    /// Run a single non-interactive command with bounded stdout+stderr capture, wall-clock
    /// timeout, and cooperative cancellation.
    pub async fn run_exec(
        self,
        command: &str,
        opts: super::exec::ExecOptions,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<super::exec::ExecOutput, SshError> {
        super::exec::run_on_channel(self.channel, self.keep, command, opts, cancel).await
    }

    pub(crate) async fn run_exec_until(
        self,
        command: &str,
        opts: super::exec::ExecOptions,
        cancel: Arc<std::sync::atomic::AtomicBool>,
        started: std::time::Instant,
        deadline: tokio::time::Instant,
        sent: &std::sync::atomic::AtomicBool,
    ) -> Result<super::exec::ExecOutput, SshError> {
        super::exec::run_on_channel_with_deadline(
            self.channel,
            self.keep,
            command,
            opts,
            cancel,
            started,
            deadline,
            sent,
        )
        .await
    }

    /// The channel as `AsyncRead + AsyncWrite`. Reading returns window to the server (a reader
    /// that stops stops only this channel); dropping the stream closes the channel.
    pub fn into_stream(self) -> ChannelIo {
        let (read, write) = self.channel.split();
        ChannelIo::new(read, write, self.keep)
    }
}
