//! Byte streams under SSH: plain TCP, SOCKS5, HTTP CONNECT, ProxyCommand.

use super::error::SshError;
use super::names;
use super::options::Proxy;
use super::prompter::{Prompter, ProxyPasswordRequest, Secret};
use base64::Engine as _;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::{oneshot, watch};
use zeroize::Zeroizing;

pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}
pub type BoxStream = Box<dyn AsyncStream>;

fn unreachable_err(host: &str, port: u16, e: &std::io::Error) -> SshError {
    SshError::HostUnreachable {
        host: host.into(),
        port,
        reason: e.to_string(),
        fault: crate::stream::Fault::of(e),
    }
}

pub(crate) async fn tcp_connect(host: &str, port: u16) -> Result<TcpStream, SshError> {
    // Resolve first, so a name that does not resolve is told apart from a host that refused.
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| unreachable_err(host, port, &crate::stream::name_not_resolved(e)))?
        .collect();
    let mut last = crate::stream::name_not_resolved(std::io::Error::other(
        "the name did not resolve to an address",
    ));
    let mut connected = None;
    for a in addrs {
        match TcpStream::connect(a).await {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(e) => last = e,
        }
    }
    let s = connected.ok_or_else(|| unreachable_err(host, port, &last))?;
    let _ = s.set_nodelay(true);
    Ok(s)
}

/// What a ProxyCommand said and how it ended, filled in by background tasks.
pub(crate) struct ProxyDiag {
    tail: Mutex<String>,
    status: Mutex<Option<String>>,
    stderr_eof: watch::Receiver<bool>,
    exited: watch::Receiver<bool>,
}

impl ProxyDiag {
    /// A handshake over the command's pipes failed. The two pipes close almost together and
    /// the tasks that copy stderr and reap the child may not have run yet: wait (briefly) for
    /// both, then say what the command said, or how it exited.
    pub(crate) async fn explain(&self) -> Option<String> {
        let (mut eof, mut exited) = (self.stderr_eof.clone(), self.exited.clone());
        let wait = async {
            let _ = eof.wait_for(|v| *v).await;
            let _ = exited.wait_for(|v| *v).await;
        };
        let _ = tokio::time::timeout(Duration::from_millis(500), wait).await;
        let tail = self
            .tail
            .lock()
            .map(|t| t.trim().to_string())
            .unwrap_or_default();
        if !tail.is_empty() {
            return Some(format!(
                "ProxyCommand said: {}",
                super::Untrusted::line(&tail, 400).as_str()
            ));
        }
        self.status.lock().ok().and_then(|s| s.clone())
    }
}

/// A fresh transport plus, for ProxyCommand, what the command's stderr and exit say.
pub(crate) struct Opened {
    pub stream: BoxStream,
    pub stderr: Option<Arc<ProxyDiag>>,
    /// The server's address on a direct connection.
    pub peer_ip: Option<std::net::IpAddr>,
}

