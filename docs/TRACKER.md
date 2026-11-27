# NekoTerm task tracker

Where the project stands, what is being worked on and by whom, and what comes next. The repository is the source of truth: if two sessions did the same work, it is resolved here.

Last full update: 2026-11-27, by the Linux coordinating session.

## How to use this file

- Read it before starting work. Take the next unclaimed item in **Build order**, or an item from **Follow-ups**.
- **Claim before you start**: put your session and branch in the row, in a small PR of its own or in the first commit of your branch. An item with a branch name is taken.
- Update the row when the state changes (in progress → in review → merged) in the same PR that changes the state.
- States: `not started`, `in progress` (being built), `verifying` (built; the coordinator is rerunning checks), `in review` (independent review or fix round), `merged`.
- A feature is `merged` only after the gates in `CLAUDE.md`: checks rerun by someone other than the author, an independent review including implicit-state bugs, fixes with regression tests, green CI.
- Sessions: **Linux** = the coordinating session on the Linux x86_64 machine (builds features); **Windows** = the session on the Windows 11 ARM64 machine (on-device verification and Windows-only code; its detailed state is in `docs/windows-arm64.md`).

## Done (on `main`)

| Feature | Notes |
|---|---|
| Local terminal | PTY backends for Unix and Windows (ConPTY), alacritty_terminal grid, gpui rendering |
| SSH | password, public key, agent, keyboard-interactive; host keys and `known_hosts`; jump hosts; SOCKS5/HTTP proxies and ProxyCommand; local, remote and dynamic forwards; `ssh_config` for quick connect |
| Storage | SQLite store; bookmarks and groups; settings; themes; history; encrypted vault (Argon2id, XChaCha20-Poly1305) or OS keychain |
| App shell | sidebar, connection editor, quick connect, settings, themes with preview, key bindings, saved passwords (lock, auto-lock, reveal), import and export; `ssh_config` per-host blocks for bookmarks; Quit (Ctrl+Shift+Q); one instance per profile; each saved secret carries a keyed digest of its destination and value |
| Telnet, serial, session logging | tabs for both kinds (quick connect, editor, one stream view on the session interface `stream/`): telnet login automation that answers only a prompt it has seen and never sends a password unhidden unless allowed, local echo; serial bar (baud, DTR/RTS, BREAK), replug notices. Session logs: one new file per session, rotation, input hidden at password prompts (by terminal state or prompt wording), REC badge. Session events are keyed by pane id (`ui/panes.rs`); NekoTerm's own notices never enter the terminal grid. `scripts/e2e-telnet.sh`, `e2e-serial.sh`, `e2e-logging.sh` |
| Split panes, first version (tiled only) | Tiled tree per tab, split / split with the same bookmark / close / focus / resize / zoom actions, layout renderer with draggable dividers (one splitter for the sidebar and the layout), `Place::Pane`, `scripts/e2e-panes.sh` (PR 33). What is left of split panes is in the build order below |
| Windows groundwork | compiles for `aarch64-pc-windows-msvc` and `x86_64-pc-windows-msvc`; on-device verification in progress by the Windows session |
| Actions with arguments | typed arguments with a stable text form for stored keybindings and the later toolbar; stored chords obey the recorder rules; a binding that opens a bookmark asks once on this machine before its first run, showing everything that will run (jump hosts included) and bound to a keyed fingerprint of the resolved connection; a changed bookmark asks again, also on reconnect; import preview lists keybinding changes; `scripts/e2e-bindings.sh` |
| X11 forwarding engine | engine only (`nekoterm-core`, `ssh/x11/`): the remote side gets a fake cookie, each connection must present it before the local X server is contacted; untrusted mode by default, never falls back to trusted; a shell never fails because of X11. Forced off in the app (whatever `ssh_config` says) until there is a screen for it |
| In-band file transfer engine | engine only (`nekoterm-core`, feature `inband`): ZMODEM, XMODEM, YMODEM, trzsz, tested against lrzsz and trzsz in a container over a PTY and over SSH. A signature in the output only raises an offer; received files go to a temporary file only NekoTerm creates and never replace anything unless overwrite was chosen; no resume on receive; hidden names and directories refused by default. No UI yet |
| SFTP engine (`nekoterm-core`, no UI yet) | Simplified for version 1 (owner decision 2026-11-26: always a temporary file then publish; no writing over the destination in place; no resuming into files NekoTerm did not create; links never replace; no overwrite on servers without a safe rename). 0 failures in 12,000 randomised runs; eight reviews (the eighth: a remote file is ours only by recorded name, regular file and size bound, and a file found not to be what we wrote is disowned; the seventh: a file swapped in at the remote temporary name is never removed or published, resume refuses an extended file, a local file needs a recorded identity to be ours); the findings of the sixth (resume past a hole after a failed or lost pipelined write, a displaced user file deleted by a later start, probe files not listed, extra requests and no look at the temporary name before a remote publish) are fixed, with regression tests and mutations. Also carries the ProxyCommand fixes Merged as PR 34 after eight review rounds; the last fix (one ownership rule for remote temporary files) was not reviewed again (owner decision 2026-11-27). |
| Batch input (broadcast typing) | Typing in the active pane also goes to the other panes of the tab it was started in, or of every tab: toggle and stop actions (palette, no default chord; a start action bound from a file asks first), a bar with Stop, broadcast borders, one question for a paste with a line break, `ui/broadcast.rs`, `scripts/e2e-batch.sh`. Rules: the set is taken once (new panes and tabs never join); scope tab ends when another tab is shown; a member that stops being at its terminal leaves for good; a secret (no-echo input) goes only to receivers that are also hidden, the others leave; every automatic end says why in a toast. Remaining for batch input: see Build order Merged as PR 37. |
| Deep links and command-line launch | `ssh://` and `telnet://` links, `--bookmark`, `--connect`, `--help`, `--version`; strict pure parsers (`deep_link.rs`, `cli.rs`); a link always asks first (default Cancel) and then takes the ordinary quick-connect path, with an exactly matching bookmark offered as a second choice; typed, bounded hand-over request (`single_instance`) and a bounded queue (`root/external.rs`); Linux `.desktop` file in `assets/`; Windows and macOS registration written down in `docs/deep-links.md` (no code); `scripts/e2e-deep-links.sh`. Not in this version: `sftp://`, `rdp://`, `vnc://`, a local shell in a directory, running a command, `--profile` (profiles are data folders), `--new-window` (one window), the macOS open-URL event Reviewed once; the six findings that mattered were fixed (the question shows exactly what is dialled; quiet period before a link question can be accepted). |
| CI | format check (rustfmt defaults, a gate), lint, tests, selftest, container tests for SSH and telnet; `cross-windows` job (Windows ARM64 and x64 compile and clippy from Linux) runs on every pull request and push; its Microsoft SDK sysroot is verified against a recorded checksum |

