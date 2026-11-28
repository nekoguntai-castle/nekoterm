# Testing, benchmarks and CI

Back to the [README](../README.md).

## Self-test and benchmarks

`nekoterm --selftest <dir>` opens the window, runs a scripted shell session
(coloured text, CJK, truecolor, then a ~50 MB `cat` flood, then 3 s idle) and
writes `<dir>/result.json` (time to first frame, frames painted during the
flood, flood wall time and MB/s, peak and idle RSS, CPU time, frames painted
while idle). `scripts/selftest.sh [dir]` runs it headless under Xvfb with
lavapipe (software Vulkan), keeps poking the window with `xprop` (gpui does not
paint under Xvfb without a window manager otherwise), and saves
`<dir>/screenshot.png` after the coloured-text step. `result.json` also splits the flood's CPU time by thread
group (UI, parser, PTY reader, software renderer, other) and reports the parser's lock wait, the delay to the final frame after
the flood, and keystroke-to-frame latency. It needs `Xvfb`, `xprop`,
`xwininfo`, `xwd` and `python3` with Pillow. Numbers from this setup are
software-rendered and say nothing about GPU performance.

`scripts/e2e.sh [dir]` drives a normal window with synthetic XTest input
(typing, tabs, selection, copy/paste, wheel scroll, resize, exit) and saves
screenshots to inspect by eye.

`scripts/e2e-app.sh [dir]` drives the application shell (sidebar, editor, saved password, connect from a bookmark, font size, theme and
`.itermcolors` import, vault lock/unlock, export, import with dry run, edit, delete, restart persistence) against the docker fixture with
a throwaway `NEKOTERM_DATA_DIR`; it saves numbered screenshots to `target/e2e-app`.

`scripts/e2e-sftp-browser.sh [dir]` drives the Files pane against the SSH fixture (upload, download, conflict, pause/resume, cancel,
reconnect in the middle of a transfer, delete, a hostile file name, a 5,000-entry folder, a bookmark with a saved password); it checks
checksums and temporary files on both sides and saves numbered screenshots to `target/e2e-sftp-browser`.

Each script starts the app on its own temporary profile (its own `NEKOTERM_DATA_DIR`), so several can run at once; a second launch on
one profile would be handed over to the first (see "One instance per profile" in [application-shell.md](features/application-shell.md)).
`scripts/e2e-update.sh [dir]` drives the update notice against a local throwaway release server and a throwaway key, with a build made
with `update-test-hooks` into `target/update-hooks` (no fixture needed): the automatic check and its one request, Details with the notes
written out, Later, Skip and the restart, the manual check after a skip, a bad signature refused with no file left, the quit question before
the installer starts, a failed installer start, a lookup that answers 404, a symlinked `updates` folder, and the setting that turns the
check off (the server must see no request). The unit and integration tests that need the same feature run with
`scripts/test-update-hooks.sh` (own target directory; no dev-dependency turns the feature on), and `scripts/ci/check-no-test-hooks.sh`
fails if a normal `--workspace --all-targets` build says "test hooks" in `--version`.

`scripts/e2e-focus.sh`, `scripts/e2e-secrets.sh` and `scripts/e2e-paths.sh` are regression scripts of the same kind (they need the
SSH fixture and use a throwaway data directory seeded by `cargo test seed_vault_bookmarks -- --ignored`):
keyboard ownership (see [shell and focus notes](features/application-shell.md)); the secrets lifecycle (a password in the quick-connect address is refused, a cancelled unlock does
not start a connection later, a locked vault makes a dropped tab ask for the master password, the save offer does not take the
keyboard; locking the vault during a connection attempt, the save offer after a retarget, with a locked vault and with a cancelled
unlock); and the paths the first script does not reach (every Settings section, keybinding capture with conflict, terminal-key
warning and refusal to unbind Settings or the palette, quick-connect suggestions and "Save as bookmark", saved-passwords manager
unlock / reveal / change master password / delete, a failed startup forward, auto-lock after an idle minute, the temporary profile).
`scripts/perf-blink.sh` measures the idle cost of the blinking cursor.

