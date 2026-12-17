# NekoTerm on Windows ARM64

The groundwork below was written and cross-compiled on Linux x86_64 (`cargo xwin`, targets
`aarch64-pc-windows-msvc` and `x86_64-pc-windows-msvc`). Since 2026-11-26 it has been built natively and
run on a Windows 11 ARM64 machine (Surface Laptop Ultra, NVIDIA N1X, build 28000); what was run and what
was measured is in **"Verified on Windows 11 ARM64"** at the end. Anything not listed there is still
"compiles only". The per-item notes in "Verify first" are the original expectations; where the device run
changed or confirmed them, the result section says so.

## What exists

| area | where | state |
| --- | --- | --- |
| ConPTY session, Win32 half | `crates/nekoterm-core/src/pty/windows.rs` | compiles, UNTESTED (handles, `CreatePseudoConsole`, `CreateProcessW`, job object, `Os` impl) |
| ConPTY session, lifecycle half | `crates/nekoterm-core/src/pty/win_pump.rs` (+ `win_pump/tests.rs`) | compiled and unit-tested on **every** OS against a fake console and process: state machine, exit/close sequences, reader/pump/waiter/writer threads, thread-start failure; never run against a real console |
| Command line / environment block / PATHEXT lookup | `crates/nekoterm-core/src/pty/win_cmdline.rs` | pure functions, unit-tested on Linux (quoting round-trips through a reference `CommandLineToArgvW`); never used to start a real process |
| Exit-code mapping | `State::from_windows_exit_code` in `pty/mod.rs` | unit-tested |
| Shell discovery (pwsh 7, Windows PowerShell, cmd, WSL, Git Bash) | `crates/nekoterm-core/src/shell/` | pure rules unit-tested on Linux (UTF-16 `wsl.exe -l -q` decoding, candidate paths, relative `PATH` entries skipped, the bounded process capture); the I/O half (`shell/windows.rs`) compiles, UNTESTED |
| Home / `.ssh` / user / default paths / tilde / agent endpoint / ProxyCommand shell | `crates/nekoterm-core/src/platform/` | pure parts unit-tested on Linux; `platform/windows.rs` compiles, UNTESTED |
| Job object helper | `crates/nekoterm-core/src/winjob.rs` | compiles, UNTESTED; shared by the PTY and the ProxyCommand child |
| SSH on Windows | `crates/nekoterm-core/src/ssh/` | russh with the `ring` backend (all platforms); agent over the OpenSSH named pipe or Pageant compiles, UNTESTED; known_hosts locking uses `File::try_lock` (LockFileEx), UNTESTED |
| Application manifest | `crates/nekoterm/build.rs`, `crates/nekoterm/windows/nekoterm.manifest`, `windows/manifest_res.rs` | embedded in both cross-built MSVC executables (verified by reading the PE resource table, not by running); the `.res` byte layout has a Linux unit test; GNU targets embed nothing and the build warns |
| Application icon (NekoTerm logo, Cursor Cat) | `crates/nekoterm/windows/icon/nekoterm.ico` (+ `nekoterm.svg`), `scripts/windows/make-icon.ps1`, `windows/manifest_res.rs` | RT_ICON entries + RT_GROUP_ICON id 1 go into the same `.res` as the manifest (gpui loads `MAKEINTRESOURCE(1)` for the window class: title bar, taskbar, Alt-Tab, Explorer, Start Menu shortcut). Regenerate the `.ico` (16-256 px, drawn natively per size, eyes pixel-snapped at 24 px and below) with `pwsh scripts/windows/make-icon.ps1` (`-PreviewDir <dir>` also writes PNGs); to change the logo edit `nekoterm.svg` and the script together, or drop in another `.ico` (DIB or PNG entries) and rebuild. The `.res` layout has a Linux unit test |
| GUI subsystem | `crates/nekoterm/src/main.rs` | `windows_subsystem = "windows"` in release builds only (debug keeps the console); the cross-built release exe has subsystem GUI, debug has CUI |
| Cross-check script | `scripts/ci/cross-windows.sh` | check + clippy for both targets, fails on warnings in our crates; the licence gate is per architecture (`scripts/ci/test-cross-gate.sh` tests it); CI runs it for both targets on every pull request and push in the `cross-windows` job (Debian 13 container, LLVM 19, cargo-xwin pinned by `scripts/ci/setup-xwin.sh`, the downloaded sysroot checked against `scripts/ci/xwin-sysroot.sha256`) |

Not done at all: Windows packaging/installer, code signing, a Windows test script
(`scripts/` are Linux/Xvfb only), the selftest flood on Windows (`selftest.rs` types
POSIX commands into the shell), file ACL handling for secrets (see below), a Windows
CI runner.

## First things you will hit

Probably, in roughly this order. None of these was observed; they come from reading the code and the API documentation.

