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
