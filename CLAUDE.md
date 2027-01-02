# NekoTerm

A from-scratch, performance-first, fully native terminal and SSH client in Rust.
A new, from-scratch native terminal and remote-access client.

Repository: the owner's private Forgejo; main and tags are mirrored to https://github.com/nekoguntai-castle/nekoterm.

**Before starting any work, read `docs/TRACKER.md`**: what is done, what is in flight and on which branch, the build order, and how to claim an item. Also read the item files in `docs/tracker/`: they are claims and state changes newer than `docs/TRACKER.md`. A feature PR records its claim and state in its own item file, `docs/tracker/<branch>.md` (rules and template in `docs/tracker/README.md`), in the same PR that changes the state, and does not edit `docs/TRACKER.md`: rows added there by two PRs at once conflicted in the merge queue. Only the periodic fold PR edits `docs/TRACKER.md`.

## Layout

- `crates/nekoterm-core`: UI-agnostic library. Local PTY sessions (`src/pty/`: shared `mod.rs` + `coalesce.rs`, one backend per OS `unix.rs` / `windows.rs`; `spec.rs`), per-OS paths and agent endpoint (`src/platform/`), shell discovery (`src/shell/`) and SSH (`src/ssh/`, feature `ssh`, on russh) and Mosh and Eternal Terminal clients (`src/resilient/`, feature `resilient`).
- `crates/nekoterm`: the app. gpui 0.2.2 UI, alacritty_terminal emulation.
- `crates/nekoterm-store`: SQLite persistence: bookmarks, settings, secrets vault, themes, import/export.
- `third_party/`: patched crates wired through `[patch.crates-io]` (`xattr`, `russh`, `alacritty_terminal`). Each has a note explaining the patch.
- `scripts/`: headless self-test and end-to-end scripts (Linux: Xvfb + software Vulkan).

Read `README.md` and each crate's `README.md` before changing that crate. The detail that used to live in the README is under `docs/`: `docs/building.md`, `docs/usage.md`, `docs/testing.md`, `docs/status.md` and one page per feature in `docs/features/` (SSH and links, Mosh and Eternal Terminal, X11, telnet/serial/logging, Files pane, application shell, shell integration).

## Scope and priorities

- Desktop app: local shells, SSH with port forwarding and jump hosts, SFTP file transfer, telnet and serial sessions, remote desktop (RDP/VNC), session logging, bookmarks with an encrypted secrets vault, themes, and sync. Web and mobile are a separate future project. The order features are built in is in `docs/TRACKER.md`.
- Platform order: features are finished on Linux x86_64 first; Windows on ARM64 (`aarch64-pc-windows-msvc`) is the first platform to ship; macOS and Windows x64 follow. Code must keep cross-compiling for Windows ARM64.
- Keep `nekoterm-core` and `nekoterm-store` free of UI dependencies.
- Platform-specific code goes behind one seam per concern (a backend module per OS), never scattered `cfg` blocks.

## How work is done here (owner's rules)

1. One branch and one pull request per feature. `main` is protected: no direct pushes, CI must be green.
2. Implementation is delegated to cheaper subagents; the coordinating session then rebuilds, lints, tests and checks results itself. Never accept a subagent's "all passing" without rerunning.
3. Before a feature merges, an independent reviewer (a fresh agent that did not write the code, read-only) critiques it. The review brief must include a dedicated search for implicit state bugs: state that is assumed rather than tracked or enforced (stale flags and caches, values that must change together but are written separately, ordering assumptions between threads or events, lifecycle states that are reachable but unrepresented). Findings are marked confirmed or plausible, fixed with regression tests, then the PR merges.
4. Report measured numbers at each milestone, with their limits stated (for example software rendering).
5. Do not claim something works unless it was run and seen.
6. Commit and push as you go: work in progress goes to its feature branch on the remote at each coherent step (never to `main`). The repository is the source of truth; duplicate work between sessions is resolved there.

## Checks before a PR