1. **Load failure.** "entry point TaskDialogIndirect not found" means the manifest is not in the exe (see item 1 below). A GNU-target build does not embed it at all.
2. **GPU / shaders.** Release builds need `fxc.exe` (see "Release shaders"); a blank window or a dying process on virtual GPUs (see "Known risks").
3. **The Store PowerShell 7 may not be found.** Its entry is an App Execution Alias, `%LOCALAPPDATA%\Microsoft\WindowsApps\pwsh.exe`, a reparse point (`IO_REPARSE_TAG_APPEXECLINK`). Discovery and `prepare()` decide existence with `Path::is_file()`; whether that returns true for such an alias is **unverified** (std's metadata call may fail on it). If `pwsh` is missing from the menu on a machine that has it from the Store, this is the first suspect; use `GetFileAttributesW` / `symlink_metadata` or accept the alias path without a file check. Whether `CreateProcessW` can start the alias with `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` is also unverified.
4. **Output at the end of a session.** The exit path (record the exit, close the pseudoconsole on a helper thread, keep reading until EOF) relies on the output pipe ending after `ClosePseudoConsole`. How and when conhost flushes its last frame differs between Windows builds; that is what the helper thread and the drain bound (`Timing::exit_quiet`, 1.5 s of silence after the later of the last output and the exit; `exit_max`, 4 s) are for. If the end of a session is slow, the pipe never reached EOF.
5. **Programs started from a tab**: console programs attached to the tab end with it, GUI programs and programs with their own console (visible, hidden or minimised) keep running; see "Closing a tab".
6. **ProxyCommand and `%d`.** Tokens substituted into a `cmd.exe` command line must be ASCII and free of cmd metacharacters, so a non-ASCII host alias, user name or home directory (`C:\Users\José`) is refused with a message, and a home directory with a space cannot be used as `%d`.
7. **`pwsh`/`cmd` in `PATH` with relative entries** (`.`, `bin`) are skipped by design.
8. Antivirus / SmartScreen on an unsigned binary that loads a sideloaded DLL.

## Verify first on the real machine (in this order)

Each item is also listed as a `// UNTESTED on Windows:` note at the top of the file it concerns. The order goes from "does the process start" to "the rare paths", so that an early failure does not hide a later one.

1. **It starts.** `nekoterm.exe` launches without "entry point TaskDialogIndirect not found"
   (manifest), opens a window (GPU, see risks), and a local tab shows a prompt.
   If it fails at load, inspect the manifest resource first (`strings`, or Resource Hacker).
2. **ConPTY basics** (`pty/windows.rs`): output, input, `exit 7` -> `State::Exited(7)`, final
   `Event::Exit` after all output, no hang at exit. `Session::conpty_source()` says which implementation
   this session runs on.
3. **Exit order and the output tail**: `cmd /c echo hi` keeps its last line, and so does a program that
   prints, sleeps 300 ms and exits. After the child exits the session records the exit
   (`state()` is `Exited(..)` from then on, `resize` fails, a later `kill()` does not change it), closes the
   pseudoconsole on a helper thread and keeps consuming until the output pipe ends; nothing is discarded on this
   path. Watch that the pipe really reaches EOF after the close (otherwise the session ends only after
   `Timing::exit_quiet`: a slow exit) and tune `Timing` in `win_pump.rs` if needed.
4. **Close: attached programs end, detached ones stay**: `kill()` -> `Closed` within 2 s; no leftover `OpenConsole.exe` /
   `conhost.exe` / shell / grandchild (`ping -t`) processes; dropping a `Session` has the same effect
   (the console host ends what is attached; GUI programs started with `start` keep running, see "Closing a tab"); closing while the consumer has stopped reading does not
   deadlock (the reader keeps draining and discarding; `ClosePseudoConsole` runs on its own thread, so even a
   console that never closes still gets the final event, after the grace period and `TerminateJobObject`).
5. **Resize** reaches the child (`mode con`, `$Host.UI.RawUI.WindowSize`); a zero size is clamped to 1 on both
   backends (`pty::clamp_size`) and must not fail.
6. **`conpty.dll` sideloading**: with `conpty.dll` + `OpenConsole.exe` next to the exe,
   `Session::conpty_source()` says `Sideloaded`; without them `Kernel32`. `nekoterm_core::conpty_source()` is what
   *new* sessions try first, not what a session ended up on. Only a failing sideloaded `CreatePseudoConsole`
   (a mismatched pair) falls back to kernel32; a `CreateProcessW` or job failure is reported as it is, with no retry.
7. **Backpressure**: a large `type` of a big file with a stalled consumer blocks the reader
   (bounded memory) and resumes. A reader failure keeps draining until EOF and ends the session `Failed(..)`.
8. **Command lines, environments, paths**: non-ASCII, spaces in the program path, `PATH`/`PATHEXT`
   lookup taken from `spec.env` (relative `PATH` entries are skipped), working directory from `%USERPROFILE%` (the one
   home rule, `platform::home_from_pairs`), UTF-16 units copied unchanged (also unpaired surrogates).
   Batch files (`.bat`/`.cmd`, also with trailing dots or spaces, the CVE-2024-43402 class): arguments with
   `" % ^ & | < > ! \` , ; = ( )`, control characters or a trailing backslash are refused; test that
   a spaced argument reaches a `.cmd` intact. Verified on Windows 11 ARM64: the whole batch command line is wrapped
   in one extra pair of quotes (`""x.cmd" "a b""`) because `cmd /c` strips the first and last quote of a line with
   more than two; without it `"x.cmd" "a b"` failed with "is not recognized". A batch name ending in a dot
   (`run.cmd.`) is refused: CreateProcess finds the file, but the `cmd /c` it starts does not (exit 1).
9. **Exit codes**: `exit -1` -> `Exited(-1)`; a crashing program or unhandled Ctrl+C ->
   `Terminated(0xC...)`, shown in the tab as "terminated abnormally (0x...)". GUI mapping lives in
   `crates/nekoterm/src/session.rs` (`end_from_state`, `SessionEnd::Terminated`).
10. **Handle inheritance** (`platform::spawn_lock`): several tabs opening while a ProxyCommand connection starts;
    a shell that exits must still produce EOF on the output pipe. The pseudoconsole duplicates our pipe ends while it is
    created and a child created by another thread at that moment could inherit the copies. The lock serialises our own
    process creations (PTY spawn, ProxyCommand child, `wsl.exe` probe); a process created by other code is not covered.
11. **Shell discovery**: PowerShell 7 from the MSI and from the Store (see "First things you will hit"), Windows PowerShell, cmd,
    `wsl.exe -l -q` (UTF-16LE, no console flash, a stopped WSL service does not hang the UI: the wait *and* the output read share one
    3 s deadline), Git Bash. `default_profile()` does not run `wsl.exe`.
12. **SSH**: connect with a password and with a key; OpenSSH agent pipe (`ssh-add -l` works from
    the same session); Pageant (`IdentityAgent pageant`); known_hosts append/replace with the lock
    file and atomic rename (rename over an existing file while another process has it open can fail
    on Windows); `~\.ssh\config` and `Include`, files written by Notepad (UTF-8 BOM, CRLF) are read; `%d` / `%u` expansion.
    Agent rules: an explicit agent (ssh_config `IdentityAgent` after expansion, a bookmark's agent setting, or an
    `SSH_AUTH_SOCK` that names a pipe) must be `\\.\pipe\...` (`//./pipe/...` is accepted and normalised, any case) or
    `pageant`; anything else, notably `\\host\pipe\x` (it would be opened on a remote host and send NTLM
    credentials there), is refused with an error. A failing explicit pipe is reported, never replaced by Pageant; only the
    built-in default pipe falls back to Pageant. Every agent connect is bounded by 5 s (russh's pipe connect retries
    `ERROR_PIPE_BUSY` forever).
12b. **One instance per profile** (`crates/nekoterm/src/single_instance/`): the lock is `File::try_lock` on
    `nekoterm.lock` in the data folder (LockFileEx; released when the process ends). The hand-over channel on Windows is a loopback
    TCP port with a random token in `nekoterm.handoff` (the standard library has no named pipes), in `windows.rs`: run, see "Single instance" below. Original note: compiled, never
    run. A second launch should print nothing visible (the release build has no console): check that it raises the first window,
    and that with the first instance stuck the second does exit and not open the database; a GUI error box for the "refused" case is
    not written.
13. **ProxyCommand through cmd.exe**: `ProxyCommand ssh.exe -W %h:%p jump`. The line is run as
    `%ComSpec% /D /S /C "line"` with the argument passed unquoted by Rust (`raw_arg`). Values
    substituted for `%h %n %r %u` may not contain cmd metacharacters (`& | < > ^ % " ' ! ( ) , ; =`,
    backslash, spaces, control characters) **or any non-ASCII character** (the ANSI code page's best-fit mapping
    turns fullwidth look-alikes into the real characters after our check); `%d` may contain `\` and `:` but no
    spaces. The child is put in a `KILL_ON_JOB_CLOSE` job held by the transport: dropping the connection must also
    end the real proxy process (`ssh.exe -W`) under `cmd.exe`. The job is assigned right after the spawn, so a grandchild
    started in that instant would escape.
14. **Long paths / UTF-8 code page**: the manifest asks for both; confirm with a path over 260
    characters (the machine policy `LongPathsEnabled` must also be on). Turning that policy on needs an
    administrator, and NekoTerm should run without one, so the useful result is the behaviour with it **off**:
    see "Long paths with `LongPathsEnabled` off" below. With it on: not tested.
15. **Secrets and permissions** (see next section).
16. **SFTP local publish** (`ssh/sftp/localfs/windows.rs`, never run): a new name is published with `MoveFileExW(from, to, 0)`,
    which must fail with `ERROR_ALREADY_EXISTS` / `ERROR_FILE_EXISTS` when the target exists (check: a file nobody decided about is
    never replaced); a decided replace is a look at the target and then `ReplaceFileW` with no backup file (check: the target is
    replaced by the finished copy, attributes the user set on the old file may or may not survive). The gap that remains: between the
    look and `ReplaceFileW` another process can change the target. The `ProxyCommand` child on Windows is still a tokio child
    (the descriptor leak that was fixed on Unix was the pidfd, which does not exist here).

### Single instance

Run on Windows 11 ARM64 with the release build, throwaway `NEKOTERM_DATA_DIR` profiles, windows counted and closed
through Win32 (no input sent, no screenshots). The request itself (a new tab, a focused window) was not observed on
screen; what was observed is the second process's exit code, its stderr line, the first process staying alive with
one window, and the unit tests that read the request on the first instance's side.

| Check | Result |
|---|---|
| Second plain launch | exit 0 after 50 ms, stderr "already running for this profile; the request was handed to that window", first instance alive with one window |
| Second launch `ssh user@127.0.0.1 -p 1` | exit 0 after 39 ms, first instance alive (tab not observed) |
| Two profiles side by side | both start (first window 318 to 369 ms), each with its own lock and hand-over file |
| First instance killed with `Stop-Process -Force` | `nekoterm.handoff` stays behind; the next launch starts normally (window after 329 ms, no hang, no error) and a further launch hands over (exit 0); `nekoterm.handoff` is removed on a normal close |
| Listener | `127.0.0.1` only (`Get-NetTCPConnection`) |
| Token file | owner-only DACL (user, SYSTEM, Administrators; not inherited) after the fix below |
| Wrong token / garbage | right challenge answer returned; request with a wrong token answered "not accepted" and no tab appeared; a client sending only garbage got the challenge answer and nothing else |

Bugs found and fixed:

- The hand-over file was written with the folder's inherited ACL. Under a OneDrive path that included another local
  group with read access to the token. It is now created empty, given the protected DACL (`platform::restrict_file`),
  and only then filled; the test `the_handoff_file_has_the_owner_only_dacl` covers it.
- The store protects the data folder only if it holds nothing but its own files, and the lock and hand-over files
  (created first by the single-instance guard) did not count. A fresh profile's folder, including the database, was
  therefore never protected. `nekoterm.lock`, `nekoterm.handoff` and `nekoterm.handoff.tmp` now count as ours
  (`nekoterm-store/src/winacl.rs`, test `a_dir_holding_only_the_instance_guard_files_is_restricted`). Observed: the
  folder now carries the three-SID DACL after a first launch.
- The token came from `RandomState` hasher keys; it now comes from the operating system (`getrandom`).

Not covered: the tab actually opening in the first instance, a different Windows user on the same profile folder, a
stale file whose port was reused by another program (the client refuses it after 4 s; unit test only), and a
first instance stuck during start-up.

## Telnet, serial ports and session logs on Windows

`src/telnet/`, `src/serial/`, `src/log/` and `src/stream/` compile for `aarch64-pc-windows-msvc` and
`x86_64-pc-windows-msvc` (`scripts/ci/cross-windows.sh`). The telnet engine is plain `std::net` and has no
Windows-specific code.

Run on the Windows ARM64 test machine: `cargo test -p nekoterm-core --all-features` passes (lib 233; session log 10 + 9 + 3 (held files);
unified sessions 4; telnet 27, against loopback servers written in the tests: option negotiation, NAWS, IAC escaping,
CR-NUL, binary mode, negotiation floods; the SSH test binaries pass with the container fixture skipped). The Docker
telnet tests and the serial PTY tests are Unix-only and did not run; nothing has run against a real serial device.

Log rotation with another program holding a log file open (rotation at 300 bytes, keep 2). Measured before the fix: a
reader that opens with read/write sharing but **without** delete sharing, on `name.log` or `name.log.1`, made rotation
fail with "The process cannot access the file because it is being used by another process. (os error 32)"; the logger
stopped for good and every later chunk was lost (17 of 18 in the test); with the holder on `name.log` the shift had
already moved `name.log.1` to `name.log.2`, leaving no `name.log.1`. A reader that also allows delete sharing never
disturbed rotation. Now (`log/rotate.rs`): a rename that fails with error 5, 32 or 33 (or access denied) is retried
for up to 300 ms in total per rotation (error 5 only once, it can be a real denial); the shift is all-or-nothing (the oldest file is parked under `name.log.rotating` and every step is
undone if one fails, so no gap in the numbering); if rotation still fails the logger keeps appending to the current
file (it grows past the limit), records the error in `LogStats::rotation_error` (`LogStats::error` is only for a stop) and tries again after another 64 KiB or one
second; a successful rotation clears the error. Tested with holders on `name.log` and on `name.log.1` in
`tests/session_log_held.rs` (nothing lost, no gap, rotation resumes after release). The app tells the user once per
failure episode: "Session log could not be rotated (...); still writing to the current file." A real stop is told separately.

What to expect, and check, on the real machine:

* **Serial writes.** Unix opens the port with `O_NONBLOCK`, so a write that the device does not accept returns
  at once and the 100 ms retry loop keeps `close()` responsive. Windows has no such path: a write blocks for the
  port's write timeout (100 ms, set on the write handle). Closing is still prompt (the writer checks the session
  between writes), but a stalled device keeps the write handle busy for up to 100 ms at a time.
* **Shared `COMMTIMEOUTS`.** The reader and the writer are clones of one handle (`DuplicateHandle`), and the
  timeouts belong to the handle's underlying device, not to each clone. The reader changes its read timeout
  (20-100 ms, see `SerialSource::read_into`), and that setting applies to writes made through the other clone
  too. If writes time out earlier or later than 100 ms on Windows, this is why.
* **Baud change and the output buffer.** `SerialSession::set_baud_rate` does not wait for the driver's transmit
  buffer to drain (neither does `serialport` on any OS): bytes still queued go out at the new rate.
* **XON/XOFF.** With software flow control the driver interprets XON/XOFF in the received stream; in binary data
  sent by us the bytes 0x11 and 0x13 are written raw and, on a driver that checks the output stream, may stall
  the line. This is the same on every OS; it is noted here because binary transfers over serial are the case where
  it shows.
* **Reconnect and device identity.** `list_ports()` goes through the Windows registry/SetupAPI via `serialport`;
  the vendor/product/serial number used to refuse a different device on reconnect comes from there. USB serial
  adapters without a serial number look identical to each other. Enumeration happens before every reopen attempt
  (once per `interval`) while the device is away.
* **Log files.** The text/raw session log is created with the protected owner-only DACL (current user, SYSTEM,
  Administrators; `platform::restrict_file`, the Windows counterpart of 0600), also for an existing log that is
  opened for append (if the ACL of an existing log cannot be changed, for example in a shared folder, that is a warning on stderr and logging goes on; for a log made now it is an error). There is still no `O_NOFOLLOW` and no hard-link count check (only "is a regular file" is
  checked), and the folder a log is written into keeps its own ACL: a user who can write to that folder can still
  delete or replace the file. Rotation renames `name.log` to
  `name.log.1`. While another process holds a log file open without delete sharing (an editor, a viewer, an indexer),
  rotation is retried briefly, then skipped: the log keeps growing past its size limit, with the error in `LogStats::rotation_error` (and a notice in the tab),
  until the file is released.
  Closing handles promptly and sharing modes (`FILE_SHARE_DELETE`) are the Windows engineer's to decide;
  `std::fs::File` opens with read/write/delete sharing, which is what rotation relies on.
* **Port names.** `COM10` and above need the `\\.\COM10` form; `serialport` adds it. `SerialSession::port_name`
  reports what the caller passed.

## In-band transfers and X11 forwarding on Windows

`cargo test --release -p nekoterm-core --all-features` runs the in-band transfer engine (ZMODEM, XMODEM, trzsz,
the file sink) and the X11 forwarding tests on Windows ARM64 (lib 398; `inband_driver` 10, `inband_fuzz` 3, `inband_random` 1, `inband_regress` 21, `inband_sink` 13, `inband_sink2` 9, `ssh_x11` 34; all pass with the SSH and telnet fixtures skipped). Three things only Windows showed: a
remote modification time past the range of `SystemTime` (about the year 30828 there) panicked, so `clamp_mtime`
now uses `checked_add` and falls back to "now"; the file sink identified its temporary file by creation time, which
Windows restores for a file that reuses a deleted name (file system tunneling), so it removed someone else's file
(now the volume serial and file index, in `inband/fsys/windows.rs`); and the X11 test helper read `/dev/urandom`
(now the `getrandom` crate). Still gated: the X11 tests that start Xvfb or use the Docker fixture (Unix; skipped with
`NEKOTERM_SSH_TESTS=skip`), the named-pipe case of the authority-file test (`mkfifo`, Unix only), and the X
server side is covered under "X11 forwarding" in "Verified on Windows 11 ARM64".

## Closing a tab: what ends and what keeps running

Decision (the owner's): when a local tab closes, `kill()` and `Drop` alike, the programs **still attached to the
tab's pseudoconsole end, and nothing else does**. A program that went into its own window keeps running: a GUI
program started with `start`, `code .`, `explorer .`, and a console program in its own console (`start cmd`), including
one that is hidden or minimised (`start /min cmd`, `Start-Process -WindowStyle Hidden`, `ssh -f`). Nothing here was
compared with another terminal; how Windows Terminal or others behave is not measured. A background console job of the shell (`start /b ping -t 127.0.0.1`, a console
child) is attached and dies.

How it works (`pty/windows.rs`, `winjob.rs`):

* The close sequence is unchanged: `ClosePseudoConsole` on a helper thread, wait for the shell, and after
  `CLOSE_GRACE` terminate the shell through its job. What changed is the job. It is still
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, now with `JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK`, so it holds the shell and
  nothing the shell starts. Before, every descendant was in the job and the job handle closing (the `Session`
  dropping) killed the GUI programs too.
* The console host (`conhost.exe` or the sideloaded `OpenConsole.exe`) ends every client still attached to its
  console when the pseudoconsole closes or its pipes break. Measured on Windows 11 ARM64 with both ConPTY
  implementations (kernel32 and the sideloaded pair): `ping -t` as a background job, a console child and
  its own console child, and a console program that handles `CTRL_CLOSE_EVENT` and ignores it are all gone within
  about 15 ms of `Closed`. A GUI-subsystem program is not attached to the console and is not touched. A console child
  that ignores the close event is ended by the console host's teardown, not by NekoTerm; NekoTerm only closes the
  pseudoconsole and ends the shell.
* Crash of NekoTerm: the pipes break, the console host ends the attached programs (tested by aborting a process
  that owns a session and a background `ping -t`), and the job ends the shell. Detached programs stay.
* ProxyCommand is unchanged: its job has no breakaway, so `cmd.exe` and the proxy program under it die with the
  transport.

Alternatives weighed:

* *Keep the whole-tree job* (the previous behaviour): no orphans, but a GUI program started from a tab dies with it.
* `JOB_OBJECT_LIMIT_BREAKAWAY_OK`: a child leaves the job only when its creator asks with `CREATE_BREAKAWAY_FROM_JOB`.
  `cmd`'s `start` and `explorer` are believed not to pass it (not measured; this is why the option was not taken).
* No job at all, kill by the console's process list (`AttachConsole` + `GetConsoleProcessList` in a helper process):
  exact, but it needs a helper process or a re-exec hook in the application and an attach per close. The console
  host already does this work, so it is not built. Telling attached from detached by walking the process tree
  and the image subsystem is wrong for `start cmd` (a console program in its own window).

Trade-off and what is left: the shell's own children are no longer killed by us but by the console host, so the
guarantee "no console program left behind" rests on the host finishing its teardown. If `ClosePseudoConsole`
never returns (the case the grace period exists for), the shell is still terminated through the job but an attached
console child could survive until the host ends. That has not been seen. `kill_hard()` ends the shell at once and
leaves its console children to the console closing, which also happens when the application exits right after.
A program that calls `FreeConsole()` or is started detached (`DETACHED_PROCESS`) is not attached and survives.
The guarantee rests on the console host and was measured only on Windows 11 ARM64 (build 28000), with kernel32's
ConPTY and the sideloaded pair; other Windows builds and the x64 build are not measured. A program started within
milliseconds of the close may not yet be attached to the console; the tests wait 1 s after starting programs before
closing, and a program started inside that window has no guaranteed outcome.

Tests (`pty/win_close_tests.rs`, Windows only, no window opens: the GUI-subsystem program is `wscript.exe //B`
running a script that sleeps): a GUI program survives `kill()` and `Drop`; a background console job, a nested
console tree and a console program that ignores the close event die on both; no new `conhost.exe` /
`OpenConsole.exe` is left; an aborted application leaves no shell and no console job; ProxyCommand's tree
dies with its guard. `kill()` to `Closed` takes 5 to 11 ms, the same as before.

Measured leak window (the `close_tests` flake): the tests used to close the tab as soon as the process existed. With a
second `cargo build` running (and Bitdefender active) 2 of 15 runs failed, and none of 15 without load: `ping.exe`
from `start /b` outlived the close. In the captured failure it was 12 ms old at the close, its parent (a console `cmd`)
was gone, and it was still running 60 s later, so it is a leak and not a slow teardown. Ages at the close in 25 runs
were 4 to 48 ms. The console host only ends clients that have registered with it; a program that is created under the
console but registers after `ClosePseudoConsole` is never ended, and its parent being gone means no job or tree walk
of ours can find it. This is the window described above, not a second bug: a user who closes a tab within about 50 ms
of starting a program can leave that program running. It was not closed in the product: the only catch-all is a job
holding every descendant, which kills the GUI programs that must survive. The tests now wait until the program is 1 s
old (`settle` in `win_close_tests.rs`) instead of until it exists. After that: 0 failures in 60 runs of the close
tests and 0 in 80 runs of the nested test under the same load, but 1 failure in an earlier series of 30 (the same
test, programs older than 1 s, no diagnostics were on). That one is unexplained; if it is a second race it is about
1 run in 170 under load.

## File permissions on Windows

Unix creates `known_hosts` 0600 and its directory 0700. Windows has no mode bits, so
`platform::restrict_dir` / `platform::restrict_file` (`platform/windows.rs`) set a protected DACL
(inheritance from the parent blocked) with three full-control allow ACEs: the current user (process
token), SYSTEM and BUILTIN\Administrators. That is the set the user profile carries and what
Win32-OpenSSH accepts. On a directory the ACEs are inheritable, so files created inside carry them.
It is applied wherever the path is, inside the profile or not.

Done for `known_hosts`: a directory we create, the new file, the lock file and every temp file
`write_atomic` creates get the DACL before content is written. A rewrite replaces an existing file
with one carrying the protected DACL (`copy_permissions` is a no-op on Windows). Tests read the DACL
back (`cargo test -p nekoterm-core --lib` on Windows).

