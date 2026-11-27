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

### X11 forwarding

Engine only (`src/ssh/x11/`); there is no screen for it yet, so the app forces `forward_x11 = false` whatever ssh_config says (see "Before the app switches it on" below). Set `ConnectOptions::forward_x11` (ssh_config `ForwardX11`) and every
shell or command session of the connection sends `x11-req` before its shell, as `ssh -X` does.

```rust
let mut o = ConnectOptions::new("host", 22, "me");
o.forward_x11 = true;                  // ForwardX11 yes
o.forward_x11_trusted = false;         // ForwardX11Trusted: false is `ssh -X` (restricted), true is `ssh -Y`
o.forward_x11_timeout_secs = None;     // ForwardX11Timeout: None = OpenSSH default, Some(0) = never
o.x11_display = None;                  // None = $DISPLAY (Windows: localhost:0 when unset)
o.allow_remote_display = false;        // a display on another machine is refused (the cookie would cross the network in plaintext)
o.x11_xauthority = None;               // None = $XAUTHORITY, else ~/.Xauthority
let conn = SshConnection::connect(&o, prompter).await?;
let mut events = conn.x11_events().unwrap();   // tokio broadcast::Receiver<X11Event>, subscribe before the first shell
let (shell, rx) = conn.open_shell(&conn.shell_defaults()).await?;   // sends the request
conn.x11_status();                     // Option<X11Status>: poll instead of (or besides) the events
```

