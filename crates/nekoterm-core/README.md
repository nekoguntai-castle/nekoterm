# nekoterm-core

A UI-agnostic library (`nekoterm_core`): local PTY sessions and SSH client sessions, shared by the NekoTerm GUI.
No UI types in its API.

Platforms: Unix (Linux, macOS) and Windows 10 1809+ (ConPTY, `src/pty/windows.rs`, cross-compiles; UNTESTED on a real
Windows machine, see `docs/windows-arm64.md`).

## Library API

```rust
use nekoterm_core::{Event, Session, SpawnSpec, State};

let spec = SpawnSpec::default_shell(80, 24);      // $SHELL or /bin/bash, TERM=xterm-256color
let (session, mut events) = Session::spawn("tab-1", spec)?;
session.try_write("ls\r".into());                 // or write_blocking(), or session.input_tx
session.resize(120, 40)?;
while let Some(ev) = events.blocking_recv() {     // tokio mpsc::Receiver<Event>, bounded
    match ev {
        Event::Data(bytes) => { /* output */ }
        Event::Exit(state) => {                   // always the last event, exactly once
            // State::Exited(code) | Signaled(sig) (Unix) | Terminated(ntstatus) (Windows) | Closed (we closed it) | Failed(why)
            break;
        }
    }
}
session.kill();                                   // SIGHUP (Windows: close the pseudoconsole), SIGKILL / TerminateJobObject after CLOSE_GRACE (2 s); also what Drop does
```

**Lifecycle.** One enum, `State`, guarded by one mutex: `Running`, `Closing` (kill / drop / receiver gone,
child not yet reaped), then one final state: `Exited(code)`, `Signaled(sig)` (Unix only, never reported as code 0), `Terminated(ntstatus)` (Windows only: an exit code of the form `0xC...`, a crash or unhandled Ctrl+C; every other Windows exit code is `Exited(code as i32)`),
`Closed` (we closed it), `Failed(why)` (the reader broke or the exit status was lost). The reader thread is the
only place that reaps the child, so a session never leaves a zombie, even when the shell ignores SIGHUP (it
gets SIGKILL after 2 s). Dropping a `Session` is the same as `kill()`; dropping the event receiver also closes
it (SIGHUP first, then the same escalation). `Session::state()` and `Session::pid()` (a `u32` on every platform) expose the state and pid.

**Wakeups.** An idle session costs none: the reader sleeps in `poll(2)` on the pty master, a wake pipe and,
on Linux, a pidfd of the child (`pidfd_open`). Without pidfd (old kernel, or `SpawnOptions { poll_fallback: true }`)
it checks the child every 100 ms. macOS uses that fallback today (kqueue `EVFILT_PROC` is not implemented; untested there).

**Backends.** `src/pty/mod.rs` holds the shared API and lifecycle contract, `src/pty/coalesce.rs` the shared output coalescing, and one backend per OS: `unix.rs` + `unix_spawn.rs`, `windows.rs` (the Win32 half) + `win_pump.rs` (the Windows lifecycle engine: state machine, threads, close sequence, behind a small `Os` trait, compiled on every OS and unit-tested on Linux with a fake console and process) + `win_cmdline.rs` (pure command-line / environment-block / PATHEXT helpers, unit-tested on Linux). On Windows the child runs on a ConPTY pseudoconsole (loaded from `conpty.dll` next to the exe when `OpenConsole.exe` is there too, else kernel32), inside a `KILL_ON_JOB_CLOSE` job object, with reader, pump, waiter and writer threads.