/// Open the first transport: direct, or through the configured proxy.
pub(crate) async fn open(
    proxy: Option<&Proxy>,
    prompter: &Arc<dyn Prompter>,
    deadline: &super::handler::Deadline,
    host: &str,
    port: u16,
    user: &str,
) -> Result<Opened, SshError> {
    let plain = |stream: BoxStream| Opened {
        stream,
        stderr: None,
        peer_ip: None,
    };
    match proxy {
        None => {
            let s = tcp_connect(host, port).await?;
            let peer_ip = s.peer_addr().ok().map(|a| a.ip());
            Ok(Opened {
                peer_ip,
                ..plain(Box::new(s))
            })
        }
        Some(Proxy::Socks5 {
            host: ph,
            port: pp,
            username,
            password,
        }) => {
            let mut s = tcp_connect(ph, *pp).await.map_err(|e| match e {
                SshError::HostUnreachable { reason, .. } => {
                    SshError::Proxy(format!("cannot reach SOCKS5 proxy {ph}:{pp}: {reason}"))
                }
                other => other,
            })?;
            let asked = deadline
                .asking(ask_proxy_password(
                    prompter,
                    ph,
                    *pp,
                    username.as_deref(),
                    password.is_none(),
                ))
                .await?;
            let creds = username.as_deref().map(|u| {
                (
                    u,
                    password
                        .as_ref()
                        .or(asked.as_ref())
                        .map(|p| p.expose())
                        .unwrap_or(""),
                )
            });
            socks5_connect(&mut s, host, port, creds).await?;
            Ok(plain(Box::new(s)))
        }
        Some(Proxy::HttpConnect {
            host: ph,
            port: pp,
            username,
            password,
        }) => {
            let mut s = tcp_connect(ph, *pp).await.map_err(|e| match e {
                SshError::HostUnreachable { reason, .. } => {
                    SshError::Proxy(format!("cannot reach HTTP proxy {ph}:{pp}: {reason}"))
                }
                other => other,
            })?;
            let asked = deadline
                .asking(ask_proxy_password(
                    prompter,
                    ph,
                    *pp,
                    username.as_deref(),
                    password.is_none(),
                ))
                .await?;
            let creds = username.as_deref().map(|u| {
                (
                    u,
                    password
                        .as_ref()
                        .or(asked.as_ref())
                        .map(|p| p.expose())
                        .unwrap_or(""),
                )
            });
            http_connect(&mut s, host, port, creds).await?;
            Ok(plain(Box::new(s)))
        }
        Some(Proxy::Command { command, name }) => {
            let cs = spawn_command(command, host, port, user, name.as_deref())?;
            let stderr = Some(cs.diag.clone());
            Ok(Opened {
                stream: Box::new(cs),
                stderr,
                peer_ip: None,
            })
        }
    }
}

/// Ask the prompter for the proxy password when the options carry none. The answer lives only
/// until the proxy handshake is done.
async fn ask_proxy_password(
    prompter: &Arc<dyn Prompter>,
    host: &str,
    port: u16,
    username: Option<&str>,
    missing: bool,
) -> Result<Option<Secret>, SshError> {
    let Some(user) = username.filter(|_| missing) else {
        return Ok(None);
    };
    prompter
        .proxy_password(ProxyPasswordRequest {
            proxy_host: host.into(),
            proxy_port: port,
            username: user.into(),
        })
        .await
        .map_err(SshError::Proxy)
}

fn perr(msg: impl Into<String>) -> SshError {
    SshError::Proxy(msg.into())
}

fn io_perr(what: &str, e: std::io::Error) -> SshError {
    SshError::Proxy(format!("{what}: {e}"))
}

/// SOCKS5 CONNECT (RFC 1928) with optional username/password (RFC 1929).
pub(crate) async fn socks5_connect<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    host: &str,
    port: u16,
    creds: Option<(&str, &str)>,
) -> Result<(), SshError> {
    let hello: &[u8] = if creds.is_some() {
        &[5, 2, 0, 2]
    } else {
        &[5, 1, 0]
    };
    s.write_all(hello)
        .await
        .map_err(|e| io_perr("SOCKS5 greeting", e))?;
    let mut rep = [0u8; 2];
    s.read_exact(&mut rep)
        .await
        .map_err(|e| io_perr("SOCKS5 greeting reply", e))?;
    if rep[0] != 5 {
        return Err(perr("not a SOCKS5 proxy"));
    }
    match rep[1] {
        0 => {}
        2 => {
            let (u, p) =
                creds.ok_or_else(|| perr("SOCKS5 proxy requires a username and password"))?;
            if u.len() > 255 || p.len() > 255 {
                return Err(perr("SOCKS5 credentials too long"));
            }
            let mut m = Zeroizing::new(vec![1, u.len() as u8]);
            m.extend(u.as_bytes());
            m.push(p.len() as u8);
            m.extend(p.as_bytes());
            s.write_all(&m)
                .await
                .map_err(|e| io_perr("SOCKS5 auth", e))?;
            let mut r = [0u8; 2];
            s.read_exact(&mut r)
                .await
                .map_err(|e| io_perr("SOCKS5 auth reply", e))?;
            if r[1] != 0 {
                return Err(perr("SOCKS5 proxy rejected the username/password"));
            }
        }
        0xff => {
            return Err(perr(
                "SOCKS5 proxy accepts none of our authentication methods",
            ));
        }
        m => return Err(perr(format!("SOCKS5 proxy chose unsupported method {m}"))),
    }
    let mut req = vec![5, 1, 0];
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        req.push(1);
        req.extend(v4.octets());
    } else if let Ok(v6) = host.parse::<Ipv6Addr>() {
        req.push(4);
        req.extend(v6.octets());
    } else {
        if host.len() > 255 {
            return Err(perr("host name too long for SOCKS5"));
        }
        req.push(3);
        req.push(host.len() as u8);
        req.extend(host.as_bytes());
    }
    req.extend(port.to_be_bytes());
    s.write_all(&req)
        .await
        .map_err(|e| io_perr("SOCKS5 request", e))?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head)
        .await
        .map_err(|e| io_perr("SOCKS5 reply", e))?;
    if head[1] != 0 {
        let why = match head[1] {
            1 => "general failure",
            2 => "connection not allowed by ruleset",
            3 => "network unreachable",
            4 => "host unreachable",
            5 => "connection refused",
            6 => "TTL expired",
            7 => "command not supported",
            8 => "address type not supported",
            _ => "unknown error",
        };
        return Err(perr(format!(
            "SOCKS5 proxy could not connect to {host}:{port}: {why}"
        )));
    }
    let skip = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l)
                .await
                .map_err(|e| io_perr("SOCKS5 reply", e))?;
            usize::from(l[0])
        }
        _ => return Err(perr("SOCKS5 reply has an unknown address type")),
    };
    let mut rest = vec![0u8; skip + 2];
    s.read_exact(&mut rest)
        .await
        .map_err(|e| io_perr("SOCKS5 reply", e))?;
    Ok(())
}