Rules the code enforces, each written at the top of the file named:
- Focus: one derived keyboard owner, one function moves focus (`crates/nekoterm/src/ui/focus.rs`).
- Lock: nothing decrypted outlives the lock it was decrypted under (`crates/nekoterm-store/src/lease.rs`).
- Binding: a saved secret is used only for the destination it was saved for (`crates/nekoterm-store/src/binding.rs`).

## In flight

| Item | Session | Branch | State | Notes |
|---|---|---|---|---|
| Windows unblockers in shared crates | Linux | `fix/windows-unblock` | in progress | First tab created after settings load; memory and CPU statistics on Windows; plain flood file path in the selftest. The vault access list (`restrict_dir`, `restrict_file`) is left to the Windows session |
| UI design proposal (`docs/ui-design.md`) | Windows | `docs/ui-design` | merged | Layout, settings, toolbar, transparency; owner decisions D1-D9 decided 2026-11-26; ordered work list in section 7. Pane ids and actions with arguments are the Linux session's (fix round, `feat/action-arguments`). Item 3 (Mica / acrylic / 4K image measurements) done and item 4 (visual mocks, `docs/ui-mocks/`) drafted by the Windows session. Item 12 backend done (`nekoterm_core::platform::backdrop`, `windows/backdrop-backend`); app setting done by the Windows session (`windows/backdrop-setting`, "Window backdrop": None / Mica / Mica Alt / Acrylic, default None; stored under the generic `ui.window_backdrop` key, no store change) |
| Settings registry skeleton (`docs/ui-design.md` section 7, item 5) | Windows | `feat/settings-registry` | merged | `nekoterm_store::settings_registry`: static `SettingInfo` table (key, stored row and field, kind with limits or choices, default, scopes, portable, secret-adjacent, page, title, description) for the 18 `AppSettings` rows (`session_log` is one row of 7 field entries) and the 5 generic `ui.*` keys (29 entries). Data and accessors only; no UI change, `AppSettings` stays the storage. Tests fail on a new setting without an entry, a default that differs, or a new enum variant. How to add a setting: `docs/ui-design.md`, "Settings registry". Items 8 and 10 are not claimed |
| Windows on-device verification | Windows | `windows/*` | in progress | Results and measured numbers in `docs/windows-arm64.md` ("Verified on Windows 11 ARM64"). Done (in the root commit; PR numbers from the old history no longer apply): agent error text, `known_hosts` DACL, error escaping, path separators, exit-status text, `known_hosts` line endings / held-open replace / hidden lock file, release smoke test (`scripts/windows/smoke.ps1`), ConPTY pair architecture check, per-user packaging without admin (`scripts/windows/package.ps1`, `packaging/windows/`), long-path hint in spawn errors, UI measurements and mocks, vault owner-only DACL (`nekoterm-store` `restrict_dir`/`restrict_file`), x64 build packaged and smoke-tested under emulation. `--selftest` runs on Windows (numbers in the doc). Next: the keystroke-to-frame and first-frame gaps against Linux. Not done: GUI-level checks, long paths with the policy on (admin; not approved) |
| Settings redesign (item 8), first slice: search, changed marker, reset, revert | Windows | `feat/settings-search-reset` | in progress | Search field at the top of Settings (title, description, keywords from the registry; results across all pages; opening a result shows its page, scrolls to the row and highlights it), a dot and "Reset to default" on a row whose value differs from its default (typed rows and `ui.*` extras), and "Revert changes made since Settings opened". Logic and unit tests in `nekoterm_store::settings_registry` (`search`, `is_changed`, `reset`, `changed_between`, `restore`); UI in `crates/nekoterm/src/settings_ui/search.rs`. The Settings dialog is 40 px taller at the top, so click positions in `scripts/e2e-paths.sh`, `e2e-bindings.sh`, `e2e-logging.sh` moved by 40 px and `e2e-focus.sh` needs a second Escape; none of these scripts could be run on Windows. Not in this slice: page restructuring, JSON view, preview terminal, scopes and profiles, command-palette entries. Touches the Linux area (`nekoterm-store` registry, `settings_ui`), not `root.rs` |
| Windows setup exe (installer with uninstall) | Windows | `windows/setup-installer` | verifying | `crates/nekoterm-setup` + `scripts/windows/build-setup.ps1`, `setup-smoke.ps1`, `release.ps1` makes `NekoTerm-Setup-<version>-<arch>.exe` + `.sha256` per arch. Per user, no admin, Settings > Apps entry, upgrade in place, refuses while running, `/S` `/uninstall` `/dir` `/purge`. setup-smoke passed on arm64 and on x64 under emulation. Not done: signing, progress bar, interactive dialogs not clicked through. Details: `docs/windows-arm64.md`, "Setup exe". The portable exe is a different branch (`windows/portable-exe`); `release.ps1` has a marked spot for it |
| Licence, code signing, release publishing, third-party notices in the package | — | — | deferred | Owner, 2026-11-26: the repo and Forgejo are private, so not needed yet. Revisit before any public release. `scripts/windows/package.ps1` warns that no LICENSE file exists |