Details that the device run added (review of the DACL change): the Win32 security calls get a `\\?\` path, so a
known_hosts deeper than 260 characters is protected too (without it they failed with error 123 and
known_hosts there could not be written at all); an existing **empty** known_hosts (left by a crash between
create and restrict) is restricted like a new one; on a volume without persistent ACLs (FAT/exFAT,
`FILE_PERSISTENT_ACLS` not set) a restrict failure is ignored, as Unix ignores chmod on such volumes. An
existing non-empty file keeps the ACL it has; NekoTerm does not check its owner or DACL.

Not done yet: the `nekoterm-store` secrets vault still has no-op `restrict_dir` / `restrict_file`
on Windows. That is pending and not on this branch; it needs the same DACL builder, duplicated
because the store does not depend on `nekoterm-core`.

## Build prerequisites on Windows (native build)

* Windows 10 1809+ (ConPTY), Windows 11 recommended.
* Rust: `rustup default stable-aarch64-pc-windows-msvc` (Rust 1.89 or newer). For the x64 build
  `rustup target add x86_64-pc-windows-msvc`.
* Visual Studio 2022 Build Tools with the workload "Desktop development with C++", and in the
  individual components: **MSVC v143 - VS 2022 C++ ARM64/ARM64EC build tools (Latest)**,
  **Windows 11 SDK** (any recent 10.0.22xxx or newer), and **C++ Clang tools for Windows**
  (`clang-cl`; the cross build compiles `ring` and SQLite with clang-cl, the MSVC ARM64 assembler
  route for `ring` was not tried).
* Git. Docker is not needed on Windows (the SSH integration tests need it and are Linux-only in practice).
* Use the MSVC target. A `*-pc-windows-gnu` build compiles but embeds no manifest (the build prints a warning) and will not start.

```
cargo build -p nekoterm                 # debug, console kept
cargo build --release -p nekoterm       # GUI subsystem, see shaders below
```

### Release shaders

gpui 0.2.2's `build.rs` compiles its HLSL shaders with `fxc.exe` when `debug_assertions` is off (release).
On Windows `fxc.exe` ships with the Windows SDK (`C:\Program Files (x86)\Windows Kits\10\bin\<version>\x64\fxc.exe`,
also an `arm64` directory in recent SDKs); the build script looks it up on `PATH`, then at a fixed
10.0.26100.0 x64 path, and honours `GPUI_FXC_PATH=<full path to fxc.exe>`. Set that variable if the build panics
with "Failed to find fxc.exe". From Linux there is no `fxc.exe`: the cross-built release exe in `local/win-preview/`
was built with `CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true`, which makes gpui skip the offline shader step (and
also turns on its DXGI debug-layer probing), so shaders are compiled when the app starts. That exe is for
smoke-testing only, not a performance sample.

### `conpty.dll` and `OpenConsole.exe`

The built-in ConPTY in `kernel32.dll` works, but is the Windows version's. Microsoft's redistributable
(MIT licence) is newer and what Windows Terminal uses. Get it from NuGet:

1. Download `https://www.nuget.org/api/v2/package/Microsoft.Windows.Console.ConPTY/<version>`
   (latest stable; a `.nupkg` is a zip file).
2. From the zip take, for ARM64, `runtimes/win-arm64/native/conpty.dll` and
   `build/native/runtimes/arm64/OpenConsole.exe` (for x64 the `x64` equivalents). Paths checked in
   1.25.261109001 (nupkg SHA256 `3D77F535DF848E44225C2A8912AC844FECB23F3057732B639F3034B587496F09`); both
   binaries are Authenticode-signed by Microsoft Corporation.
3. Put both files **next to `nekoterm.exe`**. `conpty.dll` starts `OpenConsole.exe` from its own
   directory, so both are required; `pty/windows.rs` only loads the sideloaded DLL when both exist, and uses
   `kernel32` when the sideloaded `CreatePseudoConsole` fails (and only then). Which one a session got is
   `Session::conpty_source()`.
4. The package has **no licence file**: the nuspec only declares `MIT` and `© Microsoft Corporation`. Take the
   MIT text from the microsoft/terminal repository and ship it with the binaries.

Verified on Windows 11 ARM64 (build 28000) with 1.25.261109001: with both files next to the executable,
`conpty_source()` is `Sideloaded` and spawn, input, exit codes, output tail, resize, kill/drop tree kill
(`OpenConsole.exe` instead of `conhost.exe`), close with a stalled consumer and backpressure all behave as with
kernel32. Only one file present, or an x64 `conpty.dll`: `Kernel32`, sessions work. An arm64 `conpty.dll` with an
x64 `OpenConsole.exe` used to report `Sideloaded` and run under emulation; now both files' PE `Machine` is read and the pair
is used only when both match the process (0xAA64 for aarch64, 0x8664 for x86_64), otherwise `Kernel32`. The reason is not
exposed (no diagnostic channel yet). The check runs once per process (the decision and the loaded DLL are cached in a
`OnceLock`), so replacing the files while NekoTerm runs is not noticed until restart. It guards against packaging
mistakes, not against someone who can write to the exe directory: `OpenConsole.exe` is started later by `conpty.dll`
from its own directory. Throughput of a 50 MB `type`: 2.2 MB/s sideloaded vs 1.8 MB/s kernel32 (median of 3);
the cap is conhost/OpenConsole emitting about 80 bytes per write, not the reader. After `resize(0,0)` a pwsh child
reports 1x1 on the sideloaded console.

## Known risks

* **GPU / drivers.** gpui renders with DirectX 11. Older Qualcomm Snapdragon X drivers and virtual GPUs
  (Hyper-V, Parallels, VMware, the "Microsoft Basic Render Driver") had rendering bugs with Zed in 2026.
  Nothing was seen here (no run). Test on real hardware and in a VM, with the latest GPU driver.
  If the window is blank or the process dies at start, try WARP (software D3D11) before blaming our code.
* **Emulation.** An x64 build runs on ARM64 under emulation; ConPTY/`OpenConsole.exe` architecture
  must match what you ship.
* **Antivirus / SmartScreen** on an unsigned binary that spawns shells and loads a sideloaded DLL.
* **Console subsystem in debug builds** opens a console window next to the GUI; that is deliberate.
* **`ring`** on `aarch64-pc-windows-msvc`: it replaces aws-lc for every platform (see below); it compiled
  with clang-cl from Linux, an MSVC-only toolchain was not tried.
* **SSH algorithm coverage** is unchanged by the `ring` switch (compared against the README lists).
* **Process creation outside our code** (a library that spawns while a pseudoconsole is being created) is not
  serialised by `platform::spawn_lock`; see item 10 above.

## russh crypto backend

`nekoterm-core` selects `russh` with `default-features = false` and explicit algorithm features using the `ring` crypto backend (never `aws-lc-rs`, which does not cross-build cleanly for Windows ARM64). `third_party/russh` is a patched copy of 0.66.1 wired by `[patch.crates-io]`.

## Windows-only files (owned by the Windows engineer)

Shared interfaces (`State`, `Event`, `SpawnOptions`, `Session`'s method set, `ShellProfile`, the
`platform` function names) change in a PR of their own, first.

* `crates/nekoterm-core/src/pty/windows.rs`
* `crates/nekoterm-core/src/pty/win_close_tests.rs` (tests of what a closed tab leaves running)
* `crates/nekoterm-core/src/platform/win_foreground.rs`, `win_foreground_unit_tests.rs` and `crates/nekoterm-core/src/pty/win_foreground_tests.rs` (foreground program and working directory of a ConPTY shell)
* `crates/nekoterm-core/src/pty/win_pump.rs` and `win_pump/tests.rs` (compiled everywhere; the Windows engineer owns the behaviour, and the fake in the tests is where a real finding about ConPTY should be encoded first)
* `crates/nekoterm-core/src/pty/win_cmdline.rs` (compiled everywhere; Windows engineer owns the behaviour)
* `crates/nekoterm-core/src/winjob.rs`
* `crates/nekoterm-core/src/shell/windows.rs`
* `crates/nekoterm-core/src/platform/windows.rs`
* `crates/nekoterm/build.rs`, `crates/nekoterm/windows/nekoterm.manifest`, `crates/nekoterm/windows/manifest_res.rs`,  
  `crates/nekoterm/windows/icon/*` (logo icon), `scripts/windows/make-icon.ps1`
* the `cfg(windows)` arms in `crates/nekoterm-core/src/ssh/auth.rs` (agent) and
  `crates/nekoterm/src/stats.rs` (`GetProcessTimes`)
* future: Windows packaging, installer, signing, a `scripts/windows/*.ps1` test driver, and the
  `cfg(windows)` ACL code for secrets.

## Verified on Windows 11 ARM64

Machine: Surface Laptop Ultra, NVIDIA RTX Spark N1X (20 cores, Blackwell GPU, driver 32.0.16.2114), 64 GiB,
Windows 11 Pro 26H1 build 28000. Native build with VS Build Tools 2026 (MSVC 14.52 ARM64, SDK 10.0.26100.0,
clang-cl). Checks run 2026-11-26 through a harness binary that drives `nekoterm-core` directly (release
profile), not through the GUI; SSH against OpenSSH on Debian 13 over the LAN. One machine, one GPU: the numbers
are indicative, not a benchmark. Items 1-7 and the debug-app numbers come from the first runs that day (their
raw output was not kept); items 8-15 and the other numbers from harness output kept on the machine, items 8, 9 and
14 rerun on main after the fixes.

| Item | Result |
|---|---|
| 1 Starts | Debug and release builds start, manifest embedded (gpui `windows-manifest` feature off), window renders on the N1X. Release builds natively with `GPUI_FXC_PATH` set to the SDK's `bin\10.0.26100.0\arm64\fxc.exe` |
| 2-5, 7 ConPTY | Spawn, input, `exit 7` → `Exited(7)`, output tail, resize (0×0 clamped), kill → `Closed`, drop kills the tree (no leftover conhost/OpenConsole/shell/`ping -t`), close with a stalled consumer, backpressure: all pass |
| 6 Sideload | Works with the matched pair; see the ConPTY section for the mismatched-pair finding |
| 8 Command lines | Rerun after the batch-quoting fix: 0 failures. A spaced or non-ASCII argument reaches a `.cmd` intact; arguments with cmd metacharacters are refused |
| 9 Exit codes | `exit -1` → `Exited(-1)`; access violation, fast fail, stack overflow, Ctrl+C on `ping.exe` → `Terminated(0xC...)`. `[Environment]::FailFast` in pwsh exits with 0x80131623, which is `Exited`, not `Terminated`; it is shown as `-2146232797 (0x80131623, .NET fail-fast)` (unit tests; the harness prints its own status line and still shows the decimal). `pwsh -c ping -t` plus Ctrl+C ends `Exited(1)`: pwsh catches the Ctrl+C and returns ping's code |
| 10 Handle inheritance | 40 sessions with 27-33 unlocked child creations per round alongside: every session ended normally, process exit → Exit event lag max 3.6 ms, none slow |
| 11 Shell discovery | pwsh (Store alias: `is_file()` is true), Windows PowerShell, cmd, WSL (Debian), Git Bash found and start. `default_profile()` started no `wsl.exe` or shell in 21,199 calls (the 1 ms process poller saw only four `git.exe`, which it cannot attribute; the harness counts that as a failure) |
| 12 SSH | Key auth, known_hosts accept/decline/replace, ssh_config with BOM/CRLF and `Include`, OpenSSH agent pipe (default, explicit, `//./pipe/` form) and Pageant: pass. Password auth not run (needs a person) |
| 13 ProxyCommand | `ssh.exe -W` through cmd.exe connects; drop and disconnect leave no `ssh.exe`/`cmd.exe`; metacharacter, non-ASCII and fullwidth host names refused |
| 14 Long paths | Policy off: see below. Policy on: not tested (admin) |
| 15 Permissions | known_hosts, its lock file and its directory: protected DACL with exactly user, SYSTEM, Administrators (`icacls`; outside the profile in the first run, and at 300-322 character paths on main). Vault: not done |

Findings from the run that became fixes: duplicate manifest, batch quoting, agent failure
reason in the auth error, DACL (long paths, crash leftovers), errors escaped once, one path
separator after `~`/`%d`, exit-status text, known_hosts line endings / held-open replace / hidden lock file.

### Measured

| Measure | Value |
|---|---|
| Local session, spawn → Exit event (cmd `/c`, pwsh, cmd and powershell interactive; n=40) | min 75, median 541, max 899 ms |
| Process exit → Exit event | median 3.0 ms, max 6.9 ms |
| Shell start to `exit` (profile spawn) | cmd 594 ms, pwsh 922 ms, powershell 967 ms, Git Bash 1251 ms, WSL Debian 1736 ms |
| `discover()` (runs `wsl.exe -l -q`) | 103-130 ms (n=3); `default_profile()` 0.2-0.4 ms |
| ConPTY output, 50 MB `type` | 1.8 MB/s kernel32, 2.2 MB/s sideloaded (median of 3); the limit is conhost's small writes |
| SSH connect (TCP → shell output), key auth | median 171 ms (n=3); handshake 33 ms, auth 22 ms, shell open 107 ms |
| SSH connect with agent auth | OpenSSH pipe median 93-101 ms, Pageant median 66 ms (n=3 each) |
| SSH through ProxyCommand (`ssh.exe -W`) | median 409-433 ms; drop → proxy processes gone 13-16 ms |
| SSH output, `base64` of 50 MB | 13.1-13.9 MB/s |
| Debug app: window shown / working set | 1.64 s / 98 MB (debug build) |
| Release app (9fd3c06): process start (`Process.Start` in the script) → visible window (`window_ms`) | 368-413 ms, median 381-386 ms (n=3, two runs of `smoke.ps1`) |
| Release app: first terminal frame (`NEKOTERM_PERF`, `first_frame_ms`) | 423-456 ms, median 437-452 ms. Measured from the app's own start ("ms since main", `stats.rs`), so it leaves out process creation and loader time and has a different zero than `window_ms` |
| Release app idle, 5 s after the window: working set / private bytes | 78 MiB / 126 MiB; peak working set 81 MiB (`nekoterm.exe` only, without the shell and ConPTY processes) |
| Release app: `WM_CLOSE` → exit | 60-80 ms, exit code 0 |
| Release app: SSH tab (`nekoterm ssh -i key user@host`) → TCP connection up | at most 0.7-1.6 s after the window (upper bound, 100 ms poll); the server sees the login |
| Release build time (`cargo build --release -p nekoterm`, warm dependencies) | 4 min 17 s; `nekoterm.exe` 13.0 MB |
| x64 release build on the ARM64 machine (`--target x86_64-pc-windows-msvc`, VS dev shell `-Arch amd64 -HostArch arm64`, cold) | 4 min 37 s; `nekoterm.exe` 14.9 MB; packaged with the x64 ConPTY pair, 7.08 MB zip |
| `--selftest`, release ARM64, Git Bash as the shell (n=2) | first frame 393-530 ms; flood 16.8-20.2 MB/s wall (the ConPTY/conhost cap, see the ConPTY section), parser alone 93-95 MB/s; keystroke to parsed 9.2 and 17.4 ms, to paint start 19.8 and 21.9 ms median (max 35-37 ms; measured with timestamps, see the latency budget below); idle 0 frames, 0.00-0.03 s CPU per 3 s; peak 105-111 MiB |
| x64 app under emulation, from the extracted x64 package (`smoke.ps1`, n=3) | window 477-496 ms (median 490); first frame 529-623 ms; idle 107 MiB working set / 154 MiB private; SSH login seen by the server; x64 `conpty.dll` loaded and `OpenConsole.exe` started from the package folder |