/// HTTP `CONNECT` with optional Basic proxy authentication.
pub(crate) async fn http_connect<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    host: &str,
    port: u16,
    creds: Option<(&str, &str)>,
) -> Result<(), SshError> {
    if host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(perr("invalid host name for HTTP CONNECT"));
    }
    let target = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    // The request carries the credentials: keep every intermediate copy zeroised.
    let mut req = Zeroizing::new(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n"));
    if let Some((u, p)) = creds {
        let plain = Zeroizing::new(format!("{u}:{p}"));
        let tok =
            Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(plain.as_bytes()));
        req.push_str("Proxy-Authorization: Basic ");
        req.push_str(&tok);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes())
        .await
        .map_err(|e| io_perr("HTTP CONNECT request", e))?;
    // Read the response head byte by byte so no tunnel data is consumed.
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            return Err(perr("HTTP proxy response too long"));
        }
        let n = s
            .read(&mut b)
            .await
            .map_err(|e| io_perr("HTTP CONNECT response", e))?;
        if n == 0 {
            return Err(perr("HTTP proxy closed the connection"));
        }
        head.push(b[0]);
    }
    let text = String::from_utf8_lossy(&head);
    let status_line = text.lines().next().unwrap_or("");
    let code = status_line.split_whitespace().nth(1).unwrap_or("");
    if code == "200" {
        Ok(())
    } else {
        let safe = crate::platform::quote_untrusted(status_line, 120);
        Err(perr(format!("HTTP proxy refused CONNECT: {safe}")))
    }
}

/// Expand a ProxyCommand template. This is the only place where `%h %n %p %r %u %d %%`
/// are substituted for a command line (the config reader leaves them alone), and every
/// substituted value must be free of characters a shell would interpret.
pub(crate) fn expand_proxy_command(
    cmd: &str,
    host: &str,
    port: u16,
    user: &str,
    name: Option<&str>,
) -> Result<String, SshError> {
    let local = super::util::local_user();
    let home = super::util::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    let t = names::Tokens {
        host,
        alias: name.unwrap_or(host),
        port,
        user,
        local_user: &local,
        home: &home,
    };
    names::expand(cmd, &t, names::Context::Shell)
}

/// A child process's stdin/stdout as one duplex stream. The child is killed on drop.
pub struct CommandStream {
    /// Dropping this tells the task that owns the child to kill it.
    _kill: oneshot::Sender<()>,
    /// Ends the child's whole process tree when dropped: a job object on Windows, on Unix the
    /// process group the command was started in (SIGTERM, then SIGKILL).
    _guard: crate::platform::ChildGuard,
    stdin: ChildStdin,
    stdout: ChildStdout,
    diag: Arc<ProxyDiag>,
}

/// The ProxyCommand child's `Command`: piped stdio and no NekoTerm secrets in its environment.
fn build_proxy_command(line: &str) -> Result<tokio::process::Command, SshError> {
    let mut command = crate::platform::shell_command(line)
        .map_err(|e| perr(format!("cannot start ProxyCommand: {e}")))?;
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    Ok(command)
}