* **What a UI can show.** `X11Event`: `Requested`, `Active`, `RefusedByServer` (the session goes on without forwarding),
  `Unavailable(why)` (forwarding could not be set up for this session, which then goes on without it: no display, bad display name,
  display on another machine, no local X server, unusable authority file, restricted mode not available, or the restricted authorization
  was lost because the X server restarted), `Windows { open }` ("N windows open": X connections, about one per application; sent in the order
  the count changed, so it never goes backwards), `ChannelRefused(X11Refusal)` (`NotRequested`, `TooManyChannels`, `Expired`, `WrongCookie`,
  `WrongProtocol`, `MalformedSetup`, `SetupTimeout`, `NoLocalServer` ("refused: no local X server"), `AuthFile`, `LocalServerDenied`,
  `RestrictedLost`), `ChannelsRefused { count, first, last }` (refusals are reported one by one at most once a second; the rest of a burst is
  summed up here: how many, and the first and last reason), `Ended` (once each time the last session that had forwarding ends). `X11Status`
  carries the state, derived from the sessions that have forwarding and the windows that are open
  (`NotRequested | Requested | Active | RefusedByServer | Unavailable | Ended | EndedWindowsOpen | Stopped`; `EndedWindowsOpen` is "the session
  ended, N windows are still open"), open and total windows (a connection the local X server refused is a refused channel, not a window),
  the number of refused channels, the last refusal and bytes each way. `X11Refusal` implements `Display` for the text; `LocalServerDenied` carries the local
  server's own wording as `Untrusted`. The events channel is bounded (64): a subscriber that falls behind loses the oldest, `x11_status()` is the truth.
* **Parsed from ssh_config:** `ForwardX11`, `ForwardX11Trusted`, `ForwardX11Timeout` (`90`, `20m`, `1h30m`; a value that does not parse is
  a warning), `XAuthLocation` (recorded and unused: no `xauth` program is ever started). CLI meaning to document in a UI: `-X` is
  `ForwardX11 yes` with `ForwardX11Trusted no`, `-Y` is both `yes`. `ForwardX11Trusted` defaults to `no` here as in OpenSSH.
* **Local X server.** From the display name: `:N` / `unix:N` is the platform's local transport (Unix: the Linux abstract socket, then
  `/tmp/.X11-unix/XN`; Windows: TCP `127.0.0.1:6000+N`, the address and never the name `localhost`), `host:N` and `[v6]:N` is TCP to
  `host:6000+N`, `/path/name:N` (macOS launchd style) is that Unix socket. The platform choice lives in one seam,
  `platform::connect_local_x11`. A TCP host is resolved once (`localhost` is `127.0.0.1` without asking the resolver); the same addresses
  choose the cookie from the authority file and are connected to. **A display on another machine is refused** (`RemoteDisplay`) unless
  `allow_remote_display` is set: the X connection setup carries the cookie in plaintext, so across a network anyone on the path could
  take it (and with it the user's X session in trusted mode). Loopback addresses and Unix sockets are always allowed.
* **Authentication spoofing.** The server is given only a random 128-bit *fake* cookie (`MIT-MAGIC-COOKIE-1`). On every X11 channel the
  first bytes must be an X connection setup that parses (either byte order, padding, name and data at most 256 bytes each, finished
  within 3 s) and carries exactly the fake cookie (constant-time comparison). Only then is the local X server contacted, with the real
  cookie put in the setup's place; bytes the client pipelined behind its setup follow unchanged. Anything else closes the channel and is
  reported; the X server never sees it. The real cookie comes from the Xauthority file read at that moment (format parsed in
  `x11/xauth.rs`: `Local`, `LocalHost`, `Wild`, `Internet`, `Internet6` families, display number, first match wins as in libXau),
  never cached, held in zeroed memory, absent from every `Debug`, error and log. No matching entry: the setup goes out without
  authorization, and a server that requires one answers "failed", which is reported as `LocalServerDenied { had_cookie: false }`.
  A damaged or unreadable authority file is `AuthFile` and the channel is refused.
* **Restricted mode (`-X`, `ForwardX11Trusted no`, the default) is implemented**, without `xauth` or an X library: at the first session
  the engine speaks the X SECURITY extension itself (`QueryExtension`, then `SecurityGenerateAuthorization`, untrusted, with the timeout)
  and uses the cookie it gets. If that cannot be had (no local X server, no SECURITY extension, it refuses, the authority file is
  unusable), the shell **opens without X11**: no `x11-req` is sent, the state is `Unavailable` and `last_refusal` is
  `RestrictedUnavailable` (the text says why and names `ForwardX11Trusted yes`) or `NoLocalServer` / `AuthFile`, and an `Unavailable` event is sent.
  It never falls back to trusted behaviour. The generating connection to the X server is held open for as long as forwarding lives and
  watched: if it ends (the X server was restarted), the cookie is marked invalid, the state becomes `Unavailable` with
  `RestrictedLost`, channels from the remote side are refused (never served with the user's own cookie), and the next shell or command
  session makes a new restricted cookie. Measured on Xvfb: a generated cookie stops working when its timeout passes *idle* (unused and
  no client holding it), or when the generating connection and every client that connected with it are gone; while a client that
  connected with it is still connected it stays valid even if the generating connection closes, and a cookie that is in use does
  not expire at the timeout.
* **Limits.** 64 X11 channels open at once (`MAX_X11_CHANNELS`; the 65th is refused), each bounded by the 4 MiB channel window, setup within
  3 s (`X11_SETUP_TIMEOUT`; a channel that has not authenticated holds one of the 64 slots, a real client's setup arrives within milliseconds: measured at most 0.8 ms on loopback), `ForwardX11Timeout` (untrusted default 20 minutes, trusted default none): later channels are refused
  with `Expired` and the generated cookie expires with it. The clock starts when the server accepts the first request. The authority file is opened without blocking, must be a regular file of at most 1 MiB, and is read with a time limit; a FIFO or an oversized file is `AuthFile`, never a hang. A channel arriving when no live session requested forwarding is rejected (`NotRequested`).
* **Flow control** is the other forwards' discipline: window goes back to the server only after the bytes were written to the local X
  server, and the local server is read only while the server's window has room. A remote client that never reads, or a local server that
  never reads, stalls only that channel.

**Security model.** With `-Y` (trusted) a program on the remote host that can read the user's `~/.Xauthority` entry (or the fake cookie in
the remote session) has the full power of the local user's X session: it can read the screen and every window, log keystrokes (including
passwords typed into other windows), inject keystrokes and mouse input (so run commands in a local terminal), and set the clipboard. Use it
only for hosts as trusted as the local machine.

With `-X` (restricted) the X server enforces the SECURITY extension for the connection. Measured on Xvfb with a client that holds a
generated untrusted cookie (a trusted client owning windows and the clipboard was the other party):

* *Allowed* (restricted clients can still do these): list all windows (`QueryTree` on the root), read other clients' window titles
  (`GetProperty WM_NAME`), `GetSelectionOwner`, take clipboard ownership (`SetSelectionOwner CLIPBOARD`: the user's next paste can be the
  remote program's text), `QueryPointer`, and `ConvertSelection` on a selection another client owns: the owner receives the
  `SelectionRequest` and, as every ordinary clipboard owner does, answers it, so **the clipboard contents reach a restricted client**
  (checked: the answer was written into the restricted client's window and it read it back). They can also draw windows (a fake password
  prompt is possible) and exhaust server resources.
* *Denied*: `GetImage` on the root or on other clients' windows (BadAccess), `GrabKeyboard`, the XTEST, RECORD and XInput extensions
  (hidden: `QueryExtension` says they are absent), `QueryKeymap` (answered with zeroes), `SendEvent` to other clients' windows,
  `ReparentWindow` and `KillClient` on other clients' windows. A test pins the denied set (`GetImage`, `GrabKeyboard`, XTEST, RECORD,
  XInput) so a change that weakens it fails.

SECURITY is old and OpenSSH's own manual says `-X` is not a guarantee. What the remote host can *never* do in either mode: obtain the
real cookie (it is never sent), keep access after the SSH session ends (the fake cookie is useless without the SSH channel; a restricted
cookie stays valid while an X client that uses it is connected, and stops working when it is idle for the timeout or after the
connection that made it and every user of it are gone), or open channels without having been asked (rejected before they exist) or
without the fake cookie (closed before the X server is touched). Text from the server (the originator address of an X11 channel) is not
used or shown. Windows that were open when the session ended keep working until their programs close them (`EndedWindowsOpen`).

**Before the app switches it on.** The app forces `forward_x11 = false` for every bookmark and quick connect (`force_x11_off` in
`crates/nekoterm/src/connect/mapping.rs`, also applied in `ssh_view::resolve`), because ssh_config's `Host * / ForwardX11 yes` is common and
nothing in the app shows it. Remove that call only together with a screen that shows: a per-tab indicator that says whether forwarding is
trusted or restricted (and `Unavailable` / refused-by-server with the reason); where the setting came from (this bookmark, ssh_config
file and line, command line); a first-use confirmation for **trusted** mode, per host, before the first trusted request to it; the number
of windows open (and "ended, N windows open"); and refusals, rate limited (`ChannelRefused` then the summed `ChannelsRefused`), not one
line per attempt.

**Per OS.** Linux: Xorg, or Xwayland on a Wayland desktop (Xwayland may not provide the SECURITY extension; where it does not, `-X` is refused with the error above and
`-Y` must be chosen on purpose; `$DISPLAY` is set by the session). macOS: needs XQuartz (`$DISPLAY` is a launchd socket path, handled as
a Unix socket). Windows: needs an X server application (VcXsrv, X410, ...) that listens on TCP
`127.0.0.1:6000+N` with access allowed for the local user; `$DISPLAY` is normally unset, so `localhost:0` is assumed (connected to as `127.0.0.1`, never by name). Two limits: when no X server is running, another local user can listen on that port and would receive the connection and the cookie in it (a TCP loopback display has no owner check); and the authority file's `Local` entries are matched against `%COMPUTERNAME%`, which can differ in case or spelling from the name an X server writes there, in which case the entry is not found; these servers use no
Xauthority file by default (the setup is then sent without authorization), and it is not known which implement SECURITY, so `-X` may need `-Y` there.
The remote host needs `X11Forwarding yes` in `sshd_config` and `xauth` installed.

**Measured** (Linux x86_64, release build, loopback to a docker sshd on the same machine, Xvfb with software rendering; indicative):
a 32-byte round trip through the forward has a median of 124-136 us (p99 207-275 us) against 77-83 us for a plain `direct-tcpip` echo
channel to the same host, i.e. about 45-55 us added by the sshd proxy channel and this relay; bulk bytes toward the X server run at
280-289 MB/s (256 MiB in 0.93-0.96 s, RSS +5-7 MB). A client flooding a server that reads nothing is stopped after about 14 MiB (RSS +6 MB)
and a local server flooding a client that reads nothing after about 12 MiB (RSS flat); everything accepted arrives once the reader resumes.
32 concurrent `xdpyinfo` clients all succeed. Not measured: server-to-client bulk rate, a real remote WAN link (latency there is
dominated by the network, not this relay), many windows of a real toolkit application, GPU-accelerated or shared-memory (MIT-SHM, DRI) paths
(those cannot be forwarded, as with OpenSSH).

**Unverified.** Run on Linux only. Nothing here has run on macOS (XQuartz socket form and cookie matching are written from the format, not
tested; whether XQuartz provides SECURITY is not known), or on Windows at run time (it cross-compiles; the TCP path to a Windows X server, `COMPUTERNAME` for `Local` entries and
VcXsrv/X410 behaviour are untested). Restricted mode was checked against Xvfb (xorg-server) only; Xwayland, XQuartz, VcXsrv and X410 may
differ. OpenSSH's `sshd` was the only remote server tried. `single-connection` is not used. X authorization protocols other than
`MIT-MAGIC-COOKIE-1` (XDM-AUTHORIZATION-1, MIT-KERBEROS) are not supported. No UI shows any of this yet.

### Not implemented (this milestone)

SFTP, agent forwarding, zmodem, bookmarks and saved passwords. The seams are there: `SshConnection::open_session_channel_owned()`
returns a `SessionChannel` for `request_subsystem("sftp")` (then `into_stream()`), `open_direct_tcpip`, and `ConnectOptions` is serde.

### Tests

`cargo test --release -p nekoterm-core --features ssh` (the GUI crate enables the feature, so `cargo test --workspace` runs it too).
The docker-based integration tests (`tests/ssh_auth.rs`, `ssh_session.rs`, `ssh_network.rs`, `ssh_isolation.rs`, `ssh_leaks.rs`) need docker (or
podman: `NEKOTERM_FIXTURE_RUNTIME=podman`). **A missing fixture is a test failure**, so a runner without docker cannot pass vacuously; set
`NEKOTERM_SSH_TESTS=skip` to skip those tests on purpose (they then print SKIPPED and pass). `tests/ssh_x11.rs` forwards real `xdpyinfo` clients from the fixture to an Xvfb the test starts (install `xvfb`), and attacks the X11 side with the hostile server and a fake X server (most of those need neither docker nor Xvfb; the one that runs a real X server skips with the rest); `tests/ssh_security.rs` needs no docker: it runs a
small hostile server built on russh's server side (impersonating keyboard-interactive prompts, banner floods, X11/agent/session channel
opens, forwarded-tcpip routing and caps, forwards after connection loss, SOCKS limits). `tests/fixture/fixture.sh start|stop|env` builds an alpine OpenSSH image, generates
throwaway keys under `target/ssh-fixture/` (never touching `~/.ssh`), and runs:

* container `bastion`: sshd on five ports (modern defaults; legacy algorithms only: `diffie-hellman-group14-sha1`, `aes128-cbc`, `hmac-sha1`,
  `ssh-rsa`; publickey+keyboard-interactive chain; keyboard-interactive only; certificate-only), a web server and an echo service on its loopback;
* container `inner`: sshd reachable only from the bastion (internal docker network): the jump-host target;
* container `bastion-mp`: PAM stack that asks for the password and then a verification code (multi-round, echo and no-echo prompts).

Containers remove themselves after an hour; `fixture.sh stop` removes them and the generated files.

## Shell integration (`shell_integration`)

UI-free parsing for what a shell reports about itself; the app wires it to the terminal (README, "Shell integration").

* The rule, at the top of `shell_integration/mod.rs`: terminal output never chooses a directory the app acts on. A reported
  directory is display text; the only directory a new shell starts in is an `OsDir` from the OS (`platform::foreground`).
* `cwd`: `parse_osc7` (`file://host/path`, percent-decoding, a host other than this machine's name, `localhost` or empty is kept as the
  remote host) and `parse_osc9_9`. Bounded (4096 bytes of decoded path, 255 of host), valid UTF-8 only, control and direction
  characters removed with `altered` set, network-style paths (`\\host\share`, `//host/share`, `\\?\`, `\\.\`) refused.
  `WorkingDir::{display, leaf}`: no method gives a filesystem path, and the source file uses no path type (tested).
* `osc::OscScanner`: finds OSC 7, 9;9 and 133 in a byte stream without altering it, across reads. `scan` stops right after each
  sequence so the caller can feed the emulator exactly that far and then read its cursor. Other OSCs are skipped uncollected and
  one over 12,800 bytes is dropped; a stream with no ESC costs one `memchr`.
* `marks::MarkTracker`: the OSC 133 state machine over `LineId`s (lines that keep their number while they scroll), bounded to 2,000
  records; ordering rules are in the module comment and tested (out of order, missing, repeated, overwritten, trimmed, remapped).
* `platform::foreground(shell_pid)` -> `Foreground { group, shell_is_foreground, cwd: OsDir }` (Linux: `/proc/<pid>/stat` field
  `tpgid`, then `/proc/<group>/cwd`; `None` on Windows and macOS, where new shells start in the default directory),
  `platform::foreground_group` and `platform::local_hostname()`.
* The spawn (`pty/unix_spawn.rs`) checks the start directory on a helper thread with a 400 ms limit (a dead network mount
  must not freeze the interface) and tries start directory, then home, in the child: a directory that cannot be entered no
  longer fails the tab.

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

## In-band file transfer (`inband` feature)

`nekoterm_core::inband` moves files over a terminal session: the protocols a user starts by running `rz`/`sz`
(ZMODEM), `rx`/`sx` (XMODEM, XMODEM-CRC, XMODEM-1K), `rb`/`sb` (YMODEM, YMODEM-G) and `trz`/`tsz` (trzsz) on the
remote side. It is an engine without UI. The feature adds no crates (it uses `base64`, already in the tree, and
`tokio`'s `time`, `rt` and `macros`); protocols are written from Forsberg's ZMODEM and XMODEM/YMODEM documents.
trzsz has no published protocol description (see "trzsz" below for what was consulted).

Layers, each usable alone:

| layer | what it is |
| --- | --- |
| `Detector` | in the output path; finds a ZMODEM or trzsz start across any chunk boundary; ordinary output is never copied |
| `Machine` | one transfer as a sans-IO state machine: `input(bytes)`, `tick()`, `pump()`, `control()`, `deadline()`; `zmodem`, `xmodem` (also YMODEM) and `trzsz` each have a `Sender` and a `Receiver` |
| `FileSink` / `FileSource` | where files go to and come from, a chunk at a time (`DirSink`/`DirSource` for the filesystem, `MemSink`/`MemSource` for tests) |
| `attach` | the async driver between a session's `Receiver<SessionEvent>` and the GUI; events out are `InbandEvent::{Session, Transfer { id, event }, ControlIgnored}` |

### Wiring it between a `ByteSession` and files

```rust
use nekoterm_core::inband::*;
use nekoterm_core::stream::{spawn_pty, SessionEvent};
use std::sync::Arc;

let (session, rx) = spawn_pty("tab-1", spec);               // any kind: pty, ssh, telnet, serial
let session: Arc<dyn nekoterm_core::stream::ByteSession> = Arc::from(session);
let mut ib = attach(session, rx, InbandOptions::default()); // inside a Tokio runtime

while let Some(ev) = ib.events.recv().await {
    match ev {
        InbandEvent::Session(SessionEvent::Data(b)) => terminal.feed(&b),    // ordinary output, same Bytes as before
        InbandEvent::Session(other) => handle(other),
        InbandEvent::Transfer { id, event: TransferEvent::Offered(o) } => match o.direction {
            Direction::Download => ib.control.accept(id, Role::Receive(Box::new(
                DirSink::new(dir, Collision::Rename)))),                       // no dotfiles, no directories unless asked (below)
            Direction::Upload => ib.control.accept(id, Role::Send(vec![DirSource::file(path)?])),
        },
        InbandEvent::Transfer { id, event: TransferEvent::Progress { index, bytes, total, rate_bps } } => ui.progress(id, index, bytes, total, rate_bps),
        InbandEvent::Transfer { id, event: TransferEvent::CarriesDirectories } => ui.ask_stop_if_unwanted(id), // trzsz tells only after the accept
        InbandEvent::Transfer { event: TransferEvent::Finished { .. } | TransferEvent::Cancelled { .. } | TransferEvent::Failed(_) | TransferEvent::OfferExpired, .. } => ui.done(),
        InbandEvent::ControlIgnored(i) => log(i),                              // a control that did not apply: nothing changed
        _ => {}
    };
}
// XMODEM and YMODEM have no signature: the user runs `rx`/`sb`/... and then asks for the transfer.
let id = ib.control.start(Protocol::Ymodem { g: false }, Role::Receive(sink)).expect("driver is running");
// ib.control.skip(id), .cancel(id), .decline(id, abort_remote), .pause_detection(), .resume_detection()
```

Every offer and transfer has an id (`TransferId`, a `u64`); every `InbandEvent::Transfer` carries it, and `accept`, `decline`,
`skip` and `cancel` name the offer or transfer they answer (`start` returns the id its events will carry). A control that does
not apply to the current state changes nothing and is answered with `InbandEvent::ControlIgnored { control, id, reason }`
(`UnknownId`: not the current offer or transfer, for example a double click after it ended; `NotOffered`: `accept` or `decline`
for a transfer that already runs; `NotRunning`: `skip` for an offer; `Busy`: `start` while an offer is pending, a transfer runs or
the terminal is being restored). That event is never final and never disturbs the offer or transfer.

Events (`TransferEvent`): `Offered(Offer { direction, protocol, files, source })` (nothing is sent or written until the
caller answers; ZMODEM, XMODEM and trzsz announce names after the accept, so `files` is normally empty and each file
shows up as `FileStarted { index, name, size, resumed_from }`; `resumed_from` is non-zero only when this side *sends* and the
remote asked to continue a partial file), `Progress { index, bytes, total, rate_bps }` (at most about
ten per second per file plus the last one), `FileDone { index, name, result: Done | Skipped | Failed(reason) }`,
`CarriesDirectories` (not final, at most once: the batch turns out to carry directories), and exactly one of
`Finished { files_ok, files_skipped, files_failed, bytes, confirmed }`, `Cancelled { by_user }`, `Failed(FailReason)`,
`OfferExpired` (nobody answered the offer within `offer_timeout`; nothing was sent; the held output was shown).
`Finished.confirmed` is false only for an XMODEM or YMODEM upload whose last EOT or closing header was never acknowledged
(the receiver left or went silent): show "sent, not confirmed", not success. Text the receiver printed instead is handed back
as ordinary output.
Controls: `accept(id, Role)`, `decline(id, abort_remote)`, `skip(id)`, `cancel(id)`, `start(protocol, role) -> Option<id>`,
`pause_detection()`, `resume_detection()`.

#### What the UI must choose

* **Who chooses the names.** For a download the *remote* picks every file name, and the user has not seen any of them when
  the transfer starts. Under `Collision::Overwrite` the remote therefore decides which of the user's files are replaced:
  say so in the UI, or use **`Collision::Ask` (recommended)**. `Ask` pauses before the first byte of a file whose final name
  exists and asks per file (`AskRequest`: the sanitised name, capped and to be shown as untrusted plain text, and the claimed
  size; answer `AskAnswer::{Overwrite, Rename, Skip}` from any thread; no answer within the timeout, or no handler: the file is
  skipped). The sink waits inside `open`, so the transfer (and the driver task) is blocked until the answer or the timeout
  (default 10 s, at most 20 s, below the 30 s stall timeout; use a multi-threaded runtime). Whether the remote tool waits that
  long was **not measured**: the container tests do not cover `Ask`; a tool that gives up earlier ends the transfer through
  its own timeout. Even `Overwrite` (and an "overwrite" answer) never replaces a file this same batch has written (two remote
  names that map to one local name, also after sanitising; names are compared case-folded, so a case-insensitive file system
  cannot be tricked either), and `Overwrite` never replaces a name that sanitising or `HiddenNames::Prefix` changed
  (`FileMeta::name_changed`): those fall back to `Rename`, and `FileDone { stored_as }` says the name used.
* **The destination** (`DirSink`): `Collision` has no default (`Skip`, `Rename`, `Overwrite`, `Ask`). `HiddenNames` defaults to
  `Refuse`: a remote file whose name starts with a dot (`.bashrc`, `.ssh`) fails with a message; `HiddenNames::Prefix` stores
  it as `_.bashrc`. Directories are refused unless `DirSink::allow_directories(true)`: with it a received tree is created
  with a fresh top-level directory, never merged into an existing one (under `Rename` a colliding top-level directory becomes
  `name (1)`; under `Skip`, `Overwrite` and `Ask` it is refused). A UI that offers "receive a folder" must pass `allow_directories(true)`
  and say what will happen to an existing folder. trzsz announces that a batch carries directories only after the accept: watch
  for `TransferEvent::CarriesDirectories` and call `cancel(id)` if the user did not ask for a folder (a default sink would fail
  the entries anyway).
* **Nothing is resumed on receive.** Every received file starts from zero in a temporary file only the sink creates
  (`.nekoterm-recv-<random>.part`, exclusive open, never an existing file), is published by a no-replace link (`Overwrite`
  excepted; where links fail, as on FAT or exFAT, by the platform's no-replace rename: Linux `renameat2(RENAME_NOREPLACE)`,
  macOS `renamex_np(RENAME_EXCL)`, Windows `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`; where there is none the file
  fails with a clear error, it never replaces), a name that appears in the gap moves to the next counter under `Rename`, and the
  temporary file is removed when a transfer is cut or fails, but only while it is still the file the sink created (device and
  inode; best effort on Windows). The directories a cut or failed tree transfer created are removed again if they are empty.
  `list_leftover_temp_files(dir)` lists the temporary files a crash left behind (it only lists; deleting is the UI's choice). The receiver never reports an existing file's
  length to the remote. (Sending still starts where the remote asks: that is the protocol.)
* **Offer storms.** After an offer is declined (without aborting the remote) or expires, no new offer is made until
  `InbandOptions::quiet_after_decline` (default 5 s) has passed without a chunk of output that contains a signature, and the
  rest of the output that was held is shown without being scanned. At most one unanswered offer per
  `min_offer_interval` (default 2 s); signatures in between are ordinary output. Held output is therefore never delayed by more
  than one `offer_timeout` (30 s) for a burst. A UI should offer a "stop asking in this tab" switch (`pause_detection()`,
  `resume_detection()`) and may show `OfferExpired` as "the offer timed out". Declining *with* abort and accepting do not start
  a quiet period.
* **Link loss.** A session `StateChanged` to `Connecting` or `LinkDown` while an offer or a transfer is in flight ends it at
  once with the final event `Failed(FailReason::LinkLost)` (an offer too: not `Cancelled`), before the state change is
  forwarded. The output an offer was holding is then shown as it is, without looking for signatures, and the state change
  follows it in its place; no offer starts while the link is down (until `Connected` or `LinkUp`). A session that ends during
  an offer ends it with `Cancelled { by_user: false }` and shows the held output the same way.

### Detection

Signatures: ZMODEM `**\x18B00` (ZRQINIT: the remote sends) and `**\x18B01` (ZRINIT: the remote receives), trzsz
`::TRZSZ:TRANSFER:<S|R|D>:` (S: `tsz` sends, R/D: `trz` receives). The hot path is one branch-free pass over the chunk for the
two rare bytes `0x18` and `Z` (it vectorises) plus a look at the last 18 bytes. Only when a chunk ends in something that could
still become a signature (`*`, `**`, `::TR`, ...) are those bytes (at most 18) withheld, for at most
`DetectorConfig::hold_timeout` (30 ms): the next chunk completes or breaks the match, or the timer hands them back; a
match that fails returns the bytes unchanged and in order. A signature in ordinary output (a `cat` of a captured session)
only produces an *offer*: if the caller declines with `decline(id, false)` everything after the signature is shown as
ordinary output, in order and exactly once; an offer nobody answers ends with `OfferExpired` after `offer_timeout` (30 s) and
the output is shown the same way. While an offer waits the output after the signature is kept (at most 256 KiB, then the
session is no longer read: backpressure); echo, notices and state changes that arrive meanwhile wait behind it, in order.
After a decline or an expiry the held rest is not scanned for further offers, and a quiet period follows (see "What the UI must
choose").

### Pipes: PTY, SSH, telnet, serial

`PipeProps { eight_bit, escape_ctl }` says what the path can carry; `PipeProps::of_session` asks the session (telnet reports
its negotiated BINARY option: `PipeProps::for_telnet`). ZMODEM always escapes ZDLE, DLE, XON, XOFF (and their 8-bit forms) and CR
after `@`, asks the remote for ESCCTL/ESC8 in ZRINIT when the pipe needs it, and also escapes what the remote asked for. ESC8
in the specification can only protect the C1 controls and 0xFF: a path that strips bit 7 cannot carry binary ZMODEM data
(trzsz's base64 mode can). XMODEM and YMODEM cannot escape anything and need 8-bit clean PTY, SSH or binary telnet.
Memory is bounded: a ZMODEM subpacket is at most 8 KiB, XMODEM blocks 1 KiB, trzsz chunks are capped at 16 MiB (usually a few
hundred KiB). The driver writes through its own task and asks senders for more only when under 64 KiB are queued, so a slow
pipe slows the sender and a full write queue never stops the reading of the session.

### What is implemented

* **ZMODEM** both directions: ZHEX/ZBIN/ZBIN32 headers, CRC-16 and CRC-32, ZCRCG streaming with a windowed fallback (ZCRCW when
  the receiver cannot stream or announces a buffer size), subpackets shrink and go stop-and-wait after an error, ZRPOS recovery,
  ZCRECOV when sending (`FileMeta::resume` asks the remote to continue a partial copy; the sender starts where the remote asks;
  this side never resumes a received file), ZSKIP, batches,
  ZFIN/OO, ZSINIT (attention string ignored), ZCRC (answered at most four times per file and only for the first 16 MiB; more
  fails the transfer), ZCHALLENGE, ZCOMMAND is never executed (answered with a failing
  ZCOMPL). Files of 4 GiB or more are refused (ZMODEM positions are 32 bits). Not implemented: compression, encryption,
  ZMCRC/ZMDIFF/ZMNEW management options when sending.
* **XMODEM, XMODEM-CRC, XMODEM-1K, YMODEM, YMODEM-G** both directions: see the header of `src/inband/xmodem.rs` for the edge cases
  (XMODEM keeps the padding of its last block; YMODEM is trimmed to the announced size; sender skip ends the file early).
* **trzsz** both directions as protocol version 1: `ACT`/`CFG` negotiation, buffer size and escape table, base64 text mode
  and binary mode (only on an 8-bit clean pipe), MD5 check of each file, directory transfer, `FAIL`/stop. No resume (trzsz has
  none). The wire format is documented in the header of `src/inband/trzsz.rs`. **Consulted**: no wire description is published;
  the message names, payload encodings, JSON keys, escape table and the exchange order were taken from the PyPI sources of the
  reference Python tools (`trzsz-libs`, `trzsz-svr` 1.1.7) and from running those tools; the code is written from scratch.
  The Go and JavaScript implementations were not consulted or tested.

### Safety

File names from the remote are hostile. `sanitize_name` keeps only the part after the last `/` or `\`, replaces control
characters, bidi controls, invisible format characters, `<>:"|?*` and invalid UTF-8 by `_`, strips trailing dots and spaces,
prefixes reserved Windows device names with `_` (also `NUL .txt`, `NUL..txt` and `COM\u00b9`/`LPT\u00b9` with the superscript digits), and refuses empty names, `.`, `..` and names over 200 bytes. trzsz directory paths go
through `sanitize_rel_path`, which refuses (never repairs) absolute paths, empty components, `.`/`..` and more than 32
components. `DirSink` writes only inside its directory: a file is received into a temporary file only the sink creates
(`.nekoterm-recv-<128 random bits>.part`, exclusive open, so an existing file of any name, `<name>.part` included, is never
opened, truncated, appended to or removed), symlinks are never followed (`O_NOFOLLOW`, `symlink_metadata` on every directory
component), the final name is taken by a no-replace link unless the caller chose `Collision::Overwrite` (there is no default),
the temporary file is removed when a transfer is cut or fails, nothing is resumed, names with a leading dot are refused
(`HiddenNames`), directories are refused unless enabled and are never merged into an existing directory, the remote's
permission bits are ignored and its modification time is clamped to the past. Text the remote supplies that reaches an event
(refused names, trzsz messages) is stripped of control, bidi and other invisible format characters and capped at 200
characters. Sizes the remote announces are hints; `Limits` caps per-file bytes,
per-batch bytes, the file count and the number of retries, and `stall_timeout` ends a transfer that makes no progress (a
remote that sends garbage or nothing ends in bounded time with the abort sequence sent and the terminal handed back: ZMODEM
CAN x8 + backspaces, XMODEM CAN CAN, trzsz `fail`; protocol leftovers are swallowed until the line has been quiet for 250 ms, at most 3 s; text after the last protocol byte is shown only then).
A run of more than `max_retries` (10) garbage ZMODEM headers ends the transfer (`TooManyErrors`); garbage does not refresh the stall
timer, so a remote that sends a bad header every 500 ms ends it in about 5.5 s, not after `stall_timeout`. The queue of replies
the driver holds for the pipe is capped at 1 MiB: a remote that floods and never reads fails the transfer (`Stalled`) with
memory flat. A remote that keeps sending valid data slowly is not stopped; the user's cancel is.

### Tests and numbers

`tests/inband_driver.rs` and `tests/inband_regress.rs` (driver against a scripted remote: offers and their ids, ignored
controls, storms, ordering, link loss, a remote that never reads), `tests/inband_sink.rs` and `tests/inband_sink2.rs` (`DirSink`: no file that was already
there is ever touched, hidden names, directories), `tests/inband_fuzz.rs` (mutated recordings and random bytes against every
decoder with fixed seeds, garbage headers), `tests/inband_random.rs` (randomised pipe faults, hash
checker, terminal-returns check; `INBAND_RANDOM_ITERS`, `INBAND_RANDOM_SEED`), `tests/inband_interop.rs` (lrzsz and the
trzsz Python tools in `tests/fixture/inband-fixture.sh`'s container over a PTY and over SSH; `NEKOTERM_INBAND_TESTS=skip`
skips before anything is started; CI runs it through `scripts/ci/inband-tests.sh`), unit tests in each module,
`tests/inband_bench.rs` for numbers (`-- --ignored --nocapture --test-threads 1`).

Measured (Linux x86_64, release build, loopback; limits stated):

* Detector alone, 64 MiB streams in 4 and 64 KiB chunks: plain log text about 5.0 GB/s, random bytes 4.0 GB/s, base64
  2.1 GB/s, text full of near misses (`**`, `::`, `0x18`) 1.5 GB/s. A flood of 512 MiB of text through a local PTY
  (median of 6, alternating order): 169 MB/s without the driver, 168 MB/s with detector and driver (-0.8 %, inside the
  run-to-run spread of about 5 %); CPU time of the process 2.55 s against 2.82 s (+10 %: the extra task hop and the scan).
  In memory, with nothing else in the path, 4 GiB in 32 KiB chunks: 44.7 GB/s without, 4.1 GB/s with the driver, which is the
  cost of the scan itself; real sessions are far slower than that, so the throughput change disappears behind them.
* 64 MiB over the real tools, in a container, MB/s (our CPU seconds, peak RSS of the whole test process, which includes the
  harness: 89 MiB baseline, 110 MiB with trzsz chunks, 176 MiB with the SSH stack): PTY here is `docker exec` into a
  container, about 10 ms round trip; SSH is to sshd in the same container.

  | protocol | PTY down | PTY up | SSH down | SSH up |
  | --- | --- | --- | --- | --- |
  | ZMODEM | 209 (0.4 s) | 72 (0.2 s) | 244 (0.5 s) | 185 (0.3 s) |
  | trzsz text | 35 | 23 | 36 | 88 |
  | trzsz binary | 118 | 21 | 134 | 46 |
  | XMODEM-1K, 8 MiB | 0.1 | 0.1 | 13.9 | 5.3 |
  | YMODEM `sb -k`, 8 MiB | 0.1 | 0.1 | 14.5 | 1.1 |

  Re-measured around the review fixes (ZMODEM only, 64 MiB, three runs each on a machine under heavy load, so absolute
  numbers vary by about 10 %): before PTY down 169-184 / up 69.5, SSH down 207-217 / up 163-172 MB/s; after PTY down 187-200 /
  up 69.3-69.9, SSH down 214-223 / up 167-171 MB/s; CPU seconds and peak RSS unchanged (0.4-0.5 s, 12 MiB). The fixes cost
  nothing measurable on a clean pipe (the restart and bad-header changes only act after an error).

  Reference: `sz` talking to `rz` through a Python byte copier on two PTYs, 64 MiB: 198 MB/s. `sx -k`/`rx` 8 MiB: 6.6 MB/s; `sb` (128-byte
  blocks) to `rb` 8 MiB: 0.3 MB/s. The Python trzsz tools against each other did not finish 64 MiB in 400 s through that copier, so
  there is no trzsz reference figure. XMODEM and YMODEM acknowledge every block and are bound by the round trip (the
  `docker exec` path adds about 10 ms; 64 MiB would take over ten minutes there, hence 8 MiB). ZMODEM upload through the 10 ms
  path is limited by the streaming window (it grows to 1 MiB after a clean run; 1 MiB / 10 ms is about 100 MB/s), and the
  window is what keeps a damaged pipe from flooding the receiver with errors.
* Randomised fault runs (drops, corrupted and inserted bytes, stripped 8th bit, swallowed XON/XOFF, dead links, random chunking):
  400 of 400 runs correct in one batch (293 finished, 103 failed or cancelled cleanly, 3 without a recognised start, none with
  a wrong file or a terminal that did not come back). The XMODEM kinds run on a clean pipe only: XMODEM has no file size and no
  end-to-end check and its control bytes are unprotected, so with lost, flipped or inserted bytes it was seen to store a
  shortened file as complete (a lost byte shifts the framing; an inserted or flipped byte can pass for an EOT), with the checksum, CRC
  and 1K kinds alike. Use YMODEM or ZMODEM over a damaged line.

### Things that bite

* `docker exec -t` (and `docker attach`) holds back any byte that could start its detach sequence (Ctrl-P Ctrl-Q) when
  it ends a write: a binary block whose last byte is 0x10 never arrives, and the session ends on Ctrl-P Ctrl-Q inside data.
  ZMODEM escapes those bytes; XMODEM, YMODEM and trzsz binary mode do not. The interop tests give the container a PTY with
  `script` over a plain `docker exec -i` instead.
* Whatever was written to the session before a remote tool died is not recalled: a killed or crashed remote tool leaves
  what was still queued (the driver purges its own queue; the PTY and the session add some more) at the shell prompt as typing,
  and a shell treats Ctrl-D (XMODEM's EOT) as end of input. An EOT that is retried after a receiver that already left logs
  the shell out. lrz's `rx` and `rb` were seen to leave about a second after the last EOT (or the closing header) without
  answering. So on a pipe that loses nothing the sender never repeats that EOT: text arriving where an answer was due ends the
  transfer as complete and goes to the terminal (it is the shell's prompt), and silence ends it after the retry timeout.
  On a pipe that can lose bytes the EOT is repeated, at most twice.
* After an abort the driver shows what follows the last protocol-only byte; heuristics, not a parser. Text is what decodes as
  UTF-8 (a sequence split across chunks is joined), so localised messages, paths and prompt glyphs are shown; junk is a C0
  control other than tab, CR, LF, BS, BEL and ESC (plus XON, XOFF and ZDLE), a byte that is not valid UTF-8, and a trzsz line
  lead-in (`::TRZSZ:`, `#DATA:`, `#CFG:`, `#SUCC:`). Text is released only after 250 ms without junk, and other session events
  that arrive meanwhile wait behind the text they came after (nothing overtakes it).
* A sender that is started with `start()` waits for the receiver's request (`C`, NAK, `G`) before it sends anything, so file
  bytes are never typed into a shell that is not running the receiving tool. A request counts only when it stands alone (not
  glued to printable text: silence of 200 ms, or only line ends and other request bytes, before and after it: "Press Ctrl-C",
  the echo of `rx Changes.txt` never start it) **and** when two consecutive ones of the same kind did (text in between starts
  the count again). The start is therefore delayed by one repeat interval of the receiver (lrz's tools repeat every few
  seconds; the first prompt came before the call and was shown as output) plus the 200 ms of silence after the second one:
  expect the first block roughly 3 to 10 s after `start()` and a few hundred ms after the receiver's second request.