**Platform seam.** `src/platform/` is the only place that knows home directory, `~/.ssh`, user name, default known_hosts / ssh_config paths, tilde expansion (`~/` and on Windows `~\`), the ssh-agent endpoint (`SSH_AUTH_SOCK` on Unix; on Windows the `\\.\pipe\openssh-ssh-agent` pipe or Pageant), private-file creation and the ProxyCommand shell (`sh -c` / `cmd.exe /D /S /C "..."`). `src/shell/` discovers shells (`$SHELL`; on Windows PowerShell 7, Windows PowerShell, cmd, WSL distributions, Git Bash).

**Spawning (Unix).** `src/pty/unix_spawn.rs` does `openpty` + `fork`/`exec` itself: everything that allocates (argv, envp, PATH
lookup, the fallback list of open descriptors) is prepared before the fork, and the child only calls
async-signal-safe functions (`setsid`, `dup2`, `ioctl(TIOCSCTTY)`, `close_range` with a per-fd fallback, `execve`).
This replaced portable-pty, whose `pre_exec` hook (0.9.0, `unix.rs` `close_random_fds`) lists `/dev/fd` with
`read_dir` and collects into a `Vec` after the fork, which is not async-signal-safe in a multi-threaded process.

The output channel is bounded (8 frames): if the consumer stops reading, the PTY reader
blocks and the kernel buffer throttles the shell (backpressure). `SpawnSpec` is a plain
struct (`exec`, `args`, `cwd`, `env`, `cols`, `rows`); `SpawnSpec::default_shell` (and `SpawnSpec::for_profile` for a discovered `ShellProfile`) is a
convenience for front ends.
`default_shell` passes the parent environment on without the variables that identify the terminal NekoTerm
was started from (`TMUX*`, `STY`, `TERM_PROGRAM*`, `TERM_SESSION_ID`, `KITTY_*`, `WEZTERM_*`, `ALACRITTY_*`, `GHOSTTY_*`,
`KONSOLE_*`, `VTE_VERSION`, `WINDOWID`, `TERMINFO`, `LINES`, `COLUMNS`, ...; `scrub_terminal_env`), and sets
`TERM=xterm-256color`, `COLORTERM=truecolor`, `TERM_PROGRAM=NekoTerm`, `TERM_PROGRAM_VERSION`.
There are no default features: the PTY library needs only `bytes`, `tokio` (sync) and, on Unix, `libc`. The GUI turns on `ssh`.

## Layout

| file | role |
| --- | --- |
| `src/lib.rs`, `src/pty/mod.rs` | library: lifecycle `State`, `Event`, shared constants, exit-code mapping |
| `src/pty/coalesce.rs` | library: output coalescing shared by the backends |
| `src/pty/unix.rs`, `src/pty/unix_spawn.rs` | library (Unix): reader thread (backpressure, pidfd), writer thread, kill/reap; `openpty` + fork/exec with only async-signal-safe calls in the child |
| `src/pty/windows.rs`, `src/pty/win_pump.rs`, `src/pty/win_cmdline.rs` | library: `windows.rs` (Windows only) is ConPTY and the job object; `win_pump.rs` the lifecycle engine and threads (all OSes, tested with fakes); `win_cmdline.rs` pure quoting / env block / PATHEXT helpers |
| `src/platform/`, `src/shell/` | library: per-OS paths, agent endpoint, file modes, ProxyCommand shell; shell discovery |
| `src/spec.rs` | library: `SpawnSpec`, default shell |
| `src/utf8.rs` | library: incomplete trailing UTF-8 detection (RFC 3629) used by the output coalescing |
| `tests/pty.rs` | library tests: exit/signal/close/reap, drop, SIGHUP-ignoring shells, backpressure, coalescing, env, wakeups |

## Output path

The reader thread polls the pty master, reads straight into a 256 KiB arena (`BytesMut`),
and hands out zero-copy `Bytes` frames through a bounded channel (8 frames). A full channel
blocks the thread, so the pty stops being read and the kernel buffer throttles the shell:
that is the backpressure. Coalescing: a read after an idle gap (>= 10 ms since the last flush)
goes out immediately unless it ends in the middle of a UTF-8 sequence, in which case it is held for one
10 ms window; reads inside a burst wait for the window or for 64 KiB, whichever comes first. A
size-triggered flush keeps a trailing partial character back for the next frame. The 10 ms window is
under one 60 Hz frame (16.7 ms); 64 KiB is a quarter of the arena. Neither value measurably changes
flood throughput or keystroke latency (window 4 to 33 ms, size 16 to 256 KiB, `scripts/selftest.sh`);
the reasoning and the numbers are in the header of `src/pty/coalesce.rs`.

## SSH (`ssh` feature)

`nekoterm_core::ssh` is an SSH client built on [`russh`](https://crates.io/crates/russh) 0.65 (no UI, no
terminal reads). The GUI enables it. All connections share **one**
multi-thread tokio runtime (`ssh::runtime`, 2 to 4 workers); async callers can also use their own.

```rust
use nekoterm_core::ssh::*;

let mut opts = ConnectOptions::new("host.example", 22, "me");   // plain serde struct
opts.target.auth = vec![AuthMethod::Agent, AuthMethod::PublicKey, AuthMethod::Password];
let conn = SshConnection::connect(&opts, prompter).await?;       // prompter: Arc<dyn Prompter>
let (shell, mut events) = conn.open_shell(&conn.shell_defaults()).await?;  // again for a 2nd shell
shell.try_write("ls\r".into());  shell.resize(120, 40);
while let Some(ev) = events.recv().await {
    match ev {
        ShellEvent::Data(bytes) => { /* output, bounded channel = backpressure */ }
        ShellEvent::End(why) => { /* Exited(n) | Signaled(sig) | ClosedByRemote | ClosedLocally | Lost(err) */ break; }
    }
}
let id = conn.add_forward(ForwardSpec::Local { bind_host: None /* loopback only */, bind_port: 0,
                                               dest_host: "db".into(), dest_port: 5432 }).await?;
conn.forwards();            // active forwards with bound port, connection counts, bytes, last error
conn.remove_forward(id).await?;
```

* **Options** (`ConnectOptions`): target and jump hosts (`Endpoint`: host, port, user, auth methods in order, key files,
  certificate files, `identities_only`, agent socket), proxy, keepalive interval / max, connect timeout, term, cols/rows, env,
  `legacy_algorithms`, startup command, known_hosts path, host key policy, forwards to start with.
  The same struct is what the ssh_config resolver returns, and what a bookmark store can fill in later.
* **Prompter**: async trait the caller implements: password, key passphrase, keyboard-interactive (any number of
  rounds and prompts, `echo` flag per prompt), confirm unknown host key, confirm *changed* host key, and progress
  notifications. Every request carries a `Hop` (host, port, user, position in the chain), so a UI can say which jump host is
  asking. Everything the *server* wrote (keyboard-interactive name, instructions and prompts, banners) arrives as `Untrusted`:
  sanitised and capped by the core (control, bidi and zero-width characters removed, 80 / 200 characters, 12 instruction lines,
  8 prompts, 8 KiB of banner), and the type is the marker a UI must respect: show it as "the server says ...", never as
  your own title or label. Secrets travel in `Secret` (zeroised on drop, `Debug` prints `Secret(***)`). `DenyPrompter` refuses everything.
  `Prompter::proxy_password` (default: none) is asked at the moment a SOCKS5 / HTTP proxy that has a user name but no password in the
  options is dialled, so a caller that keeps secrets under a lease need not copy the password into `ConnectOptions`.
* **Errors** (`SshError`): `HostUnreachable`, `Timeout{stage}`, `HostKeyRejected`, `HostKeyChanged`, `HostKeyRevoked`, `AuthFailed{tried}`,
  `Cancelled`, `KeyLoad`, `Agent`, `NoCommonAlgorithm`, `Proxy`, `Jump{hop, source}`, `Channel`, `ConnectionLost`, `Forward`, `Config`, ...
  Messages never contain secrets.
* **Session end**: every shell ends with exactly one `ShellEvent::End(ShellEnd)`: `Exited(code)`, `Signaled(name)` (never reported as
  a code), `ClosedByRemote` (channel closed with no status), `ClosedLocally`, or `Lost(error)` (transport died: reset, EOF, server
  disconnect, keepalive timeout). Dropping a `ShellSession` closes its channel; `open_shell_owned` makes the shell keep the
  connection alive so the connection goes away with its last user.
* **Backpressure** (per channel, real): every channel has a 4 MiB receive window and a drain task (`ssh/flow.rs`) that keeps
  russh's channel empty and queues the data. The window is handed back to the server only when the consumer took the bytes
  (shell: the frame was delivered to the 8-frame events channel; forward: written to the socket; stream: read). A consumer that
  stops reading therefore stops *its own* remote sender after about 4 MiB and nothing else: other shells, other forwards, new channel
  opens, keystrokes and keepalives keep working, and memory stays bounded by the window. Stock russh 0.65 cannot do this (it
  refills the window on arrival and then blocks the whole connection task on a full 100-slot channel), so the workspace uses a
  small patched copy, `third_party/russh` (see `NEKOTERM.md` there). Input, resize and close use separate queues: closing a
  shell works even while input is blocked on a full remote window.
* **Channels**: `open_shell` / `open_shell_owned`, `open_session_channel[_owned]()` (a `SessionChannel`: `request_subsystem("sftp")`,
  `exec`, then `into_stream()` for an `AsyncRead + AsyncWrite` `ChannelIo`), `open_direct_tcpip()`. No russh types are exposed; the
  `_owned` variants keep the connection alive like `open_shell_owned`.
* **Forwards**: `ForwardSpec::{Local, Remote, Dynamic}` with `bind_host: Option<String>`. `None` is loopback only (IPv4 and IPv6);
  listening elsewhere needs an explicit `Some("*")` / `Some("0.0.0.0")` / `Some("::")` / an address, and `Some("")` is refused so an
  empty form field can never expose a port. Forwards are tracked in one table: state `Active`, `Failed` (never established) or
  `Stopped` (connection lost: listener closed, running connections aborted); dropping the connection stops every forward task.
  At most 256 concurrent connections per forward, a SOCKS5 client has 10 s to finish its handshake.

### Authentication

Tried in the order of `Endpoint::auth` (default: agent, key files, keyboard-interactive, password; methods the server does not
offer are skipped, `none` is tried first to learn them; partial-success chains such as `publickey,keyboard-interactive` work).

| method | notes |
| --- | --- |
| password | up to 3 attempts, asked through the prompter |
| public key files | OpenSSH format (and PEM/PKCS8 that russh reads); ed25519, ECDSA P-256/384/521, RSA (rsa-sha2-512/256, `ssh-rsa` only in legacy mode); passphrase through the prompter, 3 attempts; default keys `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa` unless `identities_only` |
| OpenSSH certificates | `<key>-cert.pub` next to the key or `certificate_files`; certificates held by the agent too |
| ssh-agent | `SSH_AUTH_SOCK` or `agent_socket` (Windows: the OpenSSH agent pipe `\\.\pipe\openssh-ssh-agent`, a `\\.\pipe\...` path, or `agent_socket = pageant`; any other explicit path, such as `\\host\pipe\x`, is refused; Pageant is tried only when the user chose no agent and the default pipe is not there; every connect is bounded by 5 s); at most 5 key attempts per connection (servers default to MaxAuthTries 6) |
| keyboard-interactive | multi-round, multi-prompt; empty rounds are answered without bothering the user |

Not implemented: GSSAPI/Kerberos, hostbased, FIDO/sk keys (`sk-ssh-*`), PKCS#11, agent forwarding.

### Host keys

`~/.ssh/known_hosts` (override with `ConnectOptions::known_hosts`, or the `NEKOTERM_KNOWN_HOSTS` env var when the option is unset): plain,
`[host]:port`, wildcard and `!negated` patterns, hashed `|1|salt|hash` entries, `@revoked`. `@cert-authority` lines are ignored
(host certificates are not offered). Unknown host: asked through the prompter, appended on acceptance (file 0600 on Unix; on Windows the profile directory's ACL applies, see `platform`; the lock is `File::try_lock`, hashed when
`hash_known_hosts`). Changed key (same key type, different key): refused unless the prompter explicitly accepts, then the old
line is replaced (only entries that name this host literally, plain or hashed; on a `host,1.2.3.4 key` line just this name is taken
out; wildcard lines are never edited, the prompter is told which conflicting lines are wildcards and accepting then adds a separate
entry). Lines with an unknown `@marker` are skipped with a warning. Writes hold a lock file, follow symlinks to the real file, go
through an exclusive 0600 temporary file in the same directory (fsync + rename) and appends are serialised the same way. Each
jump host can have its own known_hosts file, policy and `HostKeyAlias` (`Endpoint` fields, filled from its own ssh_config
block for `ProxyJump` aliases); every hop is verified *before* any credential is offered to it. `StrictHostKeyChecking` policies `yes`, `ask`, `accept-new`, `no` behave as in OpenSSH, except that a changed
key is never accepted silently. Key types already known for the host are offered first, so a server cannot silently switch type.

### Jump hosts and proxies

* `jumps`: any number of hops, each with its own auth, tunnelled with direct-tcpip (tested: 1 and 3 hops; the final host was only
  reachable through the chain).
* `proxy` for the first TCP connection: SOCKS5 (no auth or username/password), HTTP CONNECT (Basic auth), or ProxyCommand
  (`sh -c`, or `cmd.exe /D /S /C "..."` on Windows; `%h %n %p %r %u %d %%` are expanded in exactly one place, at connect time, and every substituted value must be free
  of shell metacharacters or the connection fails; for cmd.exe the set is a superset of sh's (adds `^ % , = ;`, refuses spaces and every non-ASCII character; only `%d` may contain a backslash and a colon); the command's stderr is included, sanitised, in the error when it fails).

### Security model

What a hostile party can and cannot do:

* **Target string / host names** (command line, quick connect, bookmarks, URL handlers): host and user names are syntax-checked in
  `SshConfig::resolve`, `parse_target_checked` and `SshConnection::connect` (no whitespace, control or shell characters, no
  leading `-`), so `x;touch /tmp/pwned;` is refused wherever it came from. Config tokens are never expanded into a command line
  early (CVE-2023-51385 pattern).
* **ssh_config** is trusted like a script of yours: `ProxyCommand` runs, `IdentityFile` paths are read. It cannot smuggle a hostile
  target into a shell through `%h %n %r`, and a `RemoteCommand` is built with the same checks.
* **A malicious server or jump host** can: refuse or stall (only its own channels), print banners and keyboard-interactive text (capped,
  sanitised, `Untrusted`, labelled with the hop), ask for a password through keyboard-interactive (the UI frames that as the server
  speaking). It cannot: open X11, agent, session, direct-tcpip or streamlocal channels toward the client (all refused), open
  forwarded-tcpip channels for anything but a remote forward we requested on the same listen address and port (and at most 64 at a
  time), make us send a credential before its host key was verified, fill memory (windows are enforced per channel), or freeze the
  connection by sending a lot of data.
* **A ProxyCommand's process tree**: on Unix the command runs in a process group of its own and the whole group gets SIGTERM, then SIGKILL, when the transport is dropped (a compound
  command such as `a; b`, or a wrapper script, leaves no grandchild behind). One owner thread per proxy observes the leader's exit without reaping it (`waitid` with `WNOWAIT`), kills what is left of the group, then reaps it, so nothing is ever signalled or waited on after the pid was reaped (it could belong to somebody else by then), and the leader is reaped even if the runtime that owned it has shut down. A proxy that calls `setsid` or `setpgid` leaves the group and escapes the kill, as with OpenSSH. On Windows a job object does the same.
  The process is a plain `std` child and only its pipes are wrapped for tokio (a tokio child registers a pidfd with the reactor and could not be dropped after the owner thread reaped it: it used to be leaked, one pidfd and one reactor
  registration per proxied connection; `proxied_connections_leak_no_descriptors` opens 200 and counts descriptors).
  A command that needs the terminal (a password prompt on `/dev/tty`) cannot have it: it is not in the foreground group.
* **A proxy** (SOCKS5, HTTP CONNECT, ProxyCommand) sees the TCP stream of the first hop only; SSH host key verification still applies,
  so it can deny service but not impersonate the server. HTTP Basic proxy credentials are sent in clear (as the protocol says).
* **Local processes**: forwards listen on loopback unless an address is given explicitly; a local client that stops reading stalls only
  its own forward connection.
* **Secrets** are zeroised on drop (`Secret`, typed input, proxy credentials). russh itself keeps the password it is sending in a
  `String` it does not zeroise; NekoTerm avoids making additional copies.

### ssh_config

`ssh::SshConfig::load_default()` (`~/.ssh/config`, or `NEKOTERM_SSH_CONFIG`), `.resolve(alias, user, port)` gives a `ResolvedHost`
with `ConnectOptions`; `.list_hosts()` lists the concrete `Host` entries for an import screen. Written in this crate because
`russh-config` 0.65.3 has no `Include`, no `Match`, fails on options placed before the first `Host`, ignores `Key=value`,
`ServerAliveInterval`, `IdentitiesOnly`, `ConnectTimeout` and the forward options, and cannot list hosts.

Supported: `Host` (wildcards, negation), `Match` (`all`, `host`, `originalhost`, `user`, `localuser`, `final` evaluated in file order,
`!` negation), `Include` (globs, relative to the config's directory, inherits the enclosing block's condition),
first-value-wins, `HostName`, `User`, `Port`, `IdentityFile`, `CertificateFile`, `IdentitiesOnly`, `IdentityAgent` (`none`/path),
`ProxyJump` (aliases resolved through the config, chains, loop guard), `ProxyCommand`, `ServerAliveInterval/CountMax`, `ConnectTimeout`,
`UserKnownHostsFile`, `StrictHostKeyChecking`, `HashKnownHosts`, `PreferredAuthentications`, `PubkeyAuthentication`,
`PasswordAuthentication`, `KbdInteractiveAuthentication`, `SetEnv`, `RemoteCommand`, `LocalForward/RemoteForward/DynamicForward`,
and `KexAlgorithms/Ciphers/MACs/HostKeyAlgorithms` only to switch on legacy mode when they name a legacy algorithm. Tokens
`%h %n %p %r %u %d %%`. Not supported: `Match exec/canonical/localnetwork/tagged/command/sessiontype` (the block never matches, a
warning is recorded), `${ENV}` expansion, canonicalisation, `ControlMaster`, GSSAPI, `SendEnv`.

### Algorithms

Modern mode (default), in preference order:

* kex: `mlkem768x25519-sha256`, `curve25519-sha256`, `curve25519-sha256@libssh.org`, `ecdh-sha2-nistp256`, `ecdh-sha2-nistp384`,
  `ecdh-sha2-nistp521`, `diffie-hellman-group-exchange-sha256`, `diffie-hellman-group18-sha512`, `diffie-hellman-group17-sha512`,
  `diffie-hellman-group16-sha512`, `diffie-hellman-group15-sha512`, `diffie-hellman-group14-sha256` (plus the `ext-info-c` and
  `kex-strict-c-v00@openssh.com` protocol extensions)
* host key: `ssh-ed25519`, `ecdsa-sha2-nistp256`, `ecdsa-sha2-nistp384`, `ecdsa-sha2-nistp521`, `rsa-sha2-512`, `rsa-sha2-256`
* cipher: `chacha20-poly1305@openssh.com`, `aes256-gcm@openssh.com`, `aes128-gcm@openssh.com`, `aes256-ctr`, `aes192-ctr`, `aes128-ctr`
* mac: `hmac-sha2-512-etm@openssh.com`, `hmac-sha2-256-etm@openssh.com`, `hmac-sha2-512`, `hmac-sha2-256`
* compression: `none`, `zlib@openssh.com`

Legacy mode (`legacy_algorithms = true`) offers all of the above, then adds:

* kex: `diffie-hellman-group-exchange-sha1`, `diffie-hellman-group14-sha1`, `diffie-hellman-group1-sha1`
* host key / public key: `ssh-rsa` (SHA-1), `ssh-dss`
* cipher: `aes256-cbc`, `aes192-cbc`, `aes128-cbc`, `3des-cbc`
* mac: `hmac-sha1-etm@openssh.com`, `hmac-sha1`

`ssh::algorithms::names(legacy)` returns exactly these lists (a unit test pins "modern has no SHA-1/CBC/ssh-rsa/ssh-dss, legacy is a
superset"). Anything russh 0.65.4 does not implement (blowfish, arcfour, `sntrup761x25519`, pre-auth `zlib`, ...) is not offered in either mode.

### Not implemented (this milestone)

X11 forwarding, agent forwarding, zmodem, bookmarks and saved passwords. (SFTP is in: see the next section.) `ConnectOptions` is serde.

## SFTP (`ssh` feature, `ssh::sftp`)

An SFTP **v3** client over a channel of an existing `SshConnection` (any number of SFTP sessions and shells share one connection), a transfer
engine and a queue, all async and cancellable, no UI types. The module is written for a GUI file browser to sit on.

```rust
use nekoterm_core::ssh::sftp::*;

let sftp = SftpClient::open(&conn, SftpOptions::default()).await?;      // conn: &Arc<SshConnection>
let home = sftp.home().await?;                                          // RemotePath (raw bytes, not UTF-8 checked)
let mut dir = sftp.read_dir(&home).await?;                              // streamed: a million entries never sit in memory
while let Some(batch) = dir.next_batch().await? {
    for e in batch { /* e.name.display(): Untrusted; e.attrs; e.file_type() */ }
}
sftp.mkdir_all("/srv/x/y", None).await?;  sftp.rename(a, b, /*overwrite*/ false).await?;
let free = sftp.statvfs("/srv").await?.bytes_avail();
remove_all(&sftp, "/srv/x", 8).await?;                                  // rm -rf: links removed, never followed

// One transfer (a file or a tree, any direction), with pause / cancel and progress:
let ctl = ControlToken::new();                                          // ctl.pause() / ctl.cancel(); resume = run again
let r = run_transfer(&Place::Local(src), &Place::Remote(sftp.clone(), "/srv/x/file".into()),
                     TransferOptions::default(), ctl, |p: ProgressSnapshot| { /* bytes, total, rate, eta, current */ }).await?;

// Or the queue:
let q = TransferQueue::new(QueueConfig::default())?;
let ep = q.add_endpoint(Arc::new(FixedClient(sftp)), /*max concurrent*/ 2);   // or your own ClientProvider that reconnects
let ev = q.events();                                                    // one consumer per call: State, Progress, Retrying, File, Conflict, Lagged
let id = q.enqueue(TransferSpec { source: Location::Remote(ep, "/srv/x".into()), destination: Location::Local(dst),
                                  options: TransferOptions::default(), priority: 0 })?;
q.pause(id); q.resume(id); q.cancel(id); q.state(id); q.wait(id).await;     // cancel is a plain call, effective at once
q.pause_all(); q.resume_all(); q.cancel_all(); q.remove_endpoint(ep)?; q.shutdown(Duration::from_secs(10)).await;
```

**Surface.** `SftpClient`: `realpath`, `home`, `stat`, `lstat`, `try_stat`, `try_lstat`, `set_attrs`, `chmod`, `chown`, `set_times`, `truncate`, `readlink`,
`link_target` (lazy: text plus what it resolves to), `symlink`, `mkdir`, `mkdir_all`, `remove_file`, `remove_dir`, `rename(from, to, overwrite)` (never removes the target first: with `overwrite` and no `posix-rename` it is `ReplaceUnavailable`; a target that is the source - the same path written another way, a link, a case-folding server - is `Exists`, except a rename that only changes the case of the last name, which is a plain rename), `statvfs`, `read_dir`
(`DirReader::next_batch`), `list_dir`, `open_file` / `open_read` -> `SftpFile` (`read_at`, `write_at`, `write_all_at`, `fstat`, `set_attrs`, `fsync`, `close`),
`limits()`, `extensions()`, `identity()`, `same_session()`, `close()` (requests then fail with `SftpError::SessionClosed`, not `Cancelled`). `SftpClient::from_stream` runs the protocol over any byte stream (tests, a local `sftp-server`).

**Why our own protocol code, not `russh-sftp`.** v3 is about twenty packet types (`ssh/sftp/wire.rs` + `client.rs`, about 1,500 lines with tests). Writing it bought: a hard
bound on outstanding requests (one semaphore permit per request until its reply arrived, so reply memory is bounded whatever callers do); every length checked before any
allocation; a reply with an unknown or repeated id, a frame over the cap, or a server that sends nothing while requests are outstanding ends the session with a typed error
(`SftpError::Protocol` / `Timeout`) instead of hanging or growing; `limits@openssh.com`, `posix-rename@openssh.com`, `statvfs@openssh.com`, `fsync@openssh.com` handled
explicitly; and no new dependency (`russh-sftp` 4.0.0 would add its own codec/error stack and cannot give the in-flight bound without wrapping). Over the patched russh the
channel is a `ChannelIo` (`ssh/flow.rs`): a drain task keeps russh's channel empty and window is returned to the server only when the SFTP reader took the bytes, so a stalled
SFTP consumer stops only its own channel, never the connection task, and memory per session is bounded by the 4 MiB window plus `max_inflight` replies.

**Request sizes.** Without `limits@openssh.com` reads and writes use 32 KiB (what every server accepts); with it, the server's numbers (OpenSSH: 255 KiB), further capped by
`TransferOptions::chunk_size` (default 255 KiB). Pipelining is sized in **bytes in flight** (`pipeline_bytes`, default 4 MiB): requests = bytes / request size, so 16 of
255 KiB against OpenSSH but 128 of 32 KiB against a server that offers no `limits@openssh.com`; `pipeline_depth` (default 256) only caps the count. A request count cannot
serve both: 16 x 32 KiB caps a 100 ms link at about 5 MB/s whatever the server could do (see "Measured").
Beyond the protocol's own checks the client has a **per-request deadline**: a request left unanswered for `stuck_request_timeout` (60 s) while a later request *of the same class* was
answered, or any request older than `max_request_age` (15 min), fails the session with `Timeout` (the silence watchdog alone never saw a server that answers everything but one request).
Classes are reads and writes, lookups and opens, and everything else (`fsync`, renames, listings, removals, `close`, `statvfs`...); a server may answer a slow `fsync` or rename after later
reads, so only requests of one class are compared with each other, and the last class gets four times the bound. When the server states `max_handles`, opens wait for a free handle
instead of provoking refusals.

**Transfers** (`run_transfer`, `TransferQueue`). A `Place` is a local path or a remote path on a session; upload, download and remote-to-remote copy are the same code
(read from one, write to the other, streamed through the client). A directory source is walked (listing streamed, a bounded channel of file jobs, `tree_concurrency` files
at once, default 4), destinations are created, links handled by `SymlinkPolicy::{Skip, CopyLink, Follow}` (follow: loops cut by canonical-path ancestry and `max_depth`, `max_tree_entries`).
**A link never replaces anything**: with `CopyLink`, a link whose name is taken at the destination (a file, a directory or another link) is skipped under every conflict policy, counted in
`TreeReport::files_skipped`, announced as `FileEvent::Skipped` with `SkipReason::LinkNameTaken` and noted in `TreeReport::warnings`; a free name gets the link (the create fails if something appears meanwhile). Nothing is removed first.
* *Memory*: per file about `2.5 x pipeline_bytes` (10 MiB at the defaults: reads in flight, the channel to the writer, writes in flight) regardless of file size, chunk size or either
  side's speed; a slow local disk or remote stops the reader. A short reply is appended to *its own* chunk slot and only the rest of that slot is asked for again, so a server answering
  one byte at a time cannot multiply requests or buffers. The test is progress per reply, not a count: after 64 replies to one slot they must average at least 512 bytes, so a server that announces
  1 MiB reads and answers 1 KiB is slow but fine and a byte-at-a-time flood is a protocol error. A tree multiplies by `tree_concurrency`.
  **The ledger of a tree** keeps one packed entry per finished or kept file for the whole run (a resumed tree must not copy them again): 816 bytes each as a general state value, **120 bytes each packed**
  (resident set, Linux, `ledger_memory_for_a_million_finished_files`, run by hand: 120 MB for 1,000,000 files; the hash table doubles its size, so the figure is 60 to 120 MB between 500,000 and 1,000,000 files and
  about 240 MB at 2,000,000). The key is a 64-bit hash of the destination, never trusted alone: an entry is honoured only while its identity (a SHA-1 over name, source, size, time, server) and the file's own stamp
  (size, time, device, inode) match what is there. Beyond about two million files in one tree a UI should split the transfer.
* *Temporary file, then rename (the only way a file is written)*: data goes to a temporary name `.NAME.ID.nekopart` in the same directory, then
  mtime and permissions are applied **on the open file** (`fchmod`/`futimens`/`fsetstat` on the handle, never by path: a server that refuses `fsetstat` on a handle fails the file unless `lenient_attributes`), then it is **published**
  under the final name. The temporary name is created **exclusively** (locally `O_EXCL`; remotely `CREATE | EXCL`, mode `0600`): whatever is at that name (a leftover, a link, a file planted by another account that can write the
  directory) is removed - a link is removed, never followed - and the create is tried again, at most four times, then the pass fails (`Conflict`; six passes fail the file). The name is ours.
  *What publishing does, per platform.* Publishing a name nobody decided about **never replaces**: "exists" at that moment is a new conflict, decided again.

  | | a new name (nothing decided) | replacing the file the answer was about | remaining gap |
  |---|---|---|---|
  | Linux | `renameat2(RENAME_NOREPLACE)`; without it (old kernel, file system) link-then-unlink, and on a file system with no hard links (FAT) a look and a rename (not atomic) | `renameat2(RENAME_EXCHANGE)`, then a look at what left: if it is not the file decided about it is given back (`Exists`); if giving back fails our file stays at the final name and the other file stays at the temporary name, which is recorded as no longer ours (`CleanupReport::foreign`, never deleted, never reused) | a failed give-back; link-then-unlink that fails after the link leaves our file with two names (recognised next time by its inode and finished by removing the temporary name) |
  | macOS | `renameatx_np(RENAME_EXCL)` | `renameatx_np(RENAME_SWAP)` and the same look (**not compiled or run: there is no macOS machine here**; the code mirrors the Linux path through one `exchange` function) | as Linux |
  | Windows | `MoveFileExW(from, to, 0)`, which fails if the target exists (mapped to "exists") | a look at the target, then `ReplaceFileW` (**compile-checked for `aarch64-pc-windows-msvc`, never run**) | between the look and `ReplaceFileW` another process can change the target; Windows has no call that names the file it may replace |
  | remote | plain `SSH_FXP_RENAME`, which fails if the target exists, **after a once-per-session probe**: two temporary files of ours are made in the destination directory of the first publish and one is renamed onto the other; if the server replaced, the session is marked "rename replaces" and a new name is then published with `hardlink@openssh.com` (fails if the target exists) followed by removing the temporary name; a server that replaces and has no hard link fails the file with `NoReplaceUnavailable` before anything is written | `posix-rename@openssh.com` after a fresh `lstat` of the target; **without it replacing is refused** (`ReplaceUnavailable`, before anything is written) | between our `lstat` and the rename another account can change the target (one round trip); a hard link followed by a failed removal leaves two names (recognised next time by the stamp) |

  The probe files are named like our temporary files (`.probe.<16 hex>.nekopart`), are recorded in the ledger before they exist, and a probe that a lost connection interrupted leaves them for the next probe, the end of the transfer
  or the clean-up of that ledger (`find_orphans` lists them otherwise). A local publish also looks, just before the rename, whether the temporary name is still the file we wrote (same inode) and, after it, takes a link away again
  that was swapped in between (the link only, never its target): the file is then started again.
  The user's file is never removed before the new one is in place. **The destination file is never opened for writing, truncated or appended to.** There is
  no in-place mode and no fallback to one: if the directory or the server refuses the temporary name (permission denied, a server that rejects hidden names) that file fails with
  `SftpError::AtomicUnavailable` and nothing at the destination is touched.
  `ID` is 16 hex digits of a SHA-1 over the final name, the source path, size and mtime, the server's identity (`SftpClient::identity()`: `host:port` plus the SHA-256 fingerprint of the host
  key the connection accepted, from `SshConnection::host_key_fingerprint()`; a caller-supplied `SftpOptions::identity` is kept as given) and the optional `TransferOptions::resume_key`. The name cannot
  collide with a user's `NAME.nekopart`, a server cannot make a file look like it by accident (the walker reserves every temporary name in the directory's case-folded name set, so a listed name
  equal to one is renamed), and a partial file of a *different* source has a different name and is never continued. `is_partial_name` accepts only the exact form
  `.NAME.<16 hex>[-N].nekopart` (a user's `.foo.nekopart` is not ours). The GUI layer should keep one random `resume_key` per installation (default empty = predictable name; changing the key
  abandons old partial files).
* *The source is looked at again*: the open source handle is `fstat`ed at the start (its size and time must match the listing's; otherwise the file is planned again with the handle's facts) and again when the last byte was
  read. If size or modification time changed meanwhile (a file being saved, a log, a disk image in use), **nothing is published**: the partial copy is removed and the file starts again, at most twice more, then it fails with
  `SftpError::SourceChanged`. A source that got shorter is the same case. The same for a local and a remote source, both directions. **What this cannot see**: a rewrite that leaves size and modification time
  as they were (time has one-second resolution over SFTP, and local file systems round too); copy such a file only when nothing writes to it.
* *Resume (our own temporary file only)*: a pause followed by a resume, or a retry after a failure or a lost connection, continues the temporary file **its own ledger** made (the queue entry keeps
  the ledger across attempts, `requeue` included). It is continued only if the ledger still has the entry for this source, the file is still a regular single-link file of ours with the device and inode
  recorded from the handle when it was created (locally; SFTP v3 has no such identity for a remote file, there the entry, the name and the tail check stand for it), its size is not larger than the
  source and its last `resume_check_bytes` (64 KiB) equal the same range of the source; anything else restarts it from nothing (the temporary name is ours: whatever is there is replaced, never
  written through). A **local** partial file is opened relative to the destination directory without following links (`O_NOFOLLOW`), and a link there (even one that appears between the look and the open) is removed and the file started again. **Remote resume** opens the partial file for writing, which SFTP v3 cannot make refuse a link, so the guard is a comparison: `lstat` must show a regular file, and the open handle must be that same file
  (`fstat`: regular, the same size and modification time as `lstat` saw, and, after a pause, what the ledger recorded when the file was left); anything else is removed and started again. What remains possible: another account that
  can write the directory puts a *hard link* to a file of the user's at the name with the same size and time as ours. **Resuming in a directory other accounts can write to trusts that directory** (the unpredictable `resume_key`
  makes the name unguessable, but it is visible in a listing). A temporary file left by an earlier run of the program, or by another ledger, is **not** continued (it is removed and started again when the same name comes up; `find_orphans`
  lists such files). There is no way to continue a file the user made, and no policy for it: a user's partial file at the destination is just an existing file and the conflict policy decides. A tail
  check that could not be made because the session died fails the attempt for a retry; it does not decide that the file is not ours. The tail check is a size-plus-sample check, not a hash.
* *What each mode can and cannot destroy* (the user's file at the destination, `U`):

  | mode | what happens to `U` | the new file |
  |---|---|---|
  | `Skip` | never touched (read for its stamp only) | not copied |
  | `Rename` (keep both) | never touched | goes to the first free `name (N)` |
  | `Ask` | as the answer says (Skip, Rename or Overwrite); an answer is about the file that was there when it was given, a file that changed since is asked about again; an "apply to all" answer lasts **one attempt** (pause, retry, requeue and "transfer again" ask again) | as the answer says |
  | `Overwrite` | replaced **only by a complete new copy and only if it is still the file the decision was about** (a file that appeared or changed meanwhile is a new conflict); no moment at which `U` is half written; a cancel, a failure or a lost connection leaves `U` as it was. A server without `posix-rename`: refused, `U` untouched | published by the decided replace |
  | a link of the source tree (`CopyLink`) | never touched, whatever the policy: the link is skipped (`SkipReason::LinkNameTaken`) | - |

  What none of them can do: truncate, append to or write through `U`; remove a file that was not made by this transfer (a clean-up removes only the temporary of a `Temp` entry that still
  has the identity recorded for it, never a `Finished` file, never a name that merely looks like a temporary); replace a directory with a file; replace a link or a file with a link.
  **What they cannot prevent**: another process changing `U` between our last look and the rename (the OS rename that does not replace, and the exchange-and-check one, narrow that to one system call; a remote server gets a `lstat` and then the rename;
  Windows has a look and then `ReplaceFileW`); a user's rewrite *in place* of a finished copy, with the same size, inside one tick of the file system's clock after our own last write to it (a copy made without `preserve_mtime`), looks like our own file
  to every check of size, time and inode, so a resumed tree takes it for finished (the user's newer content then stays, nothing is lost; a stat-based check cannot do better); a source rewritten with the same size and time during its read (see above);
  a crash of the program, which leaves the hidden temporary file (listed by `find_orphans`, never deleted by itself); a remote file has no identity to compare, so for it "still the file we made" means name, entry, tail check and the handle comparison;
  a hard link planted at a remote temporary name by an account that can write the directory (see Resume); a link swapped in at a local temporary name in the microseconds between the look and the rename (it is taken away again afterwards,
  but it exists for that moment).
* *What a UI must not get wrong* (the engine is only as safe as its caller):
  1. **Keep each `ConflictRequest` until it is answered.** A request dropped without an answer is answered Skip; a dialog must hold the request (and close on `ConflictClosed`), not the transfer.
  2. **A terminal event does not mean the clean-up is done.** `Cancelled`/`Failed` come first; the partial files are removed afterwards (`QueueEvent::CleanedUp`, `wait_cleaned`); do not start the same destination, delete the folder or show "finished" before it.
  3. **Show warnings and skipped links.** `TreeReport::warnings`, `TreeReport::failures`, `files_skipped` and `FileEvent::Skipped` (`LinkNameTaken`, `Existing`, `UserSkipped`) are the only way the user learns that something was not copied.
  4. **Never delete orphans automatically.** `find_orphans` lists hidden temporary files left by a crash (and empty `.probe.*` files left by an interrupted probe); show them, let the user decide. `CleanupReport::foreign` names are somebody else's files: never delete.
  5. **Keep one random `resume_key` per installation** (`TransferOptions::resume_key`); the default is a predictable temporary name.
  6. A conflict answer given with "apply to all" covers the current attempt only: the UI should not promise more.
* *Ledger*: `TempFiles` (kept by each queue entry, or passed to `run_transfer_with`) is a small state machine **keyed by destination** (`ssh/sftp/partial.rs` has the diagram and the invariants):
  `Absent -> Temp -> Finished`, plus `Kept` (the user said skip). What the ledger *believes* is a recorded fact that is checked again when it is used: **"this file is ours"** (the
  file was created by this transfer; identity from the open handle), **"this answer still applies"** (a `Decision` carries a stamp of what it was about: kind, size, modification time
  and identity of the destination, and for "keep both" the chosen name; reused only while the destination still matches and the name is still free, otherwise asked again), **"this file was
  copied or kept"** (`Finished`/`Kept` record the name actually written and the stamp the file had, read back from the open file: size, modification time to the nanosecond locally, what the
  server reports remotely; honoured only while that file has it; this is all a resumed tree remembers about files it is done with, and what keeps "keep both" from copying a file twice). A cancel's
  clean-up removes only the hidden temp of a `Temp` entry: **never a `Finished` file, never anything it did not make, never a user's file**. A partial file whose entry is replaced by the entry of
  another file (the source changed between attempts) is removed with the other leftovers, not forgotten. A publishing rename whose answer was lost (a cancel, a dropped connection) is recognised on the
  next attempt (the temporary file is gone and the final name looks like what was being published). The ledger also
  carries what must not be per attempt: the cumulative `TreeReport`. (The "apply to all" answer is held in it too but **cleared at the start of every attempt**: it was an answer about the files the user saw then.) A clean-up uses a fresh session from the endpoint's provider for files on a session that has closed
  (bounded, detached) and **waits for the transfer's own in-flight local file operations** (they are counted per transfer, not slept for) before it looks; `CleanupReport::may_leave_file` says so when the
  bound ran out first. `find_orphans(place)` / `find_orphans_in_tree` list leftovers by their exact name (after a crash the ledger is gone) and never delete.
* *Continue or again*: `requeue(id)` continues a `Failed` or `Cancelled` transfer from its ledger (partial files found, finished files not copied again, skipped files stay skipped); for a `Completed`
  one there is nothing to continue and it is `transfer_again(id)`, which starts from nothing (fresh ledger, every file through the conflict policy).
* *Tree reports and events*: the `TreeReport` of a tree is **cumulative over its attempts** (pause, retry, requeue), a file finished earlier is neither counted nor announced again
  (`SkipReason::FinishedEarlier` is returned, not emitted, inside a tree), and a file that failed and later succeeded stops counting as failed. `FileEvent` paths are the path relative to the transfer
  root in full (`sub/dir/name`, display-safe), `Completed` also carries the destination actually written. `skip_file(id, path)` skips one file of a running tree (its partial file is removed; it stays
  skipped in later attempts; `SkipReason::UserSkipped`). A transient session failure (`SftpError::lost_session`) of one file stops the whole tree so the queue retries it on a new session.
* *Limits*: `TransferOptions::max_total_bytes` (default none) stops an attempt that would move more than that many bytes (a single file announcing more is refused at once; a tree is checked as bytes
  move, so a server that lies about sizes is stopped too). There is no free-space check: a full disk is a write error like any other. A local *source* tree is walked through open directory
  descriptors like a local destination (`Place::LocalIn`; a directory swapped for a link after the listing is refused, not followed). Memory on a huge listing: a remote listing is streamed in batches
  and a local one is read 256 entries at a time; what grows is the set of names of the directory being walked (for the collision rules) and the entry counter (`max_tree_entries`, default 5,000,000).
* *Local destination*: files and directories are created relative to an open directory descriptor (`openat`, `mkdirat`, `renameat`, `symlinkat`; `O_NOFOLLOW` on every component), so no
  component below the destination root can be a symlink swapped in by another user or a sibling job. Attributes and modes go through the descriptor too.
* *Conflicts*: `Overwrite`, `Skip`, `Rename` (`name (1).ext`), `Ask` (a `ConflictResolver` callback, or, in the queue without a resolver, a `QueueEvent::Conflict` with an answer handle; `apply_to_all`
  for the rest of the transfer). Questions are asked one at a time per transfer. A question left unanswered for `QueueConfig::conflict_timeout`, or whose request was dropped without an answer, is answered Skip (a consumer that shows a dialog must keep the request until the user answers); a pause withdraws the question and it is asked again on resume. A panic in the resolver fails that file. A directory is never replaced by a file.
* *Case*: whether two names that differ only in case are one file is asked of the destination directory (a file is created with a lower-case name and looked up in upper case), not assumed from the
  OS: a download to a FAT, exFAT or SMB mount on Linux folds case like a Mac would (`A` and `a` become `A` and `a (2)`, instead of one replacing the other). The probe leaves nothing behind.
  A **remote** directory is asked the same way, once when a tree enters it (a probe file with a lower-case name, its upper-case spelling looked up, the probe removed): on a server that folds case `A` and `a` of one tree are a
  reported collision (renamed for a remote source, refused for a local one), not a silent replacement of our own copy. Where the probe cannot be made (a directory we cannot write in) the rules stay case-sensitive.
* *Same file*: a copy onto itself, or a tree into itself, is refused after resolving paths (`realpath`, `a//b`, `./`, `..`, links); the queue compares local destinations by what their components are (device and
  inode of every existing component, so a bind mount or a second path to one volume is the same place; names folded when the file system folds case) and remote ones lexically (no `realpath` at enqueue time; two
  sessions to one server are compared by path only); the queue refuses a destination equal to, inside or containing another
  unfinished transfer's, after normalising.