fn spawn_command(
    cmd: &str,
    host: &str,
    port: u16,
    user: &str,
    name: Option<&str>,
) -> Result<CommandStream, SshError> {
    let line = expand_proxy_command(cmd, host, port, user, name)?;
    let command = build_proxy_command(&line)?;
    let crate::platform::Proxy {
        mut child,
        stdin,
        stdout,
        stderr,
    } = {
        // One process creation at a time with the PTY's (see `platform::spawn_lock`).
        let _spawning = crate::platform::spawn_lock();
        crate::platform::spawn_proxy(command)
            .map_err(|e| perr(format!("cannot start ProxyCommand: {e}")))?
    };
    // Windows: a job object so that `cmd /C proxy` takes the proxy down with it. If it cannot be
    // set up the child is dropped (killed) and the connection fails rather than leak a process.
    let (guard, mut waiter) = crate::platform::guard_child(&child)
        .map_err(|e| perr(format!("cannot contain ProxyCommand: {e}")))?;
    let (eof_tx, eof_rx) = watch::channel(false);
    let (exit_tx, exit_rx) = watch::channel(false);
    let diag = Arc::new(ProxyDiag {
        tail: Mutex::new(String::new()),
        status: Mutex::new(None),
        stderr_eof: eof_rx,
        exited: exit_rx,
    });
    match stderr {
        Some(mut err) => {
            let d = diag.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut t) = d.tail.lock() {
                        t.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if t.len() > 4096 {
                            let cut = t.len() - 4096;
                            let cut = (cut..t.len())
                                .find(|i| t.is_char_boundary(*i))
                                .unwrap_or(t.len());
                            t.drain(..cut);
                        }
                    }
                }
                let _ = eof_tx.send(true);
            });
        }
        None => {
            let _ = eof_tx.send(true);
        }
    }
    // The child is reaped here, so its exit status can be reported; when the stream is dropped
    // the sender below is dropped too and the child is killed.
    let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
    let d = diag.clone();
    tokio::spawn(async move {
        let record = |st: std::process::ExitStatus| {
            if !st.success()
                && let Ok(mut slot) = d.status.lock()
            {
                *slot = Some(match st.code() {
                    Some(c) => format!("ProxyCommand exited with status {c}"),
                    None => "ProxyCommand was terminated by a signal".to_string(),
                });
            }
        };
        tokio::select! {
            st = waiter.wait(&mut child) => {
                if let Ok(st) = st {
                    record(st);
                }
            }
            _ = &mut kill_rx => {
                // The stream was dropped (usually a failed handshake): keep the status of a
                // command that is exiting on its own; the guard ends one that is not.
                match tokio::time::timeout(Duration::from_millis(300), waiter.wait(&mut child)).await {
                    Ok(Ok(st)) => record(st),
                    _ => waiter.kill(&mut child).await,
                }
            }
        }
        crate::platform::release_child(child);
        let _ = exit_tx.send(true);
    });
    Ok(CommandStream {
        _kill: kill_tx,
        _guard: guard,
        stdin,
        stdout,
        diag,
    })
}

