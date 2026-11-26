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

SFTP, X11 forwarding, agent forwarding, zmodem, bookmarks and saved passwords. The seams are there: `SshConnection::open_session_channel_owned()`
returns a `SessionChannel` for `request_subsystem("sftp")` (then `into_stream()`), `open_direct_tcpip`, and `ConnectOptions` is serde.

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