Files the Linux session's in-flight work is editing (avoid, or keep changes to a single small call site): `crates/nekoterm-core/src/ssh/transport.rs`, `connection.rs`, `handler.rs`, `ssh/sftp/`, `platform/unix.rs`; most of `crates/nekoterm/src/` and `crates/nekoterm-store/src/`.

## Build order (not started)

The owner set this order on 2026-11-26. Take items top to bottom; items in one group can run in parallel where they do not touch the same files.

1. **Terminal and file-transfer UI**
   - SFTP file browser and transfer panel (the engine is merged)
   - Split panes: the tiled version is in flight on `feat/split-panes` (see In flight). Remaining, in this order: floating layer and cascade; drag to rearrange panes, drop zones (left, right, top, bottom, swap) and dropping on the tab strip; arrange commands (even columns, even rows, grid, main plus stack, tile); snap (halves, quarters, thirds, keyboard snap); tear-off into a new window; saved layouts and session restore; dimming of unfocused panes (a setting with a floor)
   - Quick commands / snippets (to be designed: the earlier storage for them was removed on purpose)
   - Batch input: broadcast typing is in flight on `feat/batch-input` (see In flight). Remaining: a picked subset of panes and per-pane opt-out toggles (the pane header menu of `docs/ui-design.md`); broadcast across windows; sending a saved command to several panes (waits for quick commands); new panes joining a running broadcast by choice
   - Shell integration (working directory, command marks); with the working directory known, the window title becomes "NekoTerm — <working directory of the active tab>"
   - In-band transfer UI (the engine is merged; the README section "What the UI must choose" lists the decisions)
