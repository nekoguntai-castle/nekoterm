# nekoterm-setup

The per-user Windows installer and uninstaller, one small exe. Windows only: on other systems `main` prints
"Windows only" and exits 1 (so the workspace still builds, lints and tests on Linux).

The payload is not compiled in. `scripts/windows/build-setup.ps1` builds this crate (static CRT, so no VC
redistributable is needed), then appends the package zip from `scripts/windows/package.ps1` and a 56-byte
trailer (`payload.rs`) to a copy of the exe: `[stub][zip][magic 16][zip length u64 LE][SHA-256 of the zip 32]`.
At run time the exe reads its own file, checks the SHA-256 and unzips from memory; nothing is written before
that check passes. The installed `uninstall.exe` is the stub alone (no payload).

- `payload.rs`: trailer, SHA-256, zip reader, safe names (portable; unit-tested on Linux).
- `cli.rs`: command line (portable; unit-tested).
- `data_dir_rule`: the data folder `/purge` removes. Not a copy: `main.rs` includes the store's own
  `nekoterm-store/src/data_dir_rule.rs` by path (standard library only), called with `dirs::data_dir()`
  as the store calls it, so both name one folder (`NEKOTERM_DATA_DIR`, else `%APPDATA%\nekoterm`).
- `install.rs`, `sys.rs`: install, upgrade, uninstall; registry, shortcuts, process check, dialogs (`cfg(windows)`).

Flags: `/S` silent, `/uninstall`, `/dir=<path>`, `/desktop` (desktop shortcut, off by default), `/purge`
(uninstall only: also delete the NekoTerm database and exports). Exit codes: 0 ok, 1 failed, 2 bad
command line, 3 NekoTerm is running from the install folder. Errors go to `%TEMP%\NekoTerm-Setup.log`.

Update flow (the app's "install update" click): `NekoTerm-Setup-<ver>-<arch>.exe /S /waitpid=<pid> /relaunch`.
`/waitpid=<pid>` (digits only, positive; the setup's own pid is refused) waits up to 60 s for that process to
exit, then runs the normal checks; a pid that is not running carries on at once, and the running-process check
keeps polling for 5 s more (OpenConsole.exe children exit a moment later). Only a nekoterm.exe is waited for;
a pid that belongs to another program counts as not running. `/relaunch` starts the
installed `nekoterm.exe` after a successful install or upgrade: same user, not elevated (skipped if Setup is
itself elevated, also with UAC off), no arguments, no inherited handles; a failed start is only logged. If the
install fails (exit 1 or 3) after the app has exited, the existing installed nekoterm.exe is started again. Neither goes with
`/uninstall`. Hidden test hook: `/waittimeout=<ms>` (1 to 600000, with `/waitpid`) replaces the 60 s.

Exit codes: 0 done (also "cancelled"), 1 failed, 2 bad command line, 3 NekoTerm still running from the
install folder, 4 timed out waiting for `/waitpid`.

NekoTerm running from the install folder (`running.rs` decides, `install.rs` and `sys.rs` act): interactive install or
uninstall asks "NekoTerm is still running" with "Close NekoTerm and continue" or "Cancel" (a task dialog from
Comctl32 v6, which `setup.manifest` asks for; a plain Yes/No box if it is not available). Close sends WM_CLOSE to
the top-level windows of the install's nekoterm.exe (never its OpenConsole.exe helpers, which hold the user's shells, nor a
process whose path cannot be read), the same request as the window's close button, so the app asks its own questions, and
waits up to 15 s; if the app is still there the user is asked again ("Try again" or "Cancel"), and Try again only looks
again: it does not post a second close, which would cancel a question open in the app.
Setup never ends the process. With `/S` it exits 3 with a plain message; process ids are only in the log.
A locked file is retried for about 6 s when the uninstall deletes it (`remove_file_retry_for`).