`scripts/e2e-ssh.sh [dir]` does the same for SSH against the docker fixture in
`crates/nekoterm-core/tests/fixture` (host key prompt, masked password prompt, a command, a killed server session and reconnect, quick
connect, keyboard-interactive in one and two rounds (the server's text is drawn in a yellow SERVER frame, NekoTerm's own dialogs
in a blue NekoTerm frame), cancelling a password prompt and retrying, non-zero and clean exit) and saves screenshots to `target/e2e-ssh`.

Unit tests: `cargo test --release --workspace` (key mapping, cell-run batching,
paste encoding, font choice, and the core library). The SSH integration tests need docker; without it they fail unless
`NEKOTERM_SSH_TESTS=skip` is set (see the core README).

## Test hooks

Environment variables that exist for the end-to-end scripts (they run release builds, so they are not compiled out) and can only make
the app more cautious or point it at throwaway data: `NEKOTERM_DATA_DIR`, `NEKOTERM_SSH_CONFIG`, `NEKOTERM_KNOWN_HOSTS`, and
`NEKOTERM_TEST_NO_X11_DISPLAY=1` (the app behaves as if no local X display existed, so X11 forwarding is skipped; the scripts cannot unset
`DISPLAY` for a window that needs it).

The update check has its own, stricter hooks: only a build with the cargo feature `update-test-hooks` (never a release build; `--version`
and the log say so) can be pointed at a local server and a throwaway public key (`NEKOTERM_UPDATE_TEST_BASE`, `NEKOTERM_UPDATE_TEST_KEY`,
and for the end-to-end script `NEKOTERM_UPDATE_TEST_TARGET`, `NEKOTERM_UPDATE_TEST_DELAY_MS`, `NEKOTERM_UPDATE_TEST_INSTALLER_LOG`). See
[features/updates.md](features/updates.md).

## CI

Forgejo Actions (`.forgejo/workflows/ci.yml`) runs on every push to `main`,
every pull request and on manual dispatch: `lint` (clippy, plus a report-only
`cargo fmt --check`), `test` (build, `cargo test`), `cross-windows` (compile and clippy for both
Windows targets from Linux, see [windows-arm64.md](windows-arm64.md)), `selftest`
(headless GUI under Xvfb + lavapipe, uploads `result.json` and the screenshot) and
`docker` (container runtime check; runs the SSH integration tests once the
fixture exists) and `e2e` (every `scripts/e2e*.sh` in four groups; see "End-to-end scripts in CI" below). The toolchain is pinned in `rust-toolchain.toml`; helper scripts
live in `scripts/ci/`.

### End-to-end scripts in CI

The `e2e` job runs every `scripts/e2e*.sh` in four groups (`gui`, `ssh-1`, `ssh-2`, `telnet`) listed in
`scripts/ci/e2e-groups.txt`; `scripts/ci/e2e-run.sh` fails a script that exits non-zero, prints a `FAIL` or
`skip` line, or reports no checks. It runs in the pre-baked CI image (`scripts/ci/images/nekoterm-ci-linux.Dockerfile`)
plus, installed by the job, `sudo`, `libicu76` and PowerShell. On failure only the screenshots (`*.png`) and logs (`*.log`) of the group are uploaded; data directories, databases, vault files and keys are deleted first. Like the other code jobs, `e2e` is skipped on doc-only pull requests. `e2e-run.sh` refuses a binary that says "test hooks", clears `target/e2e-out` first, stops starting scripts after 27 minutes (`E2E_GROUP_BUDGET`; the rest are listed as "NOT RUN" and fail the group), and each group builds its fixture images under a tag of its own so groups on one container host do not race. `target/e2e-out` and `target/update-hooks` are deleted before the cache is saved.

- PowerShell: `scripts/ci/install-pwsh.sh` installs the official `pwsh` tarball, pinned by version and by the
  sha256 GitHub publishes for the release asset, so `scripts/test-shell-snippets.sh` runs its pwsh part in CI.
- sudo prompt: CI runs as root, which is never asked for a password. The job creates a throwaway user with sudo
  rights that needs a password and names it in `NEKOTERM_E2E_SUDO_USER`; `scripts/e2e-logging.sh` then runs its
  sudo case as that user (`runuser`). Without the variable the script uses the current user, and prints a
  `skip:` line if that user has passwordless sudo.