* *Attributes*: mtime (seconds: v3 has no more) and permission bits preserved (`preserve_mtime`, `preserve_permissions`). Permission bits are **masked by default**: never setuid/setgid/sticky, and
  a local destination applies the process umask (a remote one drops group and other write), so a hostile server cannot make what it sends world-writable; `exact_permissions` copies the nine bits as sent.
  Without `preserve_permissions` a new local file gets what any new file gets (`0666` minus the umask). A failure to set mtime or permissions, to `fsync`, or to rename is an error
  (`lenient_attributes` for appliances that refuse `setstat`; a server without the `fsync` extension is not an error). `rate_limit` bytes per second.
* *Names*: sanitising is described under "Untrusted server"; names that a remote server chose and that go to another remote server are made safe (`\`, `:`, control and bidi characters become `_`)
  unless `remote_to_remote_names = Verbatim`. A local source file opened after the listing is not followed if it became a link (unless the policy is `Follow` or the file was named directly).
* *Progress*: `ProgressSnapshot { bytes_done, bytes_total, files_done, files_total, rate, eta, elapsed, current }`, at most one per `progress_interval` (100 ms), rate is an
  exponentially weighted average (3 s time constant), `eta` is `None` until the totals are final (a tree is still being walked) or without a rate.
* *Pause / cancel*: `ControlToken`. Pause keeps the partial file, cancel removes it. A failure keeps the partial file unless `keep_partial_on_failure` is false. A tree reports *which* stop the walker or
  a file saw (a pause followed by a quick resume is `Paused`, never `Cancelled`), and a walker blocked on a full channel is released the moment the consumer leaves (fatal error, `fail_fast`, lost connection).

**Queue.** `TransferQueue` orders by `priority` then arrival, runs at most `max_total` transfers and at most the endpoint's limit per endpoint (a remote-to-remote copy takes a slot at both),
and gives each transfer one state machine: `Queued -> Running -> {Completed, Failed{error}, Cancelled}`, with `Paused` reachable from `Queued` and `Running`, and `Running -> Queued` for
a pause that was withdrawn or a retry. **Exactly one terminal state and one terminal event per transfer** (`transition_allowed` is the pure table; a randomised pause/resume/cancel
storm test checks it). Pause stops the job and frees its slot; resume re-queues it and it continues from the partial files. `attempt` counts *starts*; the retry budget counts *failures*
only, so any number of pauses leaves it alone. A *transient* error (`SftpError::is_transient`: connection lost, timeout, local interrupt) re-queues the transfer after exponential backoff
with jitter (default 4 attempts, 1 s .. 30 s) and asks the endpoint's `ClientProvider` for a session again (implement it to reconnect; `FixedClient` does not); asking is itself
interruptible by pause and cancel. A tree with failed items ends `Failed { SftpError::Partial }` with the full report in `q.result(id)`.
* `cancel` is prompt: queued or paused transfers are `Cancelled` when it returns; a running one gets `CANCEL_GRACE` (250 ms) to wind down by itself and is then **dropped wherever it waits** (a `setstat`
  or `mkdir` the server never answers, a lstat, the walk), so a server dripping bytes cannot hold the slot for `request_timeout` or `max_request_age`; nothing awaits, so a dropped caller cannot strand
  an entry. **The terminal event does not mean the clean-up is done**: removing the partial files is a bounded (10 s) detached task, announced by `QueueEvent::CleanedUp` and awaited with
  `wait_cleaned(id)` (`shutdown` waits for it too). Until it ends the destination stays reserved: a transfer enqueued or requeued for the same place is held in `Queued`, so it cannot resume
  temp files that are being deleted. `forget` refuses an entry whose clean-up still runs. `pause_all`, `resume_all`, `cancel_all`, `remove_endpoint` (refused while in use), `shutdown(timeout)`.
* Conflict questions: `QueueEvent::Conflict` carries a `ConflictRequest { request_id, .. }` and is always followed by `QueueEvent::ConflictClosed { request_id, reason }` with `Answered(decision)`
  (also seen by every other consumer, so each can close its dialog), `Withdrawn` (the transfer paused or was cancelled with the question open, or every answer handle was dropped) or `TimedOut`
  (`QueueConfig::conflict_timeout`, default 5 minutes of running time: answered "skip" so a consumer that never answers cannot hold a slot for ever).
* A panic in a `ClientProvider`, a `ConflictResolver` or the engine ends that transfer with `SftpError::Internal` and frees its slots; a guard closes out a task that is dropped.
* Events: `events()` can be called any number of times, each consumer sees every event from then on. State changes are never dropped; `Progress` carries the `attempt`, is coalesced per transfer and is
  never delivered after a later state change; `File { Started, Completed, Skipped, Failed }` per file in a tree is bounded (oldest dropped, `Lagged { missed }` says so); `Conflict` carries a
  `ConflictRequest` to `answer` (unanswered = skip).

**Untrusted server.** Every name and attribute is hostile.
* Names in a listing: `.`, `..`, empty, containing `/` or NUL, repeated (by 64-bit hash), or over 4 KiB are dropped (counted in `DirReader::rejected`, and towards `max_rejected_names`: a listing of nothing
  but refused names ends with an error instead of being asked for for ever). Shown names are `Untrusted` (control, bidi and zero-width characters removed).
* Local names (`sanitize_component`, pure, tested on Linux for both OS rule sets): traversal names are *refused*, not repaired; control and bidi characters become `_`; on Windows rules `<>:"\|?*` become `_`, trailing
  dots/spaces become `_`, reserved device names (`CON`, `NUL.txt`, `COM1`..) get a `_` prefix, and anything shaped like an 8.3 alias (`REPORT~1.TXT`) loses its tilde; 255 bytes at most; names that collide
  on the file system get ` (2)`, ` (3)`: case is folded the way case-insensitive file systems do (upper then lower, so `ss` meets `ß`) and, on macOS, names are compared after NFC normalisation.
* Local side (Unix): see "Local destination" above. Windows has neither `openat` nor mode bits: it checks with `symlink_metadata` first (racy) and relies on the profile ACL
  (`docs/windows-arm64.md` lists what will break first).
* Sizes are bounds: nothing is preallocated, no read goes past the announced size, an early EOF is `SizeMismatch`, a size of 0/none reads until EOF but never past `max_unknown_size` (16 GiB).
* Listings: capped at `max_dir_entries` (1,000,000), a listing that only repeats is cut after three batches. Replies: wrong id, unsolicited, duplicate, wrong kind, frame over `max_packet` (2 MiB), handle over 256 bytes,
  data longer than asked or empty, a NAME claiming more entries than bytes: all typed errors. No reply for `request_timeout` (60 s) while requests are outstanding fails the session (`Timeout`, transient).
* Server text in errors (`SftpError::Status.message`, `path`) is `Untrusted`, 200 characters.

**Errors.** `SftpError::{Status{op, code, message, path}, Unsupported, Protocol, Timeout, ConnectionLost, Ssh, Local, InvalidName, Limit, Exists, Conflict, AtomicUnavailable, ReplaceUnavailable, NoReplaceUnavailable, SourceChanged, SizeMismatch, Cancelled, SessionClosed, Internal, Partial}`; `status_code()`,
`is_no_such_file()`, `is_permission_denied()` (also true for `AtomicUnavailable`, which only arises from a refusal for want of permission), `is_transient()`. `StatusCode` keeps unknown server values.

**Limits and what is not there.** SFTP versions above 3 and the `copy-data` and `lsetstat` extensions are not used (`hardlink@openssh.com` only to publish on a server whose rename replaces). mtime has one-second resolution and a 32-bit range. A server that does not
implement `fsetstat` on a handle (rare) leaves the final mtime/mode unset (best effort). The Windows local side compiles and is unit-tested only through its pure rules; it has never run (see `docs/windows-arm64.md`).
Partial files of a source that changed (another mtime or size) are not found again by a later transfer and stay where they are (they are recognisable by `is_partial_name`). Directory modification times are not preserved
(only permission bits of local directories, after their contents). A tree restarted after a pause or failure walks again and skips what its ledger says it finished (and that is still in place).
Two *sessions* to one server cannot be recognised as the same server by the same-file check (only one session can).

### Measured

Docker loopback (OpenSSH 10 `sftp-server` in an alpine container, 24-core Linux host, local files on the host's disk), release build, `tests/sftp_bench.rs`
(`-- --ignored --nocapture --test-threads=1`; `memory_breakdown` for the memory table). **Single runs; the run-to-run spread is about 10 %.** Loopback has no latency and the container's
file system is not a disk, so these numbers show protocol and CPU cost, not what a network gives; the RTT table delays a local TCP forwarder (bandwidth unlimited, its timer puts a floor of about 2 ms under "0 ms").
"Before" is the code of the first SFTP commit (37b3e6a) run on the same machine in the same session; "after" is this branch.

How the numbers are made comparable (the first version of the benchmark was not): every transfer of ours is verified by SHA-256 of the destination against the source, outside the timed
part (a download, an upload through `sha256sum` in the container, trees by a digest of all file hashes); the negotiated cipher is `chacha20-poly1305@openssh.com` for both (the system tools are
forced to it, our client prefers it, and the system `ssh -vv` line is printed by the benchmark); our rows time the transfer on an **open session** and a separate row adds the connection
setup (31 ms for us, 125 ms for `ssh true` including process start; the system tools' rows include process start and login, as they must, which is worth about 0.1 s of the 2 s).

**Second review (ledger, ordering, directory-descriptor source walk).** The same benchmark, six runs of the code before the second review (`fix/sftp-review`) and six of this branch, interleaved on the same machine and fixture
(medians; the runs of one binary differ by 10 to 25 % from each other, the first run of this branch is low across the board, probably something else on the host, which was not investigated):

| | before | after | after / before |
|---|---|---|---|
| 1 GiB upload / download (MB/s) | 492 / 553 | 502 / 559 | +2 % / +1 % |
| 10,000 x 4 KiB upload, 1 / 4 / 8 / 16 / 32 in flight (files/s) | 1750 / 5190 / 8120 / 10970 / 12990 | 1755 / 5280 / 8550 / 9930 / 12420 | 1.00 / 1.02 / 1.05 / 0.91 / 0.96 |
| 10,000 x 4 KiB download, same (files/s) | 3140 / 9840 / 14540 / 21530 / 26740 | 3250 / 8350 / 13600 / 20340 / 24700 | 1.03 / 0.85 / 0.94 / 0.94 / 0.92 |
| list 10,000 entries (ms) | 58.7 | 58.5 | 1.00 |

Large files are unchanged. Many small files are within the spread for uploads and **about 6 % lower for downloads** (4 to 15 % depending on concurrency, in five of six paired runs for 4 in flight): each file now
also does a ledger lookup and update under a lock, registers with the per-file skip table, and reads its modification time back from the open file. That is the likely cost of the extra checks (not profiled, not tuned away).

**Simplification pass (temporary file and rename only).** The same machine and fixture, the final code against `f49797a~1` (the code just before the in-place mode, `Resume` and the backup-aside replace were removed),
`tests/sftp_bench_compare.rs` (run on both, six runs each, interleaved, medians; 1 GiB random file, 10,000 files of 4 KiB in 100 directories, `tree_concurrency` 4 and 32; every result is checked against a hash of the source outside the timed part):

| | before (`f49797a~1`) | after (final) | range of the six runs, after |
|---|---|---|---|
| 1 GiB upload | 2.27 s (451 MiB/s) | 2.39 s (428 MiB/s) | 2.18 to 3.43 s |
| 1 GiB download | 2.09 s (491 MiB/s) | 2.07 s (496 MiB/s) | 1.92 to 2.24 s |
| 10,000 x 4 KiB upload, 4 in flight | 2.23 s (4,480 files/s) | 2.22 s (4,500 files/s) | 2.09 to 2.46 s |
| 10,000 x 4 KiB download, 4 in flight | 1.17 s (8,530 files/s) | 1.16 s (8,610 files/s) | 1.07 to 1.31 s |
| 10,000 x 4 KiB upload, 32 in flight | 0.90 s (11,100 files/s) | 0.82 s (12,150 files/s) | 0.77 to 0.98 s |
| 10,000 x 4 KiB download, 32 in flight | 0.46 s (21,900 files/s) | 0.41 s (24,300 files/s) | 0.40 to 0.54 s |

No change outside the noise: the big file differs by about 5 % on upload (one slow run in the six, 3.43 s; the other five are within 2.18 to 2.42 s against 2.21 to 2.45 s before), the rest by 0 to 10 % in the faster direction. Limits: loopback to a docker
container on a busy host (other jobs were running: the load average was 7 to 19 during these runs, and one "before" run in three of the four small-file cases took two to five times as long), six runs, one machine, the container's overlay file system, the
`sftp-server` of OpenSSH; the order of the two builds alternated, but the spread between runs of one build is as large as the difference between builds.

**Fifth review (source looked at again, exclusive temporary names, probes).** The same benchmark file (`tests/sftp_bench_compare.rs`), the commit before this round (`bd1cca1`) against this branch, four runs of each,
interleaved, medians, same fixture and machine (the runs of one build differ by 5 to 25 % from each other; the host had other jobs, load average 4 to 6):

| | before | after | change |
|---|---|---|---|
| 1 GiB upload | 2.89 s | 2.60 s | -10 % (within the spread: 2.29 to 3.60 s before, 2.23 to 3.03 s after) |
| 1 GiB download | 1.90 s | 1.87 s | -2 % |
| 10,000 x 4 KiB upload, 4 in flight | 2.25 s | 2.39 s | +6 % (within the spread) |
| 10,000 x 4 KiB upload, 32 in flight | 0.86 s | 0.90 s | +5 % (within the spread) |
| **10,000 x 4 KiB download, 4 in flight** | **1.08 s** | **1.62 s** | **+50 %** (every run: 1.05 to 1.12 before, 1.46 to 1.78 after) |
| **10,000 x 4 KiB download, 32 in flight** | **0.40 s** | **0.59 s** | **+48 %** (0.39 to 0.43 before, 0.47 to 0.68 after) |

Large files are unchanged. **Small downloads from a server are about half as fast again as before**, and this is the price of fix F6: a remote source is now `fstat`ed on its handle twice per file (after the open, to compare
with the listing, and after the last byte, to see whether it changed), which are two more round trips for a file whose data is one read. A small *upload* costs nothing of the kind (a local handle's `fstat` is a system call) and
the once-per-session probe and the once-per-directory case probe are lost in the spread. Not done, because it was not asked and the checks are the point: the open-time `fstat` could be sent together with the first read
requests (it is only needed before anything is published), and the end-time one together with the last. Loopback to a container has almost no round-trip time; over a real network a small file costs two extra round trips each (a
tree of 10,000 files, 4 in flight, 20 ms away: about 100 s more), so on a slow link a tree of small files is where this shows.

One 1 GiB file (random data), default options (4 MiB in flight, 255 KiB chunks, atomic rename, mtime and mode preserved):

| tool | upload | download | peak memory |
| --- | --- | --- | --- |
| nekoterm before | 482 MB/s | 550 MB/s | 37 / 41 MB (process baseline 27.6 MB) |
| nekoterm after | 483 MB/s (470 MB/s with connection setup) | 566 MB/s | 19 / 24 MB (process baseline 10.4 MB) |
| `scp` 10.0 (SFTP mode, the default) | 475 MB/s | 511 MB/s | 9 to 14 MB |
| `scp -O` (legacy SCP protocol) | 540 MB/s | 511 MB/s | 9 to 13 MB |
| `sftp` (default 64 requests x 32 KiB) | 485 MB/s (put and get together, per direction) | | 16 MB |
| `sftp -B 258048 -R 64` | 304 MB/s (same) | | 16 MB |

All of them are bound by the container's `sftp-server` and the cipher, so they land within about 15 % of each other, and the spread between runs of one tool is as large as the spread between
tools. What the numbers support: no slower than the system tools, nothing lost to the changes of this review (before and after agree within the noise), memory bounded.

**Memory, and why other people measured 45 MB where this said 21 to 23.** `VmHWM` is the whole process, so a row carries (a) the process's baseline (a fresh test process is 4.7 MB, 7.4 MB with a connection;
in the long benchmark it was 27.6 MB before the first transfer, because the latency test ran in the same process first), (b) pages the allocator kept from earlier, larger rows (resident size does not fall back:
later rows start where earlier ones peaked), and (c) the buffers of the transfer itself: up to `2.5 x pipeline_bytes` per active file (reads in flight, the channel to the writer, writes in flight), 10 MiB at the
default, times `tree_concurrency` for a tree of big files. (a) and (b) are why a cell in the long table says 37 to 50 MB; a fresh process reproduces the old 21 to 23 MB (22.9 MB peak for the 4 MiB upload in `memory_breakdown`).
`memory_breakdown` (a fresh process, 256 MiB files; "above start" is what that run added to what was already resident): 1 MiB in flight 6.4 MB up / 4.5 MB down; 4 MiB 4.6 / 0.6 (the pages were already there from the row before);
16 MiB 29.5 / 1.2 (buffers fill only as far as the other side is slower; loopback to a local disk rarely fills them); a tree of 4 files of 64 MiB at concurrency 4 adds 31 MB, 16 files at concurrency 16 adds 126 MB
(about 8 MB per active file), concurrency 1 adds 1.8 MB. So the cost is bytes in flight times files in flight; a tree of small files costs nothing noticeable (a 4 KiB file never fills a buffer).
Raising `tree_concurrency` for big files is a memory decision; a GUI that copies many small files should raise it, one that copies big files should not.

10,000 files of 4 KiB in 100 directories, tree transfer (`tree_concurrency` is the number of files in flight), seconds before / after:

| | upload | download |
| --- | --- | --- |
| nekoterm, concurrency 1 | 5.91 / 5.54 s | 2.93 / 2.85 s |
| nekoterm, concurrency 4 (default) | 1.99 / 1.76 s | 1.00 / 1.02 s |
| nekoterm, concurrency 8 | 1.25 / 1.16 s | 0.63 / 0.63 s |
| nekoterm, concurrency 16 | 0.89 / 0.83 s | 0.44 / 0.49 s |
| nekoterm, concurrency 32 | 0.73 / 0.69 s (59 MB/s) | 0.38 / 0.35 s (119 MB/s) |
| `scp -r` | 3.2 s | 3.3 s |
| `sftp put -r` / `get -r` | 2.4 s | 3.2 s |

(A first version of the new code was up to twice as slow at concurrency 32: it read `/proc/self/status` for the umask once per file. It is read once per transfer now.)

Listing a directory of 10,000 entries (`list_dir`, best of 5, after the first): **61 ms** (before 68 ms; the system `sftp -b` doing `ls -l` takes 234 ms, but that includes process start and login).

Pipelining. The old knob was a request count (`pipeline_depth`, default 16); the new one is bytes in flight (`pipeline_bytes`, default 4 MiB), with the count as a cap. 256 MiB file, loopback, upload / download in MB/s,
by request count (255 KiB requests): depth 1: 246 / 318, 2: 333 / 463, 4: 426 / 469, 8: 432 / 485, 16: 442 / 492, 32: 451 / 506, 64: 461 / 514; by bytes in flight: 255 KiB: 265 / 339, 1 MiB: 451 / 566, 4 MiB: 513 / 560,
8 MiB: 505 / 550, 16 MiB: 503 / 566 (peak memory 26 to 29 MB up to 4 MiB, 36 MB at 8 MiB, 56 MB at 16 MiB for uploads). Request size 32, 64, 128, 255 KiB at the default: 542 / 532, 542 / 558, 538 / 571, 547 / 585.

With latency (64 MiB, upload / download in MB/s, before = 16 requests, after = 4 MiB in flight). The case the change is for is a server **without `limits@openssh.com`**, where requests are 32 KiB and 16 of them are 512 KiB in flight:

| | RTT ~2 ms | RTT 20 ms | RTT 100 ms |
| --- | --- | --- | --- |
| 255 KiB requests, 16 in flight (before) | 263 / 370 | 54 / 88 | 14.9 / 29.9 |
| 255 KiB requests, 4 MiB in flight (after, same 16) | 280 / 404 | 47 / 73 | 15.0 / 29.1 |
| 32 KiB requests, 16 in flight (before, no limits) | 11.4 / 12.3 | 8.4 / 7.9 | 3.6 / 3.8 |
| 32 KiB requests, 4 MiB in flight = 128 (after, no limits) | 256 / 364 | 46.5 / 90.9 | 14.9 / 28.2 |
| 1 MiB in flight | 22 / 25 | 14.6 / 18.2 | 6.5 / 7.3 |
| 16 MiB in flight | 205 / 416 | 47 / 89.5 | 14.8 / 31.0 |
| 255 KiB x 1, 4, 64 requests | 5.6 / 6.2, 21.9 / 26.6, 276 / 401 | 3.9 / 4.1, 14.5 / 20.6, 52 / 85 | 1.7 / 1.8, 6.4 / 7.2, 14.8 / 29.9 |

A server without `limits` was 3 to 4 times slower than it needed to be at every latency (3.6 MB/s at 100 ms) and now reaches the same plateau as one with it. The plateau itself (about 15 MB/s up and 30 MB/s down at 100 ms)
is the SSH channel window (OpenSSH offers 2 MiB to us, we offer 4 MiB: window / RTT), not the number of SFTP requests, so more bytes in flight than the window cannot help (16 MiB is the same as 4 MiB). The 20 ms column
differences between the first two rows are inside the noise of one run.

Limits of these numbers: one machine, one run per cell (about 10 % noise, more for the tiny runs), loopback, the container's overlay file system on the server side, data that does not compress, no packet loss,
no real network congestion control, an OpenSSH `sftp-server`; other servers (Windows, embedded, SFTP-only appliances) were not measured, and the 32 KiB rows emulate "no limits" by setting the chunk size, not by a real server
without the extension. System tools were measured with default settings plus the one tuned `sftp` line, not exhaustively tuned.

## SFTP tests

`tests/sftp.rs` (docker fixture: every operation, both directions, trees, symlink policies, hostile names on a real server, quota/permission errors, conflicts, resume after a cut connection, queue retry through a reconnecting provider),
`tests/sftp_review2.rs` and `tests/sftp_review3.rs` (no docker; the second and third review: one test per item of their briefs, each seen failing on the code it was written against), `tests/sftp_review5.rs` and `tests/sftp_review5_fixes.rs` (no docker; the fifth review: the four reproductions, then one test per fix: a link at a remote temporary name, in a resume, and swapped in between the look and the open; links under every policy; `rename` onto itself and without `posix-rename`; the rename probe, a server that replaces with and without a hard link, a probe interrupted by a lost connection; a source rewritten, grown or shortened during the read and between the listing and the open, both directions; "apply to all" not surviving an attempt; a case-folding remote directory), `tests/sftp_simple.rs` (no docker; the
regression tests of the simplification pass: a lost publishing answer followed by a cancel, a server without `posix-rename` refusing a replace, and resuming our own temporary file only: another ledger's, a changed tail and a
replaced file are not continued, a remote file changed since the answer is not replaced, a file skipped at its question loses the partial file of an earlier attempt), `tests/sftp_bench_compare.rs` (docker, ignored: the four throughput numbers that matter, for running on two builds one after the other), `tests/sftp_random.rs` (no docker; long random
sequences of pause, resume, cancel, requeue, transfer again, connection loss, skipped files and conflict answers on trees, local to local, upload and download against the scripted server, **with
the user acting on the destination during pauses and, since review 5, while a pass runs** (create the name being copied, plant a symbolic link at a visible temporary name that points at a sentinel file outside the destination, which must never change; the destination must hold no link the test did not plant), a server whose plain rename replaces (with and without `hardlink@openssh.com`), sources rewritten while they are copied (every destination file is one complete version, never a mix), no blanket excuse for an "Overwrite all" (it covers what the user did before the answer and within the attempt it was given in), and the original scenarios: (delete a file, replace it by one of the same or another size, create `x (1)`, create a name that looks like a temporary), pre-existing files at
destinations, at `x (1)` and at temporary-looking names, a server that refuses hidden names and one without `posix-rename` (where a replace of an existing file must fail and leave it alone), names that
collide in case or look like temporaries, and a checker that knows the conflict policy and every answer given: under Skip the user's file is byte for byte unchanged, under Rename both exist, only
Overwrite may replace and then only by the complete copy, and what the user did last is what survives unless a decision made after it says otherwise; `CleanedUp` is checked directly
(no temporary of ours when it is seen, nothing changes afterwards); `NEKOTERM_RANDOM_SEEDS` seeds from `NEKOTERM_RANDOM_BASE`), `tests/mutation/` (not in CI: breaks one rule of the engine at a time and
checks that the randomised test fails, see its README), the ledger's own unit tests (`partial.rs`, one per invariant, including a randomised model test),
`tests/sftp_review.rs` (no docker; the regression tests for the independent review, on a scripted in-memory SFTP server, `tests/common/scripted_sftp.rs`: a small file system with a per-request hook that can answer, park, drop or kill;
`tests/sftp_scripted_client.rs` holds the protocol-level ones, `tests/ssh_proxy_command.rs` the ProxyCommand diagnostics), `tests/sftp_hostile.rs` (no docker: `common/hostile.rs` extended with an SFTP subsystem whose replies a test scripts frame by frame), unit tests in `ssh/sftp/*` (wire, name sanitising for both OS rule sets, progress/ETA/limiter maths,
the queue state machine and a control storm, protocol-level hostile peers over an in-memory stream). The fixture gained `openssh-sftp-server`, a `Subsystem sftp` line in every sshd config, and a 2 MiB tmpfs at `/quota` on the bastion
(the "disk full" case). `/srv` is root's: "permission denied".

### Tests

`cargo test --release -p nekoterm-core --features ssh` (the GUI crate enables the feature, so `cargo test --workspace` runs it too).
The docker-based integration tests (`tests/ssh_auth.rs`, `ssh_session.rs`, `ssh_network.rs`, `ssh_isolation.rs`, `ssh_leaks.rs`) need docker (or
podman: `NEKOTERM_FIXTURE_RUNTIME=podman`). **A missing fixture is a test failure**, so a runner without docker cannot pass vacuously; set
`NEKOTERM_SSH_TESTS=skip` to skip those tests on purpose (they then print SKIPPED and pass). `tests/ssh_security.rs` needs no docker: it runs a
small hostile server built on russh's server side (impersonating keyboard-interactive prompts, banner floods, X11/agent/session channel
opens, forwarded-tcpip routing and caps, forwards after connection loss, SOCKS limits). `tests/fixture/fixture.sh start|stop|env` builds an alpine OpenSSH image, generates
throwaway keys under `target/ssh-fixture/` (never touching `~/.ssh`), and runs:

* container `bastion`: sshd on five ports (modern defaults; legacy algorithms only: `diffie-hellman-group14-sha1`, `aes128-cbc`, `hmac-sha1`,
  `ssh-rsa`; publickey+keyboard-interactive chain; keyboard-interactive only; certificate-only), a web server and an echo service on its loopback;
* container `inner`: sshd reachable only from the bastion (internal docker network): the jump-host target;
* container `bastion-mp`: PAM stack that asks for the password and then a verification code (multi-round, echo and no-echo prompts).

Containers remove themselves after an hour; `fixture.sh stop` removes them and the generated files.

## One session API for the GUI (`stream`), telnet, serial and session logging

`stream` is the one path a GUI drives every session kind through. A constructor per kind returns
`(Box<dyn ByteSession>, tokio::sync::mpsc::Receiver<SessionEvent>)` and never blocks and never fails:

```rust
use nekoterm_core::stream::*;
let (s, mut rx) = spawn_pty("tab-1", SpawnSpec::default_shell(80, 24));      // local shell
let (s, mut rx) = connect_telnet("router", 23, TelnetOptions::new(80, 24));  // feature telnet
let (s, mut rx) = open_serial("/dev/ttyUSB0", SerialOptions::new(115_200));  // feature serial
let (s, mut rx) = adopt_ssh_shell(shell, shell_events);                      // feature ssh: a shell from SshConnection::open_shell
```

A session that cannot start (bad host, busy port, no such shell) is still returned; its failure is the final event.

- `ByteSession` (object safe): `kind()`, `state() -> SessionState` (`Connecting`, `Running`, `Closing`,
  `Ended(SessionEnd)`), `try_write` (non-blocking, false when full, not connected yet, or gone), `write(..).await`,
  `write_blocking`, `resize`, `close()` (never blocks, repeatable), `as_any()` / `downcast_ref::<T>()` for per-kind
  controls (`SerialSession`: DTR, RTS, BREAK, baud, identity, link; `TelnetSession`: `negotiated()`, `login_state()`;
  `PtySession::inner()`, `SshShell::inner()`).
- `SessionEvent`: `Data(Bytes)` (output, in order, bounded channel = backpressure), `Echo(Bytes)` (local echo of typed
  text: not output, never logged as output), `Notice(Notice)` (a message from NekoTerm itself: serial link lost or back,
  a different USB device refused; never text from the remote side), `StateChanged(StateChange)` (`Connecting`,
  `Connected`, `LinkDown`, `LinkUp`, `Negotiated(..)` on every change of the telnet options including the server taking
  over echo, `Login(..)` automation progress), `End(SessionEnd)` exactly once, last, after all output.
- `SessionEnd` keeps the exit information structured: `Exited(i32)`, `Signaled(Signal::Number | Signal::Name)`,
  `Terminated(u32)` (Windows NTSTATUS), `ClosedLocally`, `ClosedByRemote`, `Failed(String)`.
- PTY and SSH are adapted at the edge (one forwarding thread each, converting events; nothing in `pty/` or `ssh/`
  changed). Telnet and serial produce `SessionEvent`s natively from the shared engine in `src/stream/engine.rs`.
- Telnet and serial are connected on a helper thread: `StateChanged(Connected)` says when input is accepted; `close()`
  while connecting ends the session at once. For a proxy, `TelnetSession::connect_with(opts, connector)` runs your
  handshake inside the same cancellable `Connecting` state.

Under the shared shape the engine gives: output frames through the PTY coalescer (idle-gap flush, 10 ms window, UTF-8
tail hold), bounded input (256 chunks plus a 256 KiB writer queue), a control lane for protocol replies that is never
behind typing, one lifecycle value behind one lock.

- `telnet/`: `TelnetSession::connect(host, port, TelnetOptions)`, `connect_with`, `start(TcpStream, ..)`. IAC state machine
  robust to any chunking, RFC 1143 option negotiation (BINARY, ECHO, SGA, TTYPE, NAWS, NEW-ENVIRON with only configured
  variables; everything else refused), per-option negotiation and subnegotiation rate limits, identical subnegotiation
  requests answered once per chunk, capped replies, unanswered negotiations fall back to off after 10 s
  (`Negotiated::negotiation_timeouts`), connect bursts that never end in a NUL byte (busybox telnetd drops such a read).
  Optional prompt-driven login: prompt text (escape sequences removed first) never reaches the secret callback, answers
  go through the input queue in order with typing, `Done` means written, and by default a password is only sent once the
  server has negotiated WILL ECHO (`LoginScript::require_remote_echo`; a server that echoes the password anyway puts it
  in output logs).
- `serial/`: `list_ports()` (descriptions go through the same hidden-character rule as the SSH prompter) and
  `SerialSession::open(port, SerialOptions)`: baud (any), data bits, parity, stop bits, flow control, DTR/RTS, serialised
  BREAK, line-ending translation both ways, local echo (only for input that really reached the port), optional reconnect
  that refuses a different USB device at the same name (`Reconnect::same_device_only`).
- `log/`: `SessionLog` (raw or escape-stripped text that is valid UTF-8 without control characters, runaway escape
  strings capped, timestamps at arrival, rotation, private files that must be regular, ours and singly linked, bounded
  queue with counted drops, drop never blocks, `finish_timeout`, typed input never logged unless
  `LogConfig::log_input()`). `SessionLog::event(&SessionEvent)` logs `Data` only.

Dependency licences: `docs/licences.md`. Windows notes for these modules: `docs/windows-arm64.md`.

Tests: `tests/telnet_docker.rs` needs Docker (`tests/fixture/telnet-fixture.sh`; `NEKOTERM_TELNET_TESTS=skip`
skips on purpose; run `tests/fixture/telnet-fixture.sh stop` afterwards; CI runs it through `scripts/ci/telnet-tests.sh`);
`tests/session_unified.rs` checks the one-final-event guarantee for all four kinds (its SSH part needs the SSH fixture).
Throughput numbers:
`cargo test --release --test stream_bench -- --ignored --nocapture --test-threads 1`.