```
cargo fmt --all --check                    # rustfmt defaults; CI fails on unformatted code
cargo build --release --workspace
cargo clippy --release --workspace --all-targets -- -D warnings
cargo test --release --workspace          # SSH, telnet, Mosh, ET and remote-desktop tests need Docker; a missing fixture fails unless NEKOTERM_SSH_TESTS=skip / NEKOTERM_TELNET_TESTS=skip / NEKOTERM_RESILIENT_TESTS=skip / NEKOTERM_RD_TESTS=skip
scripts/test-update-hooks.sh              # the update tests that need the cargo feature `update-test-hooks` (own target directory target/update-hooks)
scripts/ci/check-no-test-hooks.sh          # builds --workspace --all-targets and fails if `nekoterm --version` says "test hooks"
scripts/e2e-update.sh                      # update check, notice, install (local throwaway server and key; uses the hook build); no fixture needed
scripts/selftest.sh
scripts/e2e.sh
scripts/e2e-ssh.sh
scripts/e2e-app.sh                         # application shell; needs the SSH fixture, uses a throwaway NEKOTERM_DATA_DIR
scripts/e2e-focus.sh                       # keyboard ownership (dialogs over a live shell, background prompts); needs the SSH fixture
scripts/e2e-secrets.sh                     # secrets lifecycle (lock, unlock queue, save offer, quick-connect password, alias binding); needs the SSH fixture
scripts/e2e-secrets-offers.sh              # secrets save offers and lock races (host-key lock, retarget, locked/cancelled save, busy-db lock race); needs the SSH fixture
scripts/e2e-external-passwords.sh          # passwords from a password manager, with a stand-in `pass` (switch on, approval question, editor, shared connection, failing/slow/wrong lookup, no leak); needs the SSH fixture
scripts/e2e-panes.sh                       # split panes (split, focus, divider drag, keyboard resize, zoom, close, exit, close tab, plain split of an SSH pane); needs the SSH fixture
scripts/e2e-batch.sh                       # broadcast typing (bar, borders, per-pane key encoding, paste question, prompt panes excluded, scope all tabs); needs the SSH fixture
scripts/e2e-shell-integration.sh           # working directory title, new tab / split in it, prompt marks and jumps, copy last output, hostile OSC 7; no fixture needed
scripts/e2e-x11.sh                         # X11 forwarding (restricted, the trusted question, remembered hosts, stop, no display); needs the SSH fixture and xdpyinfo
scripts/e2e-quick-commands.sh              # quick commands (made in Settings, run from the palette, multi-line and broadcast questions, refused at a password prompt, stale entries, imported ones ask first); needs the SSH fixture
scripts/e2e-bindings.sh                    # imported keyboard shortcuts that open a bookmark ask before their first run; no SSH fixture needed
scripts/e2e-sftp-browser.sh                 # Files pane (SFTP): transfers, conflicts, resume, cancel, reconnect; needs the SSH fixture
scripts/e2e-update.sh                      # update check, notice, details, skip, bad signature refused, installer start after the quit question, setting off; builds its own binary with update-test-hooks (target/update-hooks); no fixture needed
scripts/e2e-paths.sh                       # settings, keybindings, manager, temporary profile; needs the SSH fixture
scripts/e2e-autolock.sh                    # auto-lock after one idle minute (one toast, no repeat, connect asks for master password); no fixture needed
scripts/e2e-telnet.sh                      # telnet tabs: quick connect, saved-password login automation, lock/unlock variants, resize, remote close, reconnect; needs the telnet fixture
scripts/e2e-multi-runner.sh                # multi-host runner (unlock, question, one run per host, no prompt, close stops waiting hosts, unknown host key refused); needs the SSH fixture
scripts/e2e-flight-recorder.sh             # flight recorder (commands, hidden input and tokens left out, clear, nothing on disk or in the log); no fixture needed
scripts/e2e-serial.sh                      # serial tabs on a pty pair: open, type, echo, unplug/replug notices, bar controls, close
scripts/e2e-logging.sh                     # session logs: text/raw, no escapes in text, typed secrets absent (telnet and a local shell), start-up tabs log, one file per tab, rotation, folder modes, stop/start; needs the telnet fixture
scripts/e2e-deep-links.sh                  # ssh:// and telnet:// links, command line; needs both fixtures
scripts/e2e-resilient.sh                   # Mosh and Eternal Terminal tabs (silence, close, no answer); needs the resilient fixture
scripts/e2e-remote-desktop.sh              # VNC (quality preset) and RDP (classic + MS-RDPEGFX graphics pipeline) tabs; needs the remote-desktop fixture
scripts/e2e-keychain-wait.sh               # "Waiting for the system keychain" against a fake secret service; no fixture
scripts/e2e-tmux.sh                        # tmux control mode ("Open tmux session as tabs") against a private tmux server: attach, new window, close window, detach, attach again; needs tmux 3.2+, no fixture
crates/nekoterm-core/tests/fixture/fixture.sh stop
crates/nekoterm-core/tests/fixture/telnet-fixture.sh stop
crates/nekoterm-core/tests/fixture/resilient-fixture.sh stop
crates/nekoterm-core/tests/fixture/rd-fixture.sh stop
```