### Keystroke latency and first frame

Profiled with throwaway instrumentation (not committed) and small ConPTY test programs outside the repo; release
build, Git Bash `-i` unless noted, 60 Hz display.

| Stage | Median | How measured |
|---|---|---|
| Raw ConPTY echo, no NekoTerm code (kernel32 / sideloaded) | bash 2.1-3.2 ms (p90 up to 17: bash's own echo is sometimes late), cmd 0.3-0.4 ms; sideloaded 1.7 ms | own program, n=30 per run, several runs |
| Through `nekoterm-core` `Session` (reader, pump, coalescer) | bash 2.1-3.6 ms; the pump adds about 0.1 ms (50-170 µs per hop) | n=3×30; timestamps inside the pump |
| Keystroke write → parser done, in the app | 3.7-5.2 ms | true timestamps added to the selftest, n=12 ×2 |
| Parser done → paint start | 5.7 and 15.6 ms in two runs (expected 0-16.7, 8.3 on average) | same |
| Keystroke write → paint start | 19.2-19.5 ms | same |

The selftest now records these timestamps itself (write time, end of the parser's batch, start of the next paint) instead of timing a 1 ms polling loop, which on Windows fires far less often and used to add about 15 ms per step (it reported 17.9-20.4 ms to parsed and 31-35 ms to paint). Two runs after the change: 9.2 and 17.4 ms to parsed, 19.8 and 21.9 ms to paint start (medians, n=12; the spread is the shell's own echo timing).
On `main` after split panes (2026-11-27, `smoke.ps1 -RunSelftest`, one run): 2.8 ms to parsed, 16.1 ms median and 18.4 ms max to paint start (n=12), parser done to next frame 7.1 ms; first frame 348.5 ms median over 3 launches.
Measure only on an unlocked, visible desktop: with the session locked (the lock screen up, `LogonUI` running) DWM throttles presentation and keystroke to paint reads 490-760 ms on every build back to the timestamp change, which is not a NekoTerm regression.
Of the real 19 ms, most is gpui's frame scheduling: on Windows a repaint waits for the next vblank
(the VSyncProvider thread calls `DwmFlush`, then invalidates the window), and scan-out can take up to one more vblank
after paint start (not measured). `pty/coalesce.rs` adds no delay to a single echo (the first read after idle flushes at
once). Windows PowerShell 5.1 echoes about 16 ms after the key on kernel32 because PSReadLine hides the cursor first
and echoes later; that is the shell. Nothing in the Windows-owned PTY code is worth changing for latency.

First frame, 444-455 ms after `main` (3 launches; process creation to `main` 22-25 ms warm, 209 ms cold): gpui
platform init about 305-320 ms, mostly creating the Direct3D 11 device (`D3D11CreateDevice` 120-140 ms on its own) plus
DirectWrite; window and renderer about 35 ms; store open under 1 ms (prefetched); `Root::new` to the PTY spawned
77-93 ms (`Session::spawn` 43-65 ms, of which `CreatePseudoConsole` about 25 ms, plus shell discovery); spawn to first
terminal frame 7-9 ms. The first sideloaded `CreatePseudoConsole` in a process took 247 ms once, 26 ms afterwards.

The PTY spawn and shell discovery now start on a thread before `Application::run` (`root::prefetch_shell`,
like the store prefetch): the first tab takes that shell when the loaded settings still ask for the default shell
(no `default_shell`, no `default_shell_args`) and no command-line request opens the first tab; it is resized to the
real grid first (the prefetch starts at 80x24). With any other setting the prefetched shell is dropped, which kills
it, and the tab spawns the configured one as before; a failed prefetch falls back the same way. Measured with
`smoke.ps1`, 2 x 3 launches each, release ARM64, medians: first frame 394 and 420 ms on `main`, 334 and 336 ms
with the prefetch (about 60-85 ms); `window_ms` 347 and 361 vs 347 and 349 (the window opens before the tab).
Checked: with `default_shell = cmd.exe` the tab runs `cmd.exe` and no PowerShell remains; the selftest with Git
Bash seeded passes. The prefetch is Windows-only (`SHELL_PREFETCH`): ConPTY repaints on the resize, but on Unix
output written before the resize (a `PROMPT_SP` line, a right prompt, a MOTD) would stay at the wrong width. The first
tab waits at most 250 ms for a prefetch still starting, then spawns itself. The vsync wait and the D3D11 device creation are gpui's.

### Long paths with `LongPathsEnabled` off

The machine policy is off by default and needs an administrator to turn on; with it off, Windows ignores the
manifest's `longPathAware`. Measured with directories of 250-400 characters:

| Case | Result |
|---|---|
| Files through `std::fs` (config, Include, IdentityFile, known_hosts content) | Work: Rust's std adds `\\?\` itself |
| known_hosts append (creating the directory) / replace, 312-322 characters | Work on main, with the protected DACL on the file and directory (before the long-path fix in the DACL code: error 123, nothing written) |
| Local tab with a working directory of 259 characters or more (cmd, pwsh) | Fails: `CreateProcessW failed: The directory name is invalid. (os error 267)`. 258 characters works (measured 254-261) |
| Program or `.cmd` file whose path is over 260 characters | Fails: `The system cannot find the path specified. (os error 3)` |
| `PATH` entry over 260 characters | Our lookup finds the program (std handles long paths), then `CreateProcessW` fails with error 3 as for a long program path; cmd's own lookup does not search it ("not recognized") |

The process-creation limits are Windows' own (`CreateProcessW` does not take `\\?\` for the working directory)
and hold whatever NekoTerm does, unless the policy is on. When CreateProcessW fails and the working directory or program path is 260 characters or longer, the error now
ends with a hint giving the length and, if LongPathsEnabled is not 1 in the registry, naming that policy (the
original OS error text is kept). Tested for the working directory; the program-path and `PATH` cases go through the
same code but were not rerun with the hint.

### Keyboard and mouse in the window

Release build, cmd.exe tab. Input was sent with `SendInput` to the NekoTerm window only (the run stops if any other
window takes the foreground), and only the window's client area was captured.

- Typing (`echo` plus Enter), editing keys (Backspace), non-ASCII text (`é`, CJK, an emoji, sent as Unicode
  key events) and Ctrl+C at a running `ping -t` all reached the shell and showed as expected.
- Selection and copy: a left-button drag over an output line highlights exactly that text. The drag alone does not
  copy (no copy-on-select by default). Ctrl+Shift+C put exactly `nekoterm-copy-check-42` on the clipboard, and
  Ctrl+Shift+V pasted it back into the shell unchanged.

### X11 forwarding

Run against VcXsrv 21.1.16.1 (x64, under emulation) and a Debian test host: restricted and trusted forwarding both worked
(`xdpyinfo` ran on the host, window counts 1 and 0 respectively), a wrong cookie was refused cleanly, and with no X server running
the failure was clean in about 2.4 s. The owner check on the local X server (the listener's user SID must equal ours; looked up
in the TCP table through the connection itself) is unit-tested: row matching and port byte order on every OS, and on Windows
that this process's own listener passes and a connection without a matching row is refused.

The app's GUI flow was then run on screen (release build of main, throwaway data folder, the same VcXsrv with cookie
authentication, DISPLAY unset so the default localhost:0 applied, XAUTHORITY pointing at the cookie file, and an ssh_config
that says ForwardX11 yes and ForwardX11Trusted yes for the host). Three bookmarks to the test host (Restricted, Off, Trusted), key authentication; the steps in order:
- Restricted: no question; on the host DISPLAY=localhost:10.0, xdpyinfo exit 0, no XTEST. xlogo opened a native window
  through VcXsrv (captured by its window handle) and the chip read "X11 restricted · 1 window"; the popover showed the setting's
  source, the local display, the window counts and what the mode lets the host do.
- Off: nothing forwarded although ssh_config says yes (DISPLAY unset on the host, xdpyinfo fails), no chip, no question.
- Trusted, first use: the question opened with focus on "Cancel the connection" and showed the host key. "Use restricted this
  time" gave a restricted forward (no XTEST); the next connection asked again. "Allow trusted for this host" gave XTEST, and the
  chip turned to the attention colour; the popover said "Trusted: you allowed it for this host key".
- "Stop forwarding for this session": the next X client on the host failed, the shell kept working, the chip read "X11 stopped"
  and the popover counted the refused window.
- Trusted again: no question (the app logged "answered from the remembered list"), XTEST present.
- With VcXsrv stopped, a restricted bookmark still connected; nothing was forwarded (DISPLAY unset on the host) and the chip
  read "X11 unavailable" with the reason (connection refused) in the popover.

Not covered: a second Windows user's listener; long-lived or several windowed clients at once; X servers other than VcXsrv.

### Not run on the device

Anything in the GUI beyond the window appearing, an SSH tab logging in, the scripted `--selftest` session and the
keyboard and mouse checks above (IME, multi-line or block selection, right-click, scrollback selection);
password and keyboard-interactive auth; telnet, serial, session
logging, SFTP; long paths with the policy on; FAT/exFAT and network-share volumes for the DACL code; an x64 build on
real x64 hardware.

## Smoke test (release build)

```
pwsh -File scripts\windows\smoke.ps1 [-Exe <path>] [-Runs 3] [-SkipStartup] [-SkipSsh] [-RunSelftest]
```

Runs against a throwaway profile (`NEKOTERM_DATA_DIR` under `-ScratchDir`, default `%TEMP%\nekoterm-smoke`), writes
`smoke-<timestamp>.json` to `<ScratchDir>\results`, exits 1 on any failure.

* **Startup**: launches the exe `-Runs` times (plus one profile-creating run), polls for a visible top-level window of
  the process, samples working set / private bytes (MiB, fields `*_mib`) 1 s and 5 s after the window appears, closes
  with `WM_CLOSE` (kills after 6 s and reports a failure). `window_ms` is measured from `Process.Start` in the script;
  `first_frame_ms` is the app's own "ms since main" from the `PERF first-terminal-frame` line (a missing line is a
  failure), so the two have different zeros. `confirm_on_close` is switched off in the scratch profile's
  `nekoterm.db` through `winsqlite3.dll` (after the first run created the settings table, polled up to 10 s, and
  read back; the stage fails if it did not take) so `WM_CLOSE` is not held by the confirmation dialog. Started
  processes are killed in a `finally` block and the JSON is always written.
* **SSH**: `nekoterm ssh -i <key> user@host` with a private `NEKOTERM_KNOWN_HOSTS` (host key pinned by a first `ssh.exe -o StrictHostKeyChecking=accept-new` call; Windows' `ssh-keyscan` prints no key for the Debian 13 test server: `choose_kex: unsupported KEX method sntrup761x25519-sha512@openssh.com`) and
  `NEKOTERM_SSH_CONFIG` (the `ssh.exe` pre-check calls pass the same private config with `-F`, so `~/.ssh/config`
  is not read); passes when the process holds an ESTABLISHED connection to host:22 and, within 10 s, `who` on the
  server shows one more login from this machine's address (`who` lines containing `(<ip>)`). The connect time is an
  upper bound (100 ms poll). If pinning or the pre-count fails, the app is not launched for this stage. The target comes from `-SshTarget user@host` or `NEKOTERM_SMOKE_SSH_TARGET` (no default; without one the stage is skipped); the key defaults to `~\.ssh\nekoterm_test`.
* **Selftest** (`-RunSelftest`, off by default because it takes about a minute): seeds Git Bash as `default_shell` in
  the scratch profile, runs `nekoterm --selftest <dir>` and prints the main numbers from its `result.json` plus an
  external peak working set. The result is read as a hashtable because the per-thread CPU map has an unnamed thread.

## Packaging

Per-user zip, no administrator rights for build or install. Needs the release `nekoterm.exe` (see "Release shaders") and the extracted ConPTY nupkg (see "`conpty.dll` and `OpenConsole.exe`"):

```
scripts/windows/package.ps1 -Arch arm64 -Exe <nekoterm.exe> -ConptyDir <extracted nupkg dir> -OutDir <dir>
```

It writes `NekoTerm-<version>-windows-<arch>.zip` and a `.sha256` (version from `crates/nekoterm/Cargo.toml`). It fails if the PE machine field of `nekoterm.exe`, `conpty.dll` or `OpenConsole.exe` differs from `-Arch` (this closes the mixed-pair gap above), or if either ConPTY file (and its staged copy) lacks a valid Authenticode signature whose signer's O= is exactly `Microsoft Corporation` and whose chain ends in a Microsoft root. The version is read from the `[package]` table of `crates/nekoterm/Cargo.toml` (`version.workspace = true` falls back to `[workspace.package]` in the root `Cargo.toml`). The zip holds the three binaries, `install.ps1`, `uninstall.ps1`, `README.txt` and `licenses/` (`NekoTerm-LICENSE.txt`, the repo `LICENSE` (PolyForm Noncommercial 1.0.0); `ConPTY-MIT-LICENSE.txt`, the microsoft/terminal MIT text; `ConPTY-NOTICE.txt`; `THIRD-PARTY-RUST.txt`; all from `copy-licences.ps1`, see "Licence notices").

`install.ps1` stages the files in a sibling temporary folder, checks their SHA-256 against the package, writes `install-manifest.txt` (version, arch, every file, plus `os_integration=1` and any claimed `scheme=<scheme>` lines), then renames the old folder aside and the new one into place (the old one is put back if that fails; files an older version had and this one lacks go with the old folder). It installs to `%LOCALAPPDATA%\Programs\NekoTerm`, adds a Start Menu shortcut in the user's own Programs folder, writes an HKCU uninstall entry (with `EstimatedSize` and `QuietUninstallString`), and registers per-user URL protocol handlers (`ssh://`, `telnet://`, `rdp://`, `vnc://` via ProgIds `NekoTerm.URL.*`, `Capabilities\URLAssociations`, `RegisteredApplications`, and non-clobbering direct `Software\Classes\<scheme>` keys) plus Explorer "Open in NekoTerm here" (`Directory\Background\shell\NekoTerm` and `Directory\shell\NekoTerm` passing `--dir "%V\."` / `"%1\."`) unless `-NoRegistry` or `-NoOsIntegration`. It refuses to run elevated (an elevated session may be another user's profile) unless `-AllowElevated`, refuses a target folder that holds files it did not install, a drive root or the profile folder, stops if NekoTerm is running from the install folder or a `nekoterm` process path cannot be read, and never touches the data folder. The CPU check uses `RuntimeInformation.OSArchitecture` first. Relative paths are taken from the PowerShell location.