2. **Around the app**
   - Sync (needs an owner decision: what it syncs to)
   - Deep links (`ssh://`, `telnet://`) and command-line launch: in flight on `feat/deep-links-cli` (see In flight). Remaining: `sftp://`, `rdp://`/`vnc://`, a local shell in a directory from the command line, running a command, Windows and macOS registration and the macOS open-URL event (`docs/deep-links.md`)
     Remaining from the review of `feat/deep-links-cli`, left for after the merge (one line each; the review's numbering, the wording of each is in that review):
     - The bookmark offered by a link question is matched when the question is shown; a bookmark edited before the answer opens with its new host (re-check at click time, or show its host in the button).
     - After "Use bookmark", the next link question and the bookmark's unlock dialog can arrive in either order (nothing leaks; keystrokes can be lost).
     - A link handed over while the app is shutting down is lost without a message.
     - The link question shows a host or port change from ssh_config, not an added `User`, `ProxyJump` or `ProxyCommand`.
   - Translations
   - Auto-update (needs an owner decision: where releases are published)
3. **X11 forwarding UI** (the engine is merged and off in the app): per-tab indicator with trusted/restricted, where the setting came from, a confirmation before the first trusted use per host, window count, rate-limited refusals; then stop forcing it off
4. **macOS**
5. **Remote desktop**: RDP, VNC, SPICE (owner: last but one; decide after using the rest)
6. **AI assistant, MCP server, widgets** (owner: very last; needs decisions on provider and key handling)

Web and mobile are a separate future project.

## Follow-ups (small, unclaimed unless marked)

- Performance budget in CI: fail on a regression of first frame, flood throughput, keystroke-to-frame, idle frames, peak memory (`scripts/selftest.sh` already measures them).
- Keystroke-to-frame is about 19 ms on Linux under software rendering and has not been explained (suspected frame pacing). Measure on real GPUs: Windows ARM64 first.
- Cursor blink repaints the whole window (gpui 0.2.2 has no damage region); it stops after 10 s idle. Measure the cost on a real GPU.
- The end-to-end UI scripts (`scripts/e2e-app.sh`, `e2e-focus.sh`, `e2e-secrets.sh`, `e2e-paths.sh`) are not in CI: they need a display server.
- Split panes (first version), known and left as they are: the close-tab confirmation acts on the panes present when it is answered (a pane split off meanwhile is closed too, a pane that closed meanwhile is simply gone); closing the last pane of the last tab after its siblings ended quits without the quit prompt (a quit that the session ending caused); Alt+Shift+arrows (focus) collide with some editors' bindings and Ctrl+Alt+Shift+Left/Right (resize) may be taken by some desktops (all rebindable in Settings, Keyboard); an SSH prompt in a sibling pane that is not the active one may draw its caret as if it held the keyboard (input is still gated correctly). Not covered by `scripts/e2e-panes.sh`: the changed-bookmark question on a split, a split waiting behind an unlock, a close during a connect, telnet and serial panes inside a split. A theme preview with several panes in the tab has not been examined.
- `scripts/e2e.sh` failed once on mouse reports under load (right press, wheel) and passed on three reruns; unexplained.
- `scripts/e2e-ssh.sh` "cancelling the password prompt" failed once; unexplained.
- SFTP: pipeline the two source `fstat` requests with the first and last reads (small downloads are about 50 % slower than before the source check); make the rename probe per directory instead of per session (a server with different back ends per directory).
- SFTP (seventh and eighth review, not fixed): `refuse`/`discard` drop `decided`, so the conflict question is asked again; `set_id`, keyed by destination, can land on a newer entry (the engine's own temporary file is then leaked, still listed by `find_orphans`); Windows has no file identity, so local ownership there is by name; a stale `publishing` record after a lost session, with a same-size, same-second foreign file at the final name, is reported as our result; a non-UTF-8 name can be cut to an empty displaced stem; the write-fault checker's leftover cap can hide a leak.
- SFTP: small-file downloads became about 6 % slower with the per-file safety checks; not profiled. Resume identity and the host key fingerprint; per-request deadline for a server that trickles bytes.
- Telnet: connect timeout and TCP keepalive exist in the engine (`TelnetOptions`) but have no bookmark or editor fields (an additive store change with serde defaults, a form row each, and the plan).
- Serial: `unplug_and_replug_reconnects_and_drops_input_while_away` and the reconnect e2e step were harness faults (a symlink left pointing at a freed pty number; any process given the number was attached), fixed; the other tests in `serial_pty.rs` that reopen a bare `/dev/pts/N` after an unplug (`reconnect_gives_up_after_the_limit`) still have the same exposure for a few hundred milliseconds.
- Telnet: a line feed within 100 ms after a carriage return at a chunk boundary is dropped (heuristic for split CR LF); a Ctrl+J typed that fast after Enter is swallowed.
- Saved passwords from before the keyed digest read as "enter it once more"; the old shared keychain entry `meta:binding/key` is not migrated or removed.
- Single instance on Windows: run on the device (hand-over, separate profiles, stale file after a kill, token file ACL, loopback bind, wrong token); the tab opening in the first instance was not observed (`docs/windows-arm64.md`, "Single instance").
- `ssh_config`: a change of the file between the store's cache warm-up and its use inside one operation uses the older snapshot (fails safe: the secret is refused).
- Secrets manager: the "will not be used" row is cramped; a tab notice can sit partly under a dialog.
- Serial: nothing has run against real hardware (baud, parity, control lines, USB unplug and identity).
- The patched russh copy in `third_party/russh` (window adjust on consumption, not on receipt) is not upstreamed. Posting it to the public project needs the owner's go-ahead.
- Windows: programs with their own hidden console (`start /min cmd`, `Start-Process -WindowStyle Hidden`, `ssh -f`) survive a closed tab by design and are invisible to the user afterwards. The session does not track or observe "console children gone", so a stuck console host teardown would go unnoticed (`docs/windows-arm64.md`, "Closing a tab").
- The `cross-windows` CI job is enabled and pinned (owner decision): cargo-xwin 0.24.1, and the sysroot release pinned by URL (the `url` line of `scripts/ci/xwin-sysroot.sha256`, passed as `XWIN_MSVC_SYSROOT_DOWNLOAD_URL`) with its content checked against the checksum in the same file. Before the URL pin, cargo-xwin asked the GitHub API for the newest release and silently fell back to a release built into it when that failed, so CI (fallback 2026-01-16) and a Linux machine (newest, 2026-11-06) verified different sysroots. A local cache from another release is now reported by name. Moving to a newer release is a deliberate change of both lines (see the file header).
- Tests that fail only on a heavily loaded machine (each passes when run alone; causes not all known): `serial_pty::unplug_and_replug_reconnects_and_drops_input_while_away` and `scripts/e2e-serial.sh` at the replug step (being investigated on `feat/telnet-serial-ui`); `openpty failed` in the serial tests; `scripts/e2e-focus.sh` (two checks failed once, then passed three times).
- One CI container-job failure was traced to the `ssh_config` cache trusting file timestamps (fixed); the cause was inferred, because Forgejo offers no API for job logs.
- A keychain entry written under the old shared key (before the per-profile key) is not migrated: such a saved password is refused and must be entered once more.
- Single instance per profile on Windows: not covered, a second Windows user on the same profile, a reused stale port, a first instance stuck in start-up.
- Import into an external (keychain) store plans the database work in a rolled-back transaction, reads and writes the keychain with no transaction held (previous values kept, zeroised, to undo), commits the bindings, then removes orphaned entries; the wrapped secret handle refuses (panics in a debug build) any call made while the thread holds the store's connection. A keychain call made while holding the connection is the thing to avoid in new code.
- `scripts/e2e-keychain-wait.sh` (the waiting bar, Cancel, a locked fake keyring on a private bus) is not run in CI: the UI job (`selftest`) has Xvfb but not the Python D-Bus bindings, and the script's key injection (`scripts/xinput.py`) has never run there. Run it by hand before changing `keychain.rs` or the bar.
- An import that overwrites a bookmark's saved password in the keychain: a crash between the keychain write and the database commit leaves that password unusable (its binding row still describes the old value). Needs an "import pending" journal row, written before the keychain call and cleared after the commit, so the next start can put the old value back or finish the import.
- A password the user saves for the same bookmark while an import is running can be overwritten or deleted by the import's later phases (they act on what phase 0 planned). Needs the later phases to re-check the entry, or the import to refuse while the bookmark changes.
- `scripts/e2e-keychain-wait.sh` is not in CI (see above); its Esc scenario only checks that plain Esc does not end a wait over a dialog. Plain Esc never cancels a keychain wait (it belongs to the program in the terminal); the bar's Cancel button and the palette action are the ways, and the action has no default chord.
- The keychain test buses (`tests/support/bus.rs`, `scripts/e2e-keychain-wait.sh`) use `tests/support/private-bus.conf` with no activatable services and a private runtime directory and home, so a missing fake service can never start a real keyring.
- Auto and a keyring that is not running: the liveness call carries the bus's no-auto-start flag, so "no owner" is answered at once. The probe then asks `ListActivatableNames` (starts nothing). Not activatable: `KeychainNotRunning`, the vault is used and pins itself once created, as before. Activatable (a keyring started lazily by D-Bus activation, the common desktop case): the probe asks again allowing the start, for 10 s (`keychain::ACTIVATION_TIMEOUT`, not a breaker deadline, so a slow start trips nothing); a reply means the keychain is alive and is used. No reply in time uses the vault for this run and `keychain::activation_pending()` stays set; while no vault exists nothing is pinned and the next start asks again, but once a vault exists (metadata or any secret row) `Auto` resolves to it and persists that before any probe, and `Vault::init` / `Vault::set_on` pin unconditionally, so a keyring that wakes up later can never take over from saved passwords. That flag is the last probe's outcome in this process only. "Try again" in Settings, Secrets asks the bus to start it (10 s). Tests: `tests/keychain_activation.rs` (private service directory with an activation file that runs the fake service; the Exec path is asserted to be inside the test's temp dir). Unverified: a real lazily started keyring (only the fake service was used).

## Never verified anywhere

State these as unverified in any PR that touches them, until someone has run them:
- macOS: nothing has been built or run.
- A real OS keychain backend (tests use a fake external store).
- Input methods (IME), drag and drop from other applications, the native file picker.
- SSH and SFTP against servers other than OpenSSH; telnet against servers other than busybox telnetd.
- Rendering on real GPUs other than the Windows ARM64 test machine.

## Measured numbers (Linux x86_64, software rendering under Xvfb; indicative only)

| Measure | Value |
|---|---|
| Time to first frame | 75–106 ms |
| Flood throughput | 90–128 MB/s |
| Keystroke to frame, median | about 19 ms |
| Idle | 0 frames, 0.003–0.004 s CPU per 3 s |
| Peak memory | about 153 MB |
| 5,000 bookmarks | 129 MB idle, 133 MB after a search; search keystroke to painted 5–23 ms |

Windows ARM64 numbers are recorded by the Windows session in `docs/windows-arm64.md`.