CI runs every `scripts/e2e*.sh` (the `e2e` job; which script is in which group: `scripts/ci/e2e-groups.txt`). A new script needs one line there, or the job fails; see "End-to-end scripts in CI" in `docs/testing.md`. A script must print `ok:`/`PASS` lines, and no `FAIL` or `skip` line, to pass.

Tests never touch a developer's real OS keychain: `cargo test --workspace` must not prompt, unlock or write to it. App unit tests build `Services::new`, which forces the vault backend under `cfg(test)`; store tests use the vault or an in-memory external store. The few tests that exercise the real keychain run only with `NEKOTERM_REAL_KEYCHAIN_TESTS=1`. `nekoterm-store/tests/keychain_hang.rs` and `keychain_unlock.rs` start their own private D-Bus bus with a fake secret service (silent, or locked with a slow unlock; needs `dbus-daemon`, python3-dbus, python3-gi, openssl; skipped otherwise, but failing when `CI` is set). `scripts/e2e-keychain-wait.sh` shows the "Waiting for the system keychain" state against the same fake.

No personal names anywhere in the repository (files, commit messages, PR text): write "the owner". Contributors in vendored `third_party/` files are upstream's and stay.

No `unwrap()`/`expect()` on runtime input. Secrets never reach logs, errors, `Debug` output or disk in plaintext. Text supplied by a server is untrusted and must be shown as such.

## Commits and pull requests

- Dates in commits and tags are in UTC, the same from every machine: set `TZ=UTC` in the shell before `git commit`, `merge`, `rebase` or `tag`. Rebase on the latest `main` before queueing a pull request, so the merge queue can fast-forward.
- End commit messages with `Co-Authored-By: Claude Fable 5.2 <noreply@anthropic.com>` (use the model actually doing the work).
- Git identity for this repo: `nekoguntai <253817213+nekoguntai@users.noreply.github.com>`.
- PR descriptions say what changed, how it was verified, what the review found, and what is not covered.

## Windows on ARM64

The groundwork is in place (ConPTY backend, shell discovery, platform paths, embedded manifest, `scripts/ci/cross-windows.sh`); it all compiles, none of it has run. See `docs/windows-arm64.md` for the state, the order to verify things in, and the Windows-only files. Notes from the earlier feasibility pass:

- gpui 0.2.2 builds for the target (DirectX 11). Release builds compile shaders with `fxc.exe`, so release artifacts need a Windows build step or vendored shader output; debug builds cross-compile from Linux.
- The executable needs an embedded application manifest (Common Controls v6, per-monitor DPI). Without it the app fails at load with "entry point TaskDialogIndirect not found". A manifest file placed next to the executable did not work.
- russh must use the `ring` crypto backend; the default (aws-lc) does not build for this target.
- The PTY layer needs a ConPTY backend (`windows-sys`), with Microsoft's redistributable `conpty.dll` + `OpenConsole.exe` (MIT) bundled.
- Unix assumptions that compile on Windows but fail at run time: `$HOME`, `$SHELL`, `sh -c` for ProxyCommand, `SSH_AUTH_SOCK` (Windows uses the `\\.\pipe\openssh-ssh-agent` named pipe), file modes on `known_hosts`.
- Rendering on older Qualcomm GPUs and on virtual GPUs is unverified; Zed had driver-related rendering bugs there in 2026.

When two sessions work in parallel (one on Linux building features, one on the Windows machine), the Windows session owns Windows-only files (`pty/windows.rs`, Windows shell discovery, manifest and packaging, Windows test scripts) and opens its own PRs; shared interfaces are changed in a PR of their own, first, so neither side builds on a moving target.