`uninstall.ps1` works only on an installed copy: without `install-manifest.txt` (the extracted zip, any other folder) it refuses. It removes exactly the listed files (no recursive delete, no links), then the folder if empty; the shortcut only if it points at this install's exe, the registry entry only if its `InstallLocation` is this folder, and the OS integration keys (removing `NekoTerm.URL.*`, `Software\NekoTerm\Capabilities`, `RegisteredApplications\NekoTerm`, Explorer entries, and only direct `Software\Classes\<scheme>` keys recorded in the manifest that still point to this install's exe). It keeps data unless `-RemoveUserData`, which deletes only `nekoterm.db` (+ `-wal`, `-shm`, `-journal`) and `nekoterm-export-YYYYMMDD.json` after checking that the data folder is absolute, holds `nekoterm.db`, is not a drive root, the profile folder or a parent of it, and is not a junction or link; it prints the folder first. It sets the working directory to `%TEMP%` before deleting and waits for Enter at the end with `-Interactive` or `-FromUninstallEntry` (what the Apps & features entry passes); `-Quiet` never waits. Test hooks: `-InstallDir`, `-StartMenuDir`, `-NoRegistry`, `-NoOsIntegration`, `-NoShortcut`, `-DryRun`.

Checked on the ARM64 device (build 28000, Windows PowerShell 5.1 and 7): package build, mixed-pair refusal, install into a redirected folder, upgrade, uninstall with and without `-RemoveUserData`, and a start of the installed exe (window title "pwsh - NekoTerm", `conpty.dll` loaded from the install folder with an `OpenConsole.exe` child, so `Sideloaded`). Not run: the real Start Menu, the HKCU entry, an elevated refusal, the x64 package.

**Release script.** `scripts/windows/release.ps1 -ConptyDir <extracted nupkg dir> [-Arch arm64|x64|all] [-OutDir <dir>] [-Smoke] [-SshTarget user@host] [-SkipBuild]` does the whole chain in one PowerShell 7 session: it checks the prerequisites (Build Tools with the MSVC tools for the target, found through `vswhere` or the standard Build Tools folder; clang-cl; the newest Windows SDK `fxc.exe`, exported as `GPUI_FXC_PATH` unless that is already set; the Rust target of the toolchain in `rust-toolchain.toml`; the ConPTY package folder), lists everything missing and exits 2 without downloading or installing anything, then enters the Visual Studio developer environment for the target (`vcvarsall.bat`, in-process, undone afterwards), runs `cargo build --release -p nekoterm --target <triple>` (honours `CARGO_TARGET_DIR`) and `package.ps1`, and with `-Smoke` extracts the zip to a temporary folder and runs `smoke.ps1` against the extracted `nekoterm.exe` (the SSH stage only with `-SshTarget` or `NEKOTERM_SMOKE_SSH_TARGET`). It ends with a summary (exe size, zip, SHA-256, build time, smoke result) and exits 1 if any step failed. `-Arch all` builds both; an arm64 package is not smoke-tested on an x64 host. For each architecture one run writes all three distributables with their `.sha256`: the zip, `NekoTerm-Setup-<ver>-<arch>.exe` (installer) and `NekoTerm-portable-<ver>-<arch>.exe`; `-SetupSmoke` and `-PortableSmoke` test the last two. Measured 2026-11-27 (`-Arch all -SetupSmoke -PortableSmoke`, fresh build): arm64 build 603 s, x64 666 s; setup smoke 32/32 and portable smoke passed for both (x64 under emulation).

**Install smoke.** `scripts/windows/install-smoke.ps1 -Zip <zip> [-InstallerShell powershell|pwsh] [-ScratchDir <dir>] [-SkipSmoke] [-Upgrade] [-KeepWork] [-UninstallScript <uninstall.ps1>]` (or `release.ps1 -InstallSmoke`) tests the installed package end to end in a throwaway folder. `install.ps1` runs under Windows PowerShell 5.1 (default) or pwsh with `-InstallDir`, a redirected `-StartMenuDir` and `-NoRegistry`, so the real `%LOCALAPPDATA%\Programs`, Start Menu and HKCU are not used; at the end the script compares the real install folder (tree hashes), the real shortcut and the real uninstall entry (`InstallLocation`, `DisplayVersion`) with their state before. It checks `install-manifest.txt` (header, version, arch, every listed file present and identical to the zip, no unlisted file on disk) and that the shortcut targets the installed exe with that exe as `IconLocation`. It runs `smoke.ps1` (startup stage, 1 run, no SSH, `-DataDir` set to the throwaway profile) against the installed exe, then launches the installed exe once more and requires that its only `conpty.dll` module is the installed one and that its `OpenConsole.exe` child runs from the install folder (the app and any leftover `OpenConsole.exe` are ended and waited for before the uninstall). Last it runs the installed `uninstall.ps1 -Quiet` (with `NEKOTERM_DATA_DIR` pointing at the throwaway profile) and asserts that the install folder and shortcut are gone and the profile is unchanged (sizes and SHA-256). That last check proves only that a plain uninstall, without `-RemoveUserData`, leaves data alone. It writes `install-smoke-<shell>-<timestamp>.json` to `<ScratchDir>\results`, removes the throwaway folders unless `-KeepWork`, and exits 1 on a failed check and 2 on a setup error (the JSON is still written). `-SkipSmoke` leaves out the `smoke.ps1` step: the app opens 3 short windows per run, 1 with it. `release.ps1 -InstallSmoke` runs the 5.1 pass in full with `-Upgrade` and a pwsh pass with `-SkipSmoke` (5 windows), also when `-Smoke` failed. Not covered: the HKCU entry (`-NoRegistry`), the real Start Menu. **Upgrade in place** (`-Upgrade`, before the uninstall): package B is built from the extracted package A (same binaries, `version.txt` changed, `licenses\upgrade-extra.txt` added, `licenses\ConPTY-MIT-LICENSE.txt` removed). B is installed over the installed A with the same throwaway folders (under the chosen installer shell) and the script checks: exit 0, manifest shows the new version, the added file is present and the removed one gone, every listed file matches B, no `.new-*` or `.old-*` sibling folder, the data folder is unchanged (hashes), and the shortcut still targets the exe. It then starts the installed exe and runs the installer for B again, which must exit non-zero with "NekoTerm is running from ... Close it and run the installer again." and name the test app's process id, and leave the install tree unchanged. The binaries in B are the same as in A, so only `version.txt` and the manifest show the swap. It adds one app launch (two if the earlier launches left no profile). Not covered by it: the HKCU entry and the real Start Menu. Before step 6 it waits (up to 30 s) until every app and OpenConsole.exe it started has exited, and `-UninstallScript` runs another uninstall.ps1 instead of the zip's copy (to test a fixed script against an older zip). `scripts/windows/test-uninstall-retry.ps1` tests uninstall.ps1 alone against a held file and a running process (a renamed ping.exe, never the app).

### Setup exe (installer with uninstall)

`NekoTerm-Setup-<version>-<arch>.exe` is the "typical Windows installer": double-click, confirm, done; it appears in Settings > Apps with an Uninstall button. It is our own small exe (`crates/nekoterm-setup`, no GUI toolkit; dialogs are `MessageBox`es (the "still running" question is a task dialog with its own button labels, from the embedded `setup.manifest`; without it, a Yes/No box), so there is no progress bar, the copy takes about a second) and needs no administrator rights.

* **Build**: `scripts/windows/build-setup.ps1 -Arch <arch> -Zip <package zip> -OutDir <dir>` builds the stub (`cargo build --release -p nekoterm-setup`, with `-C target-feature=+crt-static` so no Visual C++ redistributable is needed; it fails if the stub imports `VCRUNTIME*.dll`), checks its PE machine field against `-Arch` and `arch.txt` in the zip, and writes `stub + zip + trailer` to `NekoTerm-Setup-<version>-<arch>.exe` plus a `.sha256`. Trailer: `NEKOTERMSETUPv1\0` (16 bytes), zip length (u64 LE), SHA-256 of the zip (32 bytes). Nothing is compiled in (no `include_bytes!`), so one stub serves every package. `release.ps1` runs it after `package.ps1` for each architecture, so a release makes the zip, the setup exe and both `.sha256` files for arm64 and x64.
* **Install** (`/S` silent, `/dir=<path>`, `/desktop`, `/no-os-integration`): reads its own file, checks the SHA-256 and unzips from memory (names, sizes and CRC-32 checked) before anything is written; refuses a package for the wrong CPU (x64 packages are accepted on ARM64); installs to `%LOCALAPPDATA%\Programs\NekoTerm` (refuses a drive root, the profile folder, a relative path, and a non-empty folder that has no `install-manifest.txt`); asks "Install NekoTerm <version> for this user?" and, separately, about a desktop shortcut (default No); writes each file as `<name>.nt-new` and then renames it into place, an existing file going to `<name>.nt-old` first, with a full rollback if any step fails (so an upgrade is in place and `conpty.dll` and `OpenConsole.exe` never come from different versions); drops files an older version had; writes `install-manifest.txt` (same format as `install.ps1`, plus `regkey=`, `shortcut=`, `os_integration=1`, and claimed `scheme=` lines), `uninstall.exe` (the bare stub, no payload), the Start menu shortcut (and the desktop one if asked), the HKCU `...\Uninstall\NekoTerm` entry (DisplayName, DisplayVersion, Publisher, DisplayIcon, InstallLocation, UninstallString, QuietUninstallString, EstimatedSize, NoModify=1, NoRepair=1), and (when `regkey` is `"NekoTerm"` and `/no-os-integration` is not passed) per-user HKCU URL protocol handlers (`ssh://`, `telnet://`, `rdp://`, `vnc://` via ProgIds, `Capabilities`, `RegisteredApplications`, and non-clobbering direct `Software\Classes\<scheme>` keys) and Windows Explorer "Open in NekoTerm here" context menu entries (`Directory\Background\shell\NekoTerm` and `Directory\shell\NekoTerm`). Redirected `/regkey=<name>` test runs skip global OS integration so they never affect a real installation. The `.ps1` scripts in the zip are not installed. It refuses while a `nekoterm.exe` or `OpenConsole.exe` runs from the install folder (exit 3, message with the process id; paths are compared in their resolved long form, and a `nekoterm.exe` whose path cannot be read, such as another user's, counts as running, like `install.ps1`). It refuses a junction, symbolic link or other link at any level below the install folder (nothing is written through it), asks before replacing a newer version with an older one (default No; with `/S` it proceeds and logs it), and cleans up the remains of an interrupted run (`.nt-new` files; an `.nt-old` file is put back if its replacement never arrived) instead of refusing the folder. A damaged manifest gets a message telling the user to delete the folder by hand and run Setup again.
* **Uninstall** (`uninstall.exe /uninstall [/S] [/purge]`, or Settings > Apps): needs `install-manifest.txt`. If NekoTerm is running from the install folder, a dialog "NekoTerm is still running" offers "Close NekoTerm and continue" or "Cancel" (no process ids on screen; they go to the log). On "Close", Setup sends the same close request as the window's close button (WM_CLOSE to the top-level windows of the app itself, never to its OpenConsole.exe helpers, so the app asks its own unsaved-work and running-session questions) and waits up to 15 s. If the app is still there it says so and offers "Try again" (which only checks again, so a question open in the app is not cancelled) or "Cancel". Setup never ends the process; with `/S` it refuses with exit 3 and a plain log message. After that the uninstall removes exactly the listed files, then the shortcuts that still point at the installed exe, the registry entry if its `InstallLocation` is this folder, OS integration entries owned by this install (removing `NekoTerm.URL.*`, `Software\NekoTerm\Capabilities`, `RegisteredApplications\NekoTerm`, Explorer entries, and only direct `Software\Classes\<scheme>` keys recorded in `install-manifest.txt` that still point to this install's exe), empty subfolders. A running exe cannot delete itself, so the first process copies itself to `%TEMP%`, runs the work from there and waits for it (the exit code is passed on); a detached `cmd` then removes `uninstall.exe`, the folder (only if empty, so files the user added stay) and the copy about two seconds later. Everything that can fail is checked first: the `/purge` plan, links below the folder, and every listed file is renamed to `<name>.nt-del` (a locked file cannot be renamed, retried for 6 s); on any problem all renames are undone, the message names the files, and nothing was removed. Only then are the files deleted, then the data (`/purge`), then the shortcuts and the registry entry, then the manifest and the empty folders at every level; if the purge fails, `uninstall.exe`, the manifest and the registry entry are still there, so running the uninstall again finishes it. The "uninstalled" dialog is shown before the cleanup helper starts; the helper waits (up to about 90 s) until `uninstall.exe` can be deleted, and gets its paths through environment variables so no character in them can change the command. The `%TEMP%` copy has a random name and is created with create-new. Setup calls `SetDefaultDllDirectories(System32)` first, so a DLL planted next to it is not loaded. Hidden test hook `/uitest=<ms>` replaces every dialog by a pause (and answers Yes only to the install and uninstall questions). The data folder is never touched unless `/purge`, which applies the `uninstall.ps1 -RemoveUserData` rules (only `nekoterm.db`, its `-wal`/`-shm`/`-journal`, `nekoterm-export-<digits>.json`, only in an absolute dedicated folder that holds `nekoterm.db`).
* Exit codes: see the list below (0, 1, 2, 3, 4). Errors go to `%TEMP%\NekoTerm-Setup.log` (and a dialog unless `/S`). Hidden test hooks: `/regkey=<name>`, `/startmenu=<dir>`, `/desktopdir=<dir>`, `/waittimeout=<ms>`.
* **In-app update** (`NekoTerm-Setup-<version>-<arch>.exe /S /waitpid=<pid> /relaunch`): the running app starts the new setup exe with its own process id and exits. `/waitpid=<pid>` waits up to 60 s for that process to exit before the normal checks (`<pid>` must be a positive whole number of digits only, otherwise exit 2; the setup's own pid is refused with exit 2; a pid that is not running, or one that cannot be waited on, carries on at once). After the wait, the "NekoTerm is running" check also keeps polling for a fixed 5 s, because `OpenConsole.exe` children end a moment after the app. Only a process whose image is `nekoterm.exe` is waited for: a pid that now belongs to another program counts as not running (pids get reused). If the process cannot be opened for query (access denied) it is opened for waiting only, without that name check. If the process is still running when the time is up, exit 4 and nothing is changed. `/relaunch` starts the installed `nekoterm.exe` after a successful install or upgrade: no arguments, working directory the user profile, the same user and the same (non-elevated) token, no inherited handles (`CreateProcessW` with `bInheritHandles` false); if Setup itself is elevated (including a PC with UAC off, where everything runs elevated) it does not start the app, so no elevated NekoTerm is ever started by Setup. A failed start is logged as a warning and the exit code stays 0. When the install fails after the app has exited (exit 1, or 3), Setup starts the existing installed `nekoterm.exe` (the old version, left intact by the rollback) if there is one, logs it, and keeps the failure exit code; exit 2 and 4 never relaunch (the app was not stopped); a cancelled install does not relaunch; with `/relaunch` the "Start NekoTerm now?" question is not asked. Both flags are rejected with `/uninstall` (exit 2); the hidden `/waittimeout=<ms>` (1 to 600000, only with `/waitpid`) shortens the wait for tests.
* Setup exit codes: 0 done (also "cancelled"), 1 failed, 2 bad command line, 3 NekoTerm is still running from the install folder, 4 timed out waiting for the `/waitpid` process.
* The SHA-256 in the trailer detects a damaged or truncated download; it is not a signature (whoever can edit the exe can edit the hash). The exe is unsigned, so SmartScreen warns; publish the `.sha256` files.

**Setup smoke.** `scripts/windows/setup-smoke.ps1 -Setup <setup exe> [-SkipSmoke] [-KeepWork]` (or `release.ps1 -SetupSmoke`) installs into a throwaway `/dir` with a throwaway `NEKOTERM_DATA_DIR` and checks: a setup exe with one payload byte changed, a drive-root `/dir` and a relative `/dir` are refused and write nothing; silent install with `/desktop` (files equal the manifest, `uninstall.exe` is the bare stub, every registry value, both shortcuts); `smoke.ps1` against the installed exe; an upgrade by a setup B (other version, one file added, one removed: new `DisplayVersion`, no `.nt-new`/`.nt-old` leftovers, data folder unchanged); with the installed app running, install and uninstall are refused (exit 3, pid in the log, tree and registry unchanged); silent uninstall (exit 0, folder including `uninstall.exe` gone within 20 s, registry and shortcuts gone, data folder unchanged, the `%TEMP%` copy gone); a `/purge` uninstall removes only the NekoTerm data files. Redirected-key scenarios: install over the remains of an interrupted install; a `mklink /J` junction in place of `licenses` (upgrade and uninstall are refused, the file outside the junction is untouched, nothing is left half-removed, and after removing the junction the uninstall rerun completes); a locked file (uninstall fails naming it, tree unchanged, completes after the lock is released); a silent downgrade (proceeds, logged); the interactive install and uninstall paths with `/uitest` (the uninstall dialog stays up 3 s and the folder, including `uninstall.exe`, must still be removed). It uses the real HKCU entry and Start menu (the default code path) when no NekoTerm install exists on the PC, otherwise `/regkey` and `/startmenu` redirect them, removes what it created, and compares the real state with the state before. Not covered: an elevated run, the interactive dialogs (the flow with prompts was not clicked through), a per-user install on a PC with another user's NekoTerm running, localisation, an upgrade over an `install.ps1` install (the manifest format is shared, not tested), a real Start menu on a PC that already has NekoTerm. It also covers the in-app update: with the installed app running, `/S /waitpid=<app pid> /relaunch` waits, the script closes the app with WM_CLOSE about 2 s later (`confirm_on_close` is switched off in the throwaway profile first), the upgrade is checked by registry and manifest version, a new `nekoterm.exe` from the install folder must be running and is closed; `/waittimeout=1500` must give exit 4 with the app untouched, a pid that is not running must not delay the install, and malformed `/waitpid` values must give exit 2.
**Licence notices.** The package carries NekoTerm's own licence, the microsoft/terminal MIT text, `ConPTY-NOTICE.txt` and `THIRD-PARTY-RUST.txt` (every Rust crate in the Windows programs; `scripts/windows/gen-third-party.ps1`). `ConPTY-NOTICE.txt` includes the upstream `NOTICE.md` of microsoft/terminal (OpenConsole's third-party notices), pinned to a commit. The zip (and so the setup exe, which embeds it) gets them from `package.ps1`, which calls `scripts/windows/copy-licences.ps1`: `licenses/NekoTerm-LICENSE.txt`, `ConPTY-MIT-LICENSE.txt`, `ConPTY-NOTICE.txt` and `THIRD-PARTY-RUST.txt`; it fails when a file is missing or `THIRD-PARTY-RUST.txt` is stale (`gen-third-party.ps1 -Check`). `build-portable.ps1` runs the same `-Check` before it builds. The file also holds the Rust standard library's notice (Part 3, from the pinned toolchain's own `share/doc/rust/COPYRIGHT-library.html`, no download); it lists the crates of both Windows targets without build-time crates (`cargo tree -e normal,no-proc-macro`) and needs only their sources (`cargo metadata --filter-platform`, `cargo fetch --locked --target <triple>`). `-Check` runs in the release workflow (the `guard` job, before the long build, and again in `package.ps1` on each runner). It does not run in the Forgejo CI: that image has no PowerShell 7. After a `Cargo.lock` or toolchain change run `scripts/windows/gen-third-party.ps1` and commit the result. Also checked: no crate is used under a GPL or LGPL licence, and `ConPTY-NOTICE.txt` names the ConPTY version pinned in `scripts/ci/conpty-nupkg.sha256`. The portable exe prints its notices with `--license` and `--third-party`. The exe is unsigned (SmartScreen warns) and so are the scripts (Windows PowerShell 5.1 may need `-ExecutionPolicy Bypass`).