impl AsyncRead for CommandStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for CommandStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::super::prompter::{
        ChangedHostKey, KbdIntRequest, PassphraseRequest, PasswordRequest, UnknownHost,
    };
    use super::*;
    use futures_util::future::BoxFuture;

    #[test]
    fn the_proxy_command_child_does_not_inherit_the_ai_api_key() {
        let cmd = build_proxy_command("true").expect("command");
        assert!(
            cmd.as_std()
                .get_envs()
                .any(|(k, v)| k == crate::spec::AI_API_KEY_ENV && v.is_none()),
            "expected NEKOTERM_AI_API_KEY to be explicitly removed from the ProxyCommand env"
        );
    }

    /// Knows that there is a proxy password and cannot read it.
    struct NoProxyPassword;

    impl Prompter for NoProxyPassword {
        fn password(&self, _: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
            Box::pin(async { None })
        }
        fn key_passphrase(&self, _: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
            Box::pin(async { None })
        }
        fn proxy_password(
            &self,
            _: ProxyPasswordRequest,
        ) -> BoxFuture<'_, Result<Option<Secret>, String>> {
            Box::pin(async { Err("the lookup failed".into()) })
        }
        fn keyboard_interactive(&self, _: KbdIntRequest) -> BoxFuture<'_, Option<Vec<Secret>>> {
            Box::pin(async { None })
        }
        fn confirm_unknown_host(&self, _: UnknownHost) -> BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
        fn confirm_changed_host_key(&self, _: ChangedHostKey) -> BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proxy_password_that_cannot_be_read_ends_the_connection_and_sends_nothing() {
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = proxy.local_addr().expect("addr").port();
        for socks in [true, false] {
            let (host, username) = ("127.0.0.1".to_string(), Some("pu".to_string()));
            let via = if socks {
                Proxy::Socks5 {
                    host,
                    port,
                    username,
                    password: None,
                }
            } else {
                Proxy::HttpConnect {
                    host,
                    port,
                    username,
                    password: None,
                }
            };
            let got = tokio::spawn(async move {
                let prompter: Arc<dyn Prompter> = Arc::new(NoProxyPassword);
                let deadline =
                    crate::ssh::handler::Deadline::new(std::time::Duration::from_secs(20));
                open(Some(&via), &prompter, &deadline, "target", 22, "u")
                    .await
                    .map(|_| ())
            });
            let (mut server, _) = proxy.accept().await.expect("accept");
            let mut sent = [0u8; 64];
            let n = server.read(&mut sent).await.expect("read");
            assert_eq!(n, 0, "the proxy was sent something: {:?}", &sent[..n]);
            drop(server);
            match got.await.expect("task") {
                Err(SshError::Proxy(why)) => assert_eq!(why, "the lookup failed"),
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_port_and_an_unknown_name_are_told_apart_by_kind() {
        use crate::stream::Fault;
        // A port nobody listens on: bind, note the number, close.
        let port = {
            let l = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
            l.local_addr().expect("addr").port()
        };
        match tcp_connect("127.0.0.1", port).await {
            Err(SshError::HostUnreachable { fault, .. }) => assert_eq!(fault, Fault::Refused),
            other => panic!("expected a refusal, got {:?}", other.err()),
        }
        // The .invalid top level never resolves (RFC 6761).
        match tcp_connect("no-such-host.invalid", 22).await {
            Err(SshError::HostUnreachable { fault, .. }) => {
                assert_eq!(fault, Fault::NameNotResolved)
            }
            other => panic!("expected a lookup failure, got {:?}", other.err()),
        }
    }

    #[test]
    fn proxy_command_tokens() {
        let e = |c: &str, h: &str, u: &str| expand_proxy_command(c, h, 22, u, None);
        assert_eq!(
            e("nc %h %p # %r %%", "h.example", "bob").expect("ok"),
            "nc h.example 22 # bob %"
        );
        assert!(e("nc %h %p", "a;b", "bob").is_err());
        assert!(e("nc %h %p", "-oFoo", "bob").is_err());
        assert!(e("echo %r", "h", "$(id)").is_err());
        // a user containing shell characters is fine when the template never uses it
        assert!(e("nc %h %p", "h", "$(id)").is_ok());
        // %n is the typed alias, and is checked like the rest
        assert_eq!(
            expand_proxy_command("echo %n", "real", 22, "u", Some("alias")).expect("ok"),
            "echo alias"
        );
        assert!(expand_proxy_command("echo %n", "real", 22, "u", Some("x;touch /tmp/p")).is_err());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_stderr_tail_waits_for_the_reader_to_finish() {
        // A command that says something and exits at once: the tail is asked for straight after
        // the spawn, before the reader task has necessarily run. Without the wait it came back
        // empty now and then.
        for i in 0..40 {
            let cs = spawn_command("echo proxy-said-this >&2; exit 3", "h", 22, "u", None)
                .expect("spawn");
            let said = cs.diag.explain().await.unwrap_or_default();
            assert_eq!(said, "ProxyCommand said: proxy-said-this", "run {i}");
        }
        // A command that keeps running and keeps stderr open: the wait is bounded.
        let cs = spawn_command("echo early >&2; sleep 5", "h", 22, "u", None).expect("spawn");
        let t0 = std::time::Instant::now();
        let said = cs.diag.explain().await.unwrap_or_default();
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(said.is_empty() || said.contains("early"), "{said:?}");
    }
}