## Portable single-file exe

`NekoTerm-portable-<version>-<arch>.exe` is the normal release exe shipped alone: run it from any folder, no installer, no administrator rights. Settings, bookmarks and the vault stay in the standard per-user data folder, `%APPDATA%\nekoterm` (the same folder the installed build uses, or the folder `NEKOTERM_DATA_DIR` names); to remove NekoTerm delete the exe, and delete that folder too if you also want the settings gone. Nothing is written next to the exe.

Licence notice: the exe ships alone, so the notice is inside it. Its VERSIONINFO resource (Explorer: Properties, Details; `(Get-Item nekoterm.exe).VersionInfo`) has `LegalCopyright` and `Comments` with the PolyForm Noncommercial 1.0.0 name and URL and the `Required Notice:` line from `LICENSE`, read at build time by `crates/nekoterm/build.rs` (the resource is a `.res` made by `windows/version_res.rs`, as the manifest and icon are; the setup stub gets the same through `crates/nekoterm-setup/build.rs`). `nekoterm --license` prints the full `LICENSE` (the release exe is a GUI-subsystem program, so from a console it prints nothing unless its output is redirected, for example `nekoterm --license | more`; the same holds for `--help` and `--version`). The zip and installer also carry `licenses\NekoTerm-LICENSE.txt`.

Build: `scripts/windows/build-portable.ps1 [-Arch arm64|x64|all] [-OutDir <dir>]` (same prerequisites as `release.ps1`; it writes the exe and a `.sha256`, and checks the PE machine type). Test: `scripts/windows/portable-smoke.ps1 -Exe <exe>`.

Trade-offs of having no `conpty.dll` / `OpenConsole.exe` beside the exe: the fallback to the Windows built-in ConPTY (`kernel32`, `conhost.exe`) is automatic (`pty/windows.rs`; `Session::conpty_source()` reports `Kernel32`). The built-in one is the Windows version's, not Microsoft's newer redistributable: it is older on a stale Windows build and has the throughput (1.8 vs 2.2 MB/s on a 50 MB `type`, see above) and behaviour of that build. Use the zip package for the sideloaded one.

Sharing the data folder with an installed copy: the two copies are one profile. The single-instance lock (`nekoterm.lock`) and hand-over are per data folder, so launching one while the other runs hands the request to the running window whichever exe it is (the hand-over line is versioned; an older running copy answers that it is older and nothing is opened). The database only moves forward: a newer copy migrates it, and an older copy then refuses to open it ("data file is from a newer NekoTerm", nothing changed). Use different `NEKOTERM_DATA_DIR` values to keep the copies apart.

## Working directory and foreground program

`platform::foreground(shell_pid)` and `foreground_group` have a Windows backend (`platform/win_foreground.rs`), so new tabs and splits open in the directory of the pane's foreground program and the title shows it, without the shell sending OSC 7 (cmd and PowerShell do not).

* **Foreground.** Windows has no foreground process group. The rule is: the newest live descendant of the shell that is attached to the same console host (`NtQueryInformationProcess`, class `ProcessConsoleHostProcess`), else the shell. Descendants come from a toolhelp snapshot and parent pids; a parent pid is believed only when the child is not older than the parent (creation times), so a reused pid does not pull in a stranger. A GUI program (no console) and a program started in its own console are not the foreground. `group` is that process's pid. The caller still holds the shell's process handle, so the shell pid cannot be reused while it is asked about.
* **Directory.** Read from the target's PEB: `ProcessBasicInformation` -> `PebBaseAddress` -> `ProcessParameters` -> `CurrentDirectory.DosPath`, with `ReadProcessMemory`. The process is opened with `PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ` only. Every length read from the target is checked (even, not zero, not above `MaximumLength`, at most 65,534 bytes) and the result must be an absolute drive or UNC path; anything else is `None`. If the foreground program cannot be read, the shell's directory is used (as on Linux).
* **Bitness.** A 32-bit process (x86 under WOW64) keeps its directory in a second, 32-bit PEB, found with `ProcessWow64Information`, read with the 32-bit layouts. Every other process uses the 64-bit layouts, the same on ARM64 and x64; that includes x64 programs emulated on ARM64, and an x64 NekoTerm build reading an ARM64 shell. Run on ARM64: native ARM64 shells and children, and an x86 `cmd.exe` from `SysWOW64`. Not run: an x64 (emulated) target, and an x64 NekoTerm reading anything.
* **Cost.** One look per shell is reused for 250 ms (the UI asks on every frame of a tab); `foreground` and `foreground_group` read the same look, so they never disagree. A failed look is not kept. If the console host of the shell cannot be told, only the shell counts as the foreground. If the chosen program ended before its directory was read, the shell is the foreground (pid and flag), not a dead pid.
* **Measured (Windows 11 ARM64, ConPTY from kernel32).** `cd` in cmd moves the reported directory; `ping -t` becomes the foreground with the shell's directory, and the shell is the foreground again after it is ended; Windows PowerShell started from cmd is the foreground and `[Environment]::CurrentDirectory` is read; a GUI program started by the shell (`wscript.exe`) is not the foreground; Git Bash (`bash.exe -c "cd ... && exec sleep"`) is an ordinary process with a Windows directory, so its `cd` is seen (MSYS calls `SetCurrentDirectory`).
* **PowerShell (measured).** In Windows PowerShell, `Set-Location` changes PowerShell's own location, not the process directory, so the directory read from the process stays where PowerShell started. To keep titles right, `foreground` returns `None` while the foreground program is `powershell.exe` or `pwsh.exe` (by image file name; `Foreground` cannot hold a pid without a directory, so the whole value is left out, while `foreground_group` still gives the pid). The app then does what it did before this feature: it shows the directory the shell reported (OSC 7) and new tabs start in the default directory. cmd and Git Bash change the process directory and are followed. Programs started from PowerShell inherit its process directory, which is also its start directory unless it was changed.
* **PowerShell snippet.** `assets/shell-integration/nekoterm.ps1` makes a PowerShell pane report its location (OSC 7) and prompt marks (OSC 133), so the title follows `Set-Location`; see `docs/features/shell-integration.md`. New tabs still start in the default directory. Following them would need `[Environment]::CurrentDirectory` kept in sync and `foreground` to read it for PowerShell; not done, because it changes relative-path behaviour of the user's .NET calls and `foreground` cannot tell whether the snippet is loaded.
* **Not covered.** An elevated target while NekoTerm is not elevated, another user's process, and a protected process: `OpenProcess` is refused, the answer is `None` for that program and the shell's directory is used (or the default directory when the shell cannot be read either). WSL: the foreground is `wsl.exe` (or `bash.exe`) and its directory is the Windows-side one, not the Linux path (use OSC 7 from the shell for that). A program that changes its directory without `SetCurrentDirectory` (PowerShell above) is not seen. A short-lived helper started by a prompt can be the foreground for a moment.

## Release workflow

**How releases are made now (2026-12-17).** The release machine is the only signer and publisher. A tag push `v<ver>` on Forgejo starts `.forgejo/workflows/release.yml`: one job, `build linux x64`, on the runners' own `ubuntu-latest` image (Ubuntu 22.04, not the Debian 13 CI container). On a tag it checks that the tag equals the crate version and that the commit is on `main`, then runs `scripts/linux/release-build.sh --arch x64` (build packages, the pinned toolchain, `cargo build --release --locked` with the shipped profile, a glibc floor of 2.35, `scripts/linux/package.sh --verify-tar`) and keeps `NekoTerm-<ver>-linux-x64.tar.gz` and its SHA-256 manifest as run artifacts (14 days). It signs and publishes nothing and reads no secret. A manual run (`workflow_dispatch`) builds a branch the same way without the tag checks. The release machine builds Windows and, with Docker, Linux arm64 from the same script, takes the x64 file from the run (`scripts\windows\add-linux-release-assets.ps1`), signs everything and publishes (see "Releasing from the Windows machine" below). There are no macOS packages. Nothing in this flow has been run on real Linux hardware.

**History: the GitHub workflow (removed 2026-12-17).** Until then `.github/workflows/release.yml` built on GitHub-hosted runners: first Windows, signed and published there; from 2026-12-09 only macOS and Linux on a tag push, signed and published by this machine. GitHub's macOS arm64 runner was repeatedly not available (the v0.2.1-rc.7 run was cancelled after waiting for one), so the owner moved Linux to Forgejo and dropped macOS. The workflow, `scripts/ci/check-release-ref.ps1`, `scripts/ci/hash-manifest.ps1` and `scripts/windows/add-unix-release-assets.ps1` were removed; they are in the git history. The paragraphs from "Where it runs" to "Runner availability and cost", and "Not covered" at the end of this section, describe that workflow and are kept as history. Signing format, verification, asset names, background pictures, the owner's tag rules and release candidates still apply; no CI job has ever held the release key since 2026-12-09.

**Where it runs.** Forgejo's runner reads workflows from the first of `.forgejo/workflows`, `.gitea/workflows` and `.github/workflows` that exists (`ListWorkflows` in the Forgejo source, `modules/actions/workflows.go`), so `.forgejo/workflows` makes it ignore `.github/workflows`. Each job also has `if: github.server_url == 'https://github.com'`. On GitHub the trigger is a pushed tag `v*` (the mirror pushes main and tags: `guard`, `build-macos`, `build-linux`) or a manual run (every build, then `dry-run`). One run per tag at a time (`concurrency` group `release-<ref>`, no cancelling).

**Jobs.**

1. `guard`: the tag and `Cargo.toml` agree (`scripts/ci/release-version.ps1`: `vX.Y.Z` or `vX.Y.Z-rc.N`, digits only, must equal the nekoterm crate's `[package]` version and `[workspace.package]` version when there is one); on a tag push, the tagged commit is reachable from `origin/main` (`git merge-base --is-ancestor`, `scripts/ci/check-release-ref.ps1`) and the tag still points at that commit.
2. `build` (matrix): `arm64` on `windows-11-arm` (GitHub's hosted Windows 11 ARM64 runner) and `x64` on `windows-latest`. x64 is built natively on its own runner and not cross-built on the ARM64 one with `release.ps1 -Arch all`, because that path has not been run. Steps: Visual Studio MSVC tools, clang-cl and `fxc.exe` are present (`scripts/ci/check-windows-build-tools.ps1`, which lists everything missing and fails; nothing is installed); the Rust toolchain of `rust-toolchain.toml` plus both Windows targets through rustup, and `rustc --version` must match; the ConPTY package; `scripts/windows/release.ps1 -Arch <arch> -ConptyDir <dir> -OutDir dist`; a SHA-256 manifest of the built files (`SHA256SUMS-<arch>.txt`, uploaded next to them). The smoke scripts are not run: they open windows, the setup and install smokes write to the user profile, and a hosted runner's desktop session has not been checked. The build jobs never see the signing key.
3. `publish` (removed 2026-12-09; it was for tag pushes only, needs `build`, `windows-latest`, `environment: release`, `contents: write`): checked the commit and tag again, downloads both builds and checks every file against the manifests (nothing that changed after the build is signed), signs, verifies, then creates the release as a draft (or resumes an existing draft), uploads the 12 files with `gh release upload --clobber`, checks that exactly those 12 are attached, and only then makes the release public (a candidate: as a pre-release, not latest; see "Release candidates"). The release targets the built commit (`--target <sha>`). A release that is already published makes the job fail.
4. `dry-run` (manual runs only): the same download and manifest check, then signs with a throwaway key generated in the run (`minisign -G -W`; deleted afterwards) and verifies with that key's public half. It has no environment, cannot read the secret, never uses the release key, and uploads nothing signed. The unsigned build artifacts of a manual run are kept for 1 day (7 days for a tag run). It does not test the real secret or `packaging/minisign.pub`; the first real tag does.

**Pins.**

| What | Version | Pin file | Checked by |
| --- | --- | --- | --- |
| ConPTY (`Microsoft.Windows.Console.ConPTY`) | 1.25.261109001, from nuget.org | `scripts/ci/conpty-nupkg.sha256` (SHA-256 `3d77f535...496f09`, the same value as in "conpty.dll and OpenConsole.exe") | `scripts/ci/fetch-conpty.ps1`, before it extracts |
| minisign | 0.12, `minisign-0.12-win64.zip` from `jedisct1/minisign` (SHA-256 `37b60034...39479`) | `scripts/ci/minisign.sha256` | `scripts/ci/fetch-minisign.ps1`, before it extracts |
| Rust | `rust-toolchain.toml` | the file | `rustc --version` compared in the job |
| GitHub actions | `checkout` v7.0.1, `upload-artifact` v7.0.2, `download-artifact` v8.0.2 | by commit, in `release.yml` (each commit was checked to be the commit its tag points at) | GitHub |

The Visual Studio, Windows SDK and clang-cl versions are those of the runner image and are only logged. The minisign zip holds a native ARM64 binary (`aarch64\minisign.exe`) and an x64 one; the script picks the one for the machine, so no emulation is needed. To change a pin see the header of its file.

**Runner availability and cost.** GitHub's runner documentation lists `windows-11-arm` among the standard hosted runners for public and for private repositories (2 CPUs, 8 GB RAM, 14 GB storage in the private table; source: docs.github.com, "GitHub-hosted runners reference"). Standard hosted runners are free and unlimited on public repositories; on private repositories they draw from the account's included minutes and are then billed per minute. The mirror is public, so this costs nothing.

**Signing.** `scripts/ci/sign-release-assets.ps1` takes the key from the secret `NEKOTERM_RELEASE_SIGNING_KEY` through an environment variable of that one step, writes it to `$RUNNER_TEMP\release-signing.key` (a new file, access limited to the current user with `icacls` before the content is written), checks its shape without printing it (a secret key file, unencrypted or encrypted with an empty password; the key id `EA8BA53E8E3CAB99` is checked on the signatures it makes), signs, and deletes the file in a `finally` block. A later step with `if: always()` deletes it again. minisign gets the empty password on its standard input (a newline) and is killed after 20 seconds, so a key whose password is not empty fails with a clear message instead of hanging.

Each asset gets `<asset>.minisig`, made with `minisign -S -s <key> -m <asset> -t "file:<asset name> version:<ver>"` (`<ver>` as above). minisign signs the BLAKE2b-512 hash of the file (algorithm `ED`, its default); a verifier must support that, as the `minisign-verify` crate does. `.sha256` files are not published: the signatures cover the files, and an unsigned hash next to a download adds nothing a client should trust.

**Verification.** `scripts/ci/verify-release-assets.ps1` fails unless `packaging/minisign.pub` holds a public key line with key id `EA8BA53E8E3CAB99`, the folder holds exactly the 12 expected files, every `.minisig` carries that key id and the exact trusted comment, and `minisign -V` accepts it.

**Asset names** (the same names `release.ps1` writes; `<ver>` is `X.Y.Z` or `X.Y.Z-rc.N`; release tag `v<ver>`, title `NekoTerm <ver>`):

| File | Trusted comment of its `.minisig` |
| --- | --- |
| `NekoTerm-<ver>-windows-arm64.zip` | `file:NekoTerm-<ver>-windows-arm64.zip version:<ver>` |
| `NekoTerm-Setup-<ver>-arm64.exe` | `file:NekoTerm-Setup-<ver>-arm64.exe version:<ver>` |
| `NekoTerm-portable-<ver>-arm64.exe` | `file:NekoTerm-portable-<ver>-arm64.exe version:<ver>` |
| `NekoTerm-<ver>-windows-x64.zip` | `file:NekoTerm-<ver>-windows-x64.zip version:<ver>` |
| `NekoTerm-Setup-<ver>-x64.exe` | `file:NekoTerm-Setup-<ver>-x64.exe version:<ver>` |
| `NekoTerm-portable-<ver>-x64.exe` | `file:NekoTerm-portable-<ver>-x64.exe version:<ver>` |

Each of the six has a sibling `<name>.minisig`, so a release has 12 files. The update client should match the asset by its exact name and check that the trusted comment equals `file:<name> version:<version>` as well as the signature. Releases also carry `NekoTerm-<ver>-linux-x64.tar.gz` and `NekoTerm-<ver>-linux-arm64.tar.gz` (trusted comment of the same form), and the releases from 0.2.0-rc.5 to 0.2.1-rc.6 carried `NekoTerm-<ver>-macos-<arm64|x64>.dmg` too; with the background pictures a release now has 52 files with Linux (48 without).

**Background pictures.** A release also carries optional pictures, `NekoTerm-<ver>-background-<id>.jpg`, one for each `assets/backgrounds/<id>.jpg` (5120 x 2880 JPEGs, made by `scripts/backgrounds/make.ps1`; the scripts list the folder, so adding a picture needs no script change; `assets/backgrounds/thumbs/` holds the 320x180 previews embedded in the app and is not published), each with a `.minisig` made like the others (trusted comment `file:NekoTerm-<ver>-background-<id>.jpg version:<ver>`). They are not in any installer: Settings > Background downloads one when the person clicks its chip, or all with Download all (`nekoterm_core::update::download_background`, signature checked first, 8 MB cap per picture). `release.ps1 -Sign` copies them into the upload folder under these names and signs and verifies them with `-Backgrounds`; `add-linux-release-assets.ps1`, `publish-github-release.ps1` and `publish-forgejo-release.ps1` require them in the folder and expect them, with signatures, in the exact file set unless given `-NoBackgrounds` (for re-publishing a release made without them; the ids come from `assets/backgrounds` of the checkout, so publish from a checkout of the release tag). The dry-run job adds them to `dist` the same way. Releases made before this one have no pictures, so the app's Download says so in a short sentence on those versions.

**What protects the key.** The mirror is public, so anyone can read the workflow. The workflow file that runs for a tag is the one in the tagged commit, which means the in-workflow checks (commit on main, tag unmoved) catch mistakes but cannot stop someone who is able to push a tag with an edited workflow. What does: the secret is available only to jobs that use the `release` environment, the environment accepts only tags `v*`, and only the owner can create tags `v*`. Without the ruleset in step 4 below, anyone with write access could push such a tag, so set it up before adding the secret.

**What only the owner can do.**

1. Create the key with an empty password (`minisign -G -p minisign.pub -s minisign.key`, Enter twice) or without one (`-G -W`); its key id must be `EA8BA53E8E3CAB99`. If the existing key has a password that is not empty, make a new key and change the key id in the scripts and docs.
2. (Obsolete since 2026-12-09: no job uses it; delete it if it exists.) Create the environment `release` (Settings, Environments). Under "Deployment branches and tags" choose selected branches and tags and add the tag rule `v*` only (no branch rule: the dry run does not use the environment). Optionally add yourself as a required reviewer.
3. (Obsolete since 2026-12-09: do not do this; delete the secret if it exists.) Store the contents of the secret key file as the secret `NEKOTERM_RELEASE_SIGNING_KEY` **in that environment** (not as a repository secret; delete any repository-level secret of that name).
4. Tag rulesets (Settings, Rules, Rulesets; both target tags, pattern `v*`, enforcement active; done 2026-11-28): "release tags" restricts update and deletion, with only repository admins on the bypass list (so the owner can still delete a bad tag by hand); "release tag creation" restricts creation, with deploy keys and repository admins on the bypass list, so the Forgejo push mirror (a deploy key) can deliver tags. They are two rulesets because a bypass list applies to every rule in its ruleset. The release workflow creates no tags (`gh release create --verify-tag`), so it needs no bypass.
5. Put the public key file's contents (the comment line and the key line) into `packaging/minisign.pub`, which is a placeholder; the workflow fails until then.
6. Enable GitHub Actions on `nekoguntai-castle/nekoterm`; no setting is needed for `windows-11-arm` on a public repository.
7. Make sure tags reach GitHub through the main-and-tags mirror, and that the tagged commit is on main.
8. Optionally run the dry run (Actions, release, Run workflow; the owner decided releases are driven from Forgejo, so the first release candidate serves as the first full run), then push a tag `vX.Y.Z` that equals the crate version (or `vX.Y.Z-rc.N` for a candidate, see below).

**Release candidates.** A tag `vX.Y.Z-rc.N` (`N` a positive integer, no leading zeros; no other pre-release form such as `-beta.1` or `-rc1`) releases a pre-release through the same workflow, with the same build, signing and verification. What differs:

* The version rule: the `version` of `crates/nekoterm` (and of `crates/nekoterm-setup`, and `[workspace.package]` when there is one) is `X.Y.Z` or `X.Y.Z-rc.N`, and the tag is `v` plus exactly that string (`scripts/ci/release-version.ps1`). The full version is in every asset name (`NekoTerm-0.1.0-rc.1-windows-arm64.zip`, `NekoTerm-Setup-0.1.0-rc.1-arm64.exe`, `NekoTerm-portable-0.1.0-rc.1-arm64.exe`, and the x64 ones) and in the trusted comment (`file:<asset> version:0.1.0-rc.1`). `release-version.ps1` also writes `prerelease=true` to the step output.
* The publish step creates the draft with `--prerelease`, uploads the same 12 files, and publishes with `gh release edit <tag> --draft=false --prerelease --latest=false`. A candidate is therefore never "latest". A final release is created as before and published with `gh release edit <tag> --draft=false --prerelease=false --latest`, so a resumed draft that an earlier run marked as a pre-release cannot go public as one.
* Windows VERSIONINFO: the numeric `FILEVERSION`/`PRODUCTVERSION` of `X.Y.Z-rc.N` is `X.Y.Z.0` (the fourth field cannot hold `N`: `X.Y.Z.N` would sort a candidate after the final release); the FileVersion and ProductVersion strings carry the full `X.Y.Z-rc.N`.
* The update client never offers a release candidate on the stable channel (see `docs/features/updates.md`, "Update channels"): a stable install keeps its version. A candidate install uses the release-candidate channel by default and is offered the next candidate or final release from the release list.

How to cut one. The owner's working rule is that candidates may be cut freely and the final tag needs the owner. **Nothing enforces that difference**: the tag rulesets (step 4 above) match `v*`, which covers `v0.1.0-rc.1` and `v0.1.0` alike, and neither the workflow nor the scripts tell a person who pushed an rc from one who pushed the final. Whoever may create `v*` tags can create both; keep the rule by agreement, or add a second ruleset pattern (for example `v*-rc.*` for the people who may cut candidates and `v*` for the owner only) if it should be enforced. Releases are made by pushing a tag on Forgejo, which the mirror copies to GitHub, where `release.yml` builds, signs and publishes:

1. In a pull request, set the version to the candidate (`0.1.0-rc.1`) in `crates/nekoterm/Cargo.toml` and `crates/nekoterm-setup/Cargo.toml` (`release-version.ps1` requires the two to agree; keep `nekoterm-core` and `nekoterm-store` in step too), update `Cargo.lock` by building once, merge it to `main`. The tagged commit must be on `main`.
2. `git tag v0.1.0-rc.1 <that commit>` and `git push origin v0.1.0-rc.1` on Forgejo. That starts the Forgejo `release` run (Linux x64), and the mirror copies the tag to GitHub. Do not push a tag by hand to GitHub. Then follow "Releasing from the Windows machine" below.
3. For the next candidate, bump to `0.1.0-rc.2` and tag `v0.1.0-rc.2`. For the final release, set the version to `0.1.0` and have the owner push `v0.1.0`.
4. After publishing, check the release page: marked "Pre-release", not "Latest", 20 files (12 before 2026-12-09); download the files you will test and run `scripts/ci/verify-release-assets.ps1 -Dir <folder> -Version 0.1.0-rc.1 -Minisign <minisign.exe>` (it checks the key id, the trusted comment and the signature with `packaging/minisign.pub`); check `NekoTerm-portable-0.1.0-rc.1-<arch>.exe --version` prints `nekoterm 0.1.0-rc.1` and that the Setup exe's Properties, Details show `0.1.0-rc.1` as the product version. `https://api.github.com/repos/nekoguntai-castle/nekoterm/releases/latest` must still answer with the previous final release (or 404 when there is none yet).
5. A candidate that went wrong is deleted like any release (see below); its version number is not reused.

**If a release goes wrong.**

* The run fails or is cancelled after the draft was created: nothing is public. Fix the cause and re-run the workflow (Actions, the failed run, Re-run all jobs): an existing draft for the tag is reused and its files are replaced. Or delete the draft (Releases, or `gh release delete vX.Y.Z`) and re-run. The tag stays.
* The tag points at the wrong commit and nothing was published: delete the draft and the tag (`gh release delete vX.Y.Z --cleanup-tag`, or delete the tag by hand, which the "release tags" ruleset allows only repository admins), fix, and tag again.
* A release was published with a bad file: do not replace files in place, because clients may already have them. Delete the release and the tag, bump the version in `Cargo.toml`, and release the next version. If the signing key itself is compromised: delete the secret, create a new key, change the key id (scripts, docs, the update client's embedded public key) and ship a release signed by the old key that carries the new one.
* A second push of the same tag while a run is active waits (the concurrency group is per tag).

**Not covered.** The workflow has not run on GitHub. Whether the runner images carry the ARM64 and x64 MSVC components and clang-cl is only known from the image documentation for the tool versions; the check step will tell. There is no cargo cache, so a release build is slow. The smoke scripts are not run in CI. The binaries are not Authenticode-signed, so SmartScreen still warns; the minisign signatures are for the update client.

## Releasing from the Windows machine

Every release is built, signed and published from this machine: Windows (both arches) and Linux arm64 are built here, Linux x64 comes from the Forgejo release run, and this machine signs everything with the one release key and publishes to GitHub and Forgejo. There are no macOS packages (owner's decision, 2026-12-17).

**One-time key setup** (the owner runs it; it only reads the key file, never changes or deletes it):

```
pwsh scripts\windows\store-release-key.ps1 -KeyFile <path of the minisign secret key file>
```

It checks the file's shape (two lines, 158-byte key, algorithm `Ed`), proves that an empty password unlocks it by signing a temporary file and verifying that signature against `packaging/minisign.pub` (key id `EA8BA53E8E3CAB99`), then writes the file's bytes encrypted with Windows DPAPI (current user, entropy `nekoterm-release-signing-v1`) to `%LOCALAPPDATA%\NekoTerm-release\signing-key.dpapi`. The folder has inheritance removed and grants only the current user. It prints the key id and the path, never the key. `-Force` replaces a stored key: the old blob is kept as `signing-key.dpapi.bak` until the new one reads back correctly and is put back if it does not. Only a folder the script creates gets the restricted ACL; an existing folder is used as it is when it is empty or already a store, and any other non-empty folder is refused.

**What is protected, and how.** The blob can only be decrypted by the same Windows user on the same machine; another user, another machine or a copy of the file cannot. Any program running as that user can ask DPAPI the same question, so this is not protection from malware running as the owner. At signing time the key is written to a new temporary file whose ACL is set to the current user before the content goes in, used by minisign, and deleted in a `finally` block (a killed process can leave it in the temp folder, named `nekoterm-signing-<guid>.key`; delete it). The decrypted byte arrays are zeroed after use; PowerShell strings cannot be, so the plain key text can stay in the process memory until it exits. Nothing is written to the repository or the logs.

**Build, sign and verify** (candidates only; a final `X.Y.Z` is refused unless `-AllowFinal` is added, which needs the owner's go):

```
pwsh scripts\windows\release.ps1 -Arch all -ConptyDir <conpty> -Smoke -Sign
```

`-Sign` runs after every architecture has been built, checked and smoke-tested; if any failed nothing is signed and the run fails. It copies the six assets (no `.sha256` files) to `dist\upload-<version>`, signs them with `scripts\ci\sign-release-assets.ps1 -KeyFromStore`, and verifies them with `scripts\ci\verify-release-assets.ps1` against `packaging/minisign.pub`. It needs `minisign.exe` (`-Minisign`, `NEKOTERM_MINISIGN` or `PATH`; `scripts\ci\fetch-minisign.ps1` gets the pinned one). The key check happens before the build starts.

The built files are tied to the tagged commit. Before the build, and again before signing, `-Sign` requires a clean working tree (untracked files under the output folders are ignored; `dist\` is not git-ignored) and `HEAD` equal to `git rev-parse v<version>^{commit}`; otherwise it exits 2 before any build. After signing it writes that commit to `<upload folder>.commit.txt`, next to the folder and not inside it (the verify script rejects extra files). `publish-github-release.ps1` refuses a folder without that record, or whose record differs from the tag's commit. The final-version guard (`-AllowFinal`) is in `release.ps1` and in `publish-github-release.ps1`; `scripts\ci\sign-release-assets.ps1` itself has no such guard and signs any `X.Y.Z` or `X.Y.Z-rc.N` it is given. `sign-release-assets.ps1` only writes its key file to a path that does not exist (a `-KeyFile` that exists is refused, never truncated or deleted) and deletes only a file it created.

**Add the Linux files** (from 2026-12-17; the tag push on Forgejo started `.forgejo/workflows/release.yml`, which builds Linux x64; Linux arm64 is built here):

```
pwsh scripts\windows\add-linux-release-assets.ps1 -Dir dist\upload-0.1.0-rc.1 -Version 0.1.0-rc.1
```

It checks the folder (the signed Windows files, the commit record) as the publish script does. For arm64 it exports the tag's commit with `git -c core.autocrlf=false archive` (line endings as stored, so the shell scripts stay LF) and runs `scripts/linux/release-build.sh --arch arm64` on it in an `ubuntu:22.04` container pinned by digest (`-DockerImage`), with Docker Desktop, which on this machine runs `linux/arm64` natively. The container is named, removed even when the script is stopped, and sees only a folder of its own with that export and its output (the sources are touched after extraction, so cargo never takes cached objects of another commit as current); three Docker volumes (`nekoterm-linux-release-cargo`, `-rustup`, `-target`; `-CacheVolume` names them) keep the toolchain, crate downloads and build folder between releases. For x64 it finds the Forgejo `release.yml` run for the tag (event push, commit = the tag's commit; the Forgejo address comes from the git remote as for the publish scripts, the token from `FORGEJO_TOKEN`), waits up to `-WaitMinutes` (120) for it to finish, requires its `build linux x64` job to have succeeded, and downloads the `dist-linux-x64` and `manifest-linux-x64` artifacts, taking only the one expected file from each zip (any other entry stops it). Each file is checked against its SHA-256 manifest, then its contents are read here (every entry under `nekoterm-<ver>-linux-<arch>/`, regular files and folders only, the binary a 64-bit ELF for the arch without the update test hooks, `install-manifest.txt` naming the version and arch), hashed again just before it is copied into the folder, and signed with the stored key, and the whole folder is verified. If anything fails after the copy, the added files are removed again. It changes nothing on Forgejo. The Forgejo run keeps its artifacts 14 days; after that, re-run it. A tag made before the Forgejo workflow existed (v0.2.1 and older) has no such run, so the script cannot add Linux files to those releases. `-LocalArches` chooses which arches are built here (default `arm64`); `-LinuxArches` which are added (default `x64,arm64`).

The Forgejo run for a tag takes about 25 minutes (fat LTO, no cache); the local arm64 build takes longer the first time, while the volumes fill. Both builds use Ubuntu 22.04 and `release-build.sh` refuses a binary that needs glibc newer than 2.35, so the files run on Ubuntu 22.04, Debian 12 and newer. Neither file has been run on real Linux hardware; CI runs the app on Debian 13 under Xvfb.

**Publish to the GitHub mirror** (tag `v<version>` must already be on GitHub, copied by the Forgejo mirror, at the commit you built):

```
pwsh scripts\windows\publish-github-release.ps1 -Dir dist\upload-0.1.0-rc.1 -Version 0.1.0-rc.1 -LinuxArches x64,arm64 -DryRun
pwsh scripts\windows\publish-github-release.ps1 -Dir dist\upload-0.1.0-rc.1 -Version 0.1.0-rc.1 -LinuxArches x64,arm64
```

`-LinuxArches` (also on `publish-forgejo-release.ps1`, and passed on by `-Forgejo`) names the Linux files the folder holds. The GitHub script refuses to run without it unless `-WindowsOnly` is given, because a published release cannot get files added later by this script. `-MacOsArches` is still accepted, only to publish again a release made when there were macOS builds (0.2.0-rc.5 to 0.2.1-rc.6). `publish-forgejo-release.ps1 -FromGitHub` without them takes the macOS and Linux files the GitHub release has and checks their signatures too. Comma lists (`arm64,x64`) work with `pwsh -File`, for `-Arches` too. The release notes then list all files and say the Linux builds have not been tested on real hardware.

The token is read from the User environment variable `GITHUB_TOKEN` (needs `contents: write` on the repository) and is never printed. The script verifies the folder, checks that the tag exists locally and on GitHub at the same commit (`git rev-parse v<version>^{commit}`), and that no release for the tag exists (published or draft; the list of the first 100 releases and a lookup of the tag by name are both checked). It also compares the commit record described above with the tag's commit. A final release is created with `make_latest=legacy`. Then it creates a draft (pre-release, not latest, for `-rc.N`), uploads all files (20 with macOS and Linux), downloads them back, compares them with the local files, verifies every signature again, and only then publishes. A failure leaves the draft unpublished. A final version needs `-AllowFinal`. `-DryRun` makes no network call. The release notes text is `Get-ReleaseNotesText` in `scripts\windows\publish-lib.ps1`.

**Mirror the release to Forgejo** (optional, after the GitHub release is published; GitHub stays the release the updater reads). Push the tag `v<version>` to Forgejo first, set the environment variable `FORGEJO_TOKEN` (process or User; a token that may write releases), then:

```
pwsh scripts\windows\publish-forgejo-release.ps1 -UploadDir dist\upload-0.1.0-rc.1 -Version 0.1.0-rc.1 -LinuxArches x64,arm64 -DryRun
pwsh scripts\windows\publish-forgejo-release.ps1 -UploadDir dist\upload-0.1.0-rc.1 -Version 0.1.0-rc.1 -LinuxArches x64,arm64
pwsh scripts\windows\publish-github-release.ps1 -Dir dist\upload-0.1.0-rc.1 -Version 0.1.0-rc.1 -LinuxArches x64,arm64 -Forgejo
```

The third form publishes to GitHub as before and then runs the mirror step; without `-Forgejo` the GitHub script is unchanged. With `-Forgejo` it first checks, before GitHub is touched and also in `-DryRun` (one read-only request to Forgejo), that `FORGEJO_TOKEN` is set and that the tag is on Forgejo at the expected commit. If the mirror step fails after that, the GitHub release stays published, the script says so and exits 1. `-Remote`, `-ForgejoHost` and the GitHub repository are passed on to the mirror step. The Forgejo address and repository come from `git remote get-url origin` (`-Remote` picks another remote; credentials in the URL are dropped; the host must be a plain DNS name, IPv4 address or IPv6 literal, GitHub's own hosts are refused, and an ssh remote maps to https on the same host name, without the ssh port; no host name is written in the repository). To pin the host, set `FORGEJO_URL` (or pass `-ForgejoHost`) to the host or its https URL: the remote must then use exactly that host. The token is sent only as an `Authorization` header to requests whose host is the Forgejo host (the GitHub token only to `api.github.com`), never printed or put in a URL; downloads follow redirects by hand (at most 5, https only) and send no token to the target of a redirect to another host. Text from an error is scrubbed of the token, and text from a server is printed without control or ANSI characters. Downloads use the path of the address Forgejo gives, on the remote's own base (so a different server `ROOT_URL` does not matter), and fall back to the asset endpoint on a 404. The release list is read page by page (50 a page) and the tag is looked up by name too. The script runs the same local checks as the GitHub one (final-version guard `-AllowFinal`, signatures, commit record), requires the tag on Forgejo at the commit of the record, refuses when a Forgejo release for the tag exists (published or draft), then creates a draft with the same name and notes (`prerelease=true` for `-rc.N`), uploads every file, downloads each back, compares its SHA-256 with the local file, and only then publishes. Any failure leaves the draft, publishes nothing and exits 1. `-ReplaceMissingAssets` accepts an existing release and uploads only the assets it lacks; an existing asset is never overwritten, and one whose content differs from the local file stops the run. `-FromGitHub` (no `-UploadDir`) copies a release GitHub already has, for backfilling: it downloads that release's assets to a temporary folder, compares them with GitHub's SHA-256 digest when the API gives one (otherwise mirrors them as they are), verifies the signatures of the expected release files with `verify-release-assets.ps1` (an extra asset is mirrored without that check), and uses its name and notes (`-Notes` is refused with it). The tag must exist on Forgejo and point at the same commit as the tag on GitHub (an annotated tag is followed to its commit); the commit record is not checked. `-DryRun` makes no network call.
**Tests.** `pwsh scripts\windows\test-local-signing.ps1` uses throwaway keys and a temporary key store: the store, sign and verify round trip (encrypted key with an empty password, unencrypted key, the CI environment-variable path), a key with a real password failing fast, a hanging minisign being killed, a wrong key id refused, and the publish guards (no network). The same file tests the Forgejo mirror with mocked HTTP only (the script takes an injectable HTTP function, `-HttpInvoker`): final version refused, existing release refused, `-ReplaceMissingAssets` uploads only what is missing and refuses a differing asset, a checksum mismatch after the upload leaves the draft, the prerelease flag, the token never in output (also when a server error echoes it), remote URLs with credentials, `-FromGitHub` with and without digests, and `publish-github-release.ps1 -Forgejo -DryRun`. `add-linux-release-assets.ps1` is tested with a mocked Forgejo API, real zips and a fake local build: x64 is fetched, arm64 "built", both checked and signed, and the folder verifies as one release; a second run, a manifest mismatch, a failed build job, an extra zip entry, an expired artifact, a run for another commit, a local build that does not match its manifest, writes other files or fails are refused; a signing failure removes the added files. The Docker build itself and the Forgejo job are checked by running them (see the pull request that added them), not by this test. **Not covered:** a real Forgejo or GitHub server (the multipart upload field name and the download of a draft release's assets with the token have not been run against one).
