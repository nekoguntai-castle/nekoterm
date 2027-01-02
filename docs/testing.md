# Testing, benchmarks and CI

Back to the [README](../README.md).

For the rerunnable bug-scrub review pass (reviewer brief, severity scale, `cargo audit` step), see [bug-scrub.md](bug-scrub.md).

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

`scripts/e2e-resilient.sh [dir]` runs Mosh and Eternal Terminal sessions against the resilient fixture
(`crates/nekoterm-core/tests/fixture/resilient-fixture.sh`: sshd, `mosh-server` and `etserver` in one container, UDP ports on
127.0.0.1). The same fixture serves `tests/resilient_start.rs`, `tests/mosh.rs` and `tests/et.rs` of `nekoterm-core`, which fail
without it unless `NEKOTERM_RESILIENT_TESTS=skip`; CI runs them through `scripts/ci/resilient-tests.sh`.

`scripts/e2e-external-passwords.sh [dir]` takes passwords from a password manager ([external passwords](features/external-passwords.md))
against the SSH fixture, with a stand-in `pass` on `PATH` and a throwaway `HOME` (the real tools are neither needed nor used):
switching the manager on, the approval question (Cancel, Allow, a retargeted bookmark), an entry saved in the editor, a shared
connection, a failing, a refused and a slow lookup, and that the looked-up password is in no log, data file or process argument. The
wording on screen is not read by the script: look at the screenshots.

Each script starts the app on its own temporary profile (its own `NEKOTERM_DATA_DIR`), so several can run at once; a second launch on
one profile would be handed over to the first (see "One instance per profile" in [application-shell.md](features/application-shell.md)).
`scripts/e2e-update.sh [dir]` drives the update notice against a local throwaway release server and a throwaway key, with a build made
with `update-test-hooks` into `target/update-hooks` (no fixture needed): the automatic check and its one request, Details with the notes
written out, Later, Skip and the restart, the manual check after a skip, a bad signature refused with no file left, the quit question before
the installer starts, a failed installer start, a lookup that answers 404, a symlinked `updates` folder, and the setting that turns the
check off (the server must see no request). The unit and integration tests that need the same feature run with
`scripts/test-update-hooks.sh` (own target directory; no dev-dependency turns the feature on), and `scripts/ci/check-no-test-hooks.sh`
fails if a normal `--workspace --all-targets` build says "test hooks" in `--version`.

`scripts/e2e-focus.sh`, `scripts/e2e-secrets.sh`, `scripts/e2e-secrets-offers.sh`, `scripts/e2e-paths.sh` and `scripts/e2e-autolock.sh` are regression scripts of the same kind (the first four need the
SSH fixture and all use a throwaway data directory seeded by `cargo test -p nekoterm-seed seed_vault_bookmarks -- --ignored`):
keyboard ownership (see [shell and focus notes](features/application-shell.md)); the secrets lifecycle (a password in the quick-connect address is refused, a cancelled unlock does
not start a connection later, a locked vault makes a dropped tab ask for the master password, the save offer does not take the
keyboard; and in `e2e-secrets-offers.sh`, locking the vault during a connection attempt, the save offer after a retarget, with a locked vault, with a cancelled
unlock, and locking while a save is busy); and the paths the first script does not reach (every Settings section, keybinding capture with conflict, terminal-key
warning and refusal to unbind Settings or the palette, quick-connect suggestions and "Save as bookmark", saved-passwords manager
unlock / reveal / change master password / delete, a failed startup forward, the temporary profile, and in `e2e-autolock.sh`, auto-lock after an idle minute without the SSH fixture).
`scripts/perf-blink.sh` measures the idle cost of the blinking cursor.

`scripts/e2e-ssh.sh [dir]` does the same for SSH against the docker fixture in
`crates/nekoterm-core/tests/fixture` (host key prompt, masked password prompt, a command, a killed server session and reconnect, quick
connect, keyboard-interactive in one and two rounds (the server's text is drawn in a yellow SERVER frame, NekoTerm's own dialogs
in a blue NekoTerm frame), cancelling a password prompt and retrying, non-zero and clean exit) and saves screenshots to `target/e2e-ssh`.

Unit tests: `cargo test --release --workspace` (key mapping, cell-run batching,
paste encoding, font choice, and the core library). The SSH integration tests need docker; without it they fail unless
`NEKOTERM_SSH_TESTS=skip` is set (see the core README).

The gpui layout tests (`ui/widgets.rs`, and `settings_ui/layout_sweep.rs`, which draws every Settings page at 1000x640 and 640x480 and fails on overflowing, overlapping, zero-sized or wrapped rows) run on Linux and macOS only, because gpui test-support is not built on Windows; they run with `cargo test --release -p nekoterm layout_sweep`.

## UI guard tests

One gate test, `root::ui_map::the_ui_guards_pass_with_the_allow_list` (pure, no window, runs on every platform), runs five guards over the
rows of the ways-in dump (`crates/nekoterm/src/root/ui_map.rs`; the guards are in `root/ui_map/guards.rs`):

- `no-way-in`: every action has a visible way in on the default main screen (a button, a menu entry, a bar that shows in some state, or a
  control that does the same job), not only the palette, a key, the toolbar editor's list, a Settings page, the Welcome tab or the opt-in top
  toolbar. A control inside a dialog or panel counts only when the action that opens it has a way in. Pure keyboard moves
  (`discover::keyboard_only`: next tab, number keys, focus moves, quit) are exempt.
- `long-menu`: no menu built by a pure builder has more than 12 rows.
- `label-two-actions`: one visible label (lower case, without "...") names one thing.
- `action-two-names`: one action has one name in all its visible places; the palette title may be longer if it keeps the menu words in order.
- `dialog-dots`: a label that opens a window, prompt or picker that asks for more (`discover::opens_dialog`) ends in "...", palette titles included.

Today's breaks are in `crates/nekoterm/src/ui_guards_allow.txt`, one per line: `rule | item | reason`. The item is the action (`no-way-in`,
`action-two-names`), the menu place (`long-menu`), the normalised label (`label-two-actions`) or `action@place` (`dialog-dots`). The reason must start
with `scrub 2 finding <ID>, fixed by stream 8` or `by design: <why>` (the file fails to parse otherwise). A failing guard prints the item and the line to
add. To fix a finding, fix the UI and delete its line: a line that no longer matches a break fails the test too.
`cargo test --release -p nekoterm --lib print_guard_breaks -- --ignored --nocapture` prints the current breaks as allow-list lines.

Controls drawn inline in a view have no builder, so the dump records them by hand (`d.code`, `d.other`). Each such row has an entry in
`root/ui_map/needles.rs` (source file and a piece of text), and `every_hand_recorded_row_still_matches_its_source` fails when the text is gone or a
row has no entry. A needle is a snippet of the call site (an id plus the label constant, or the tooltip call), never a lone common word such as "Save" or "Cancel", so deleting the control fails the test.

Rules that were settled in scrub 2 (stream 8): a toggle names what the next click does in its menu and header (Float pane / Dock pane, Watch only / Allow typing, Zoom pane / Unzoom pane), and the palette entry says both ("Float pane / dock pane"); an icon-only button (Settings, Keyboard shortcuts in the tab bar) has a tooltip without dots and its palette entry has them, which is listed as "by design" in the allow-list; a menu longer than 12 rows is grouped into submenus that open in place (the terminal menu's Pane, Output and Session lists, the tab menu's Move tab list, the tab bar menu's Text size and Passwords, keys and hosts lists; each list starts with a back row "‹ Parent", and Escape or Left goes back). The two CSV dumps (`NEKOTERM_UI_MAP_OUT`, `NEKOTERM_SETTINGS_MAP_OUT`, ignored tests `dump_ui_ways_in` and `dump_settings_map`) are for
review passes. Not checked: the Settings page height budget (needs a layout probe that only runs on Linux).
## Test hooks

Environment variables that exist for the end-to-end scripts and can only make
the app more cautious or point it at throwaway data: `NEKOTERM_DATA_DIR`, `NEKOTERM_SSH_CONFIG`, `NEKOTERM_KNOWN_HOSTS`, and
`NEKOTERM_TEST_NO_X11_DISPLAY=1` (the app behaves as if no local X display existed, so X11 forwarding is skipped; the scripts cannot unset
`DISPLAY` for a window that needs it).

`NEKOTERM_FILES_RATE_LIMIT` (bytes per second for every Files transfer), `NEKOTERM_OFFER_SECONDS` (the "save password?" countdown),
`NEKOTERM_AUTOLOCK_SECONDS` (the vault auto-lock idle duration in seconds when `auto_lock_minutes > 0`) and
`NEKOTERM_NO_SHELL_HINT` (no shell integration toast over screenshots) are read only by a build with the cargo feature `test-hooks`
(`cargo build --release -p nekoterm --features test-hooks`, or `--profile ci-test` as used by CI; `update-test-hooks` includes it); a normal build ignores them. The CI `build`
job builds the binary the end-to-end scripts run under `[profile.ci-test]` with `--features test-hooks`, `scripts/ci/e2e-run.sh` refuses a binary whose `--version` does not say
"test hooks" or says "update test hooks" (that one is for `scripts/e2e-update.sh` only), and `scripts/ci/check-no-test-hooks.sh` still
fails if a normal `--workspace --all-targets` build says "test hooks". To run an e2e script by hand, build with that feature first.

The update check has its own, stricter hooks: only a build with the cargo feature `update-test-hooks` (never a release build; `--version`
and the log say so) can be pointed at a local server and a throwaway public key (`NEKOTERM_UPDATE_TEST_BASE`, `NEKOTERM_UPDATE_TEST_KEY`,
and for the end-to-end script `NEKOTERM_UPDATE_TEST_TARGET`, `NEKOTERM_UPDATE_TEST_DELAY_MS`, `NEKOTERM_UPDATE_TEST_INSTALLER_LOG`). See
[features/updates.md](features/updates.md).

## CI

Forgejo Actions (`.forgejo/workflows/ci.yml`) runs on pull requests, pushes to merge-queue
branches (`forgejo-mq/**`, covering both single-PR and batched `forgejo-mq/batch/<id>` branches),
a nightly `schedule` on `main`, and manual `workflow_dispatch`. A
`changes` job runs `scripts/ci/classify-changes.sh` (with `CI_APPLY_EVENT_POLICY=1`) on pull
requests and `forgejo-mq/**` pushes so only the jobs and E2E groups affected by the changed paths
run (including conservative subsystem-to-E2E targeting for isolated modules under
`crates/nekoterm/src/`, `crates/nekoterm-report/`, and `crates/nekoterm-ipc/`, while shared UI
files and unknown paths fail safe to all 4 E2E groups; nightly schedules and manual runs always run
the full suite):
- `lint`: format check and clippy (`--workspace --all-targets -- -D warnings`, with `-Z threads=8` parallel frontend).
- `audit`: `cargo audit` (pre-baked `cargo-audit 0.23.0` in `nekoterm-ci-linux`, with locked source-build fallback) against the RustSec database; runs on every event with no path filter and fails only on vulnerabilities, not on unmaintained, unsound or yanked warnings.
- `build`: builds `libnekoterm` + `nekoterm` (`--features update-test-hooks` under
  `[profile.ci-test]`, with dependencies at `-O2`, workspace libraries at `-O1`, `nekoterm` at `-O0`
  with 64 codegen units, `-Z threads=8`, and `NEKOTERM_GIT_COMMIT` pinned to a sentinel in CI so
  WebDAV `sccache` caches `libnekoterm` across commits), checks the `--version` hook banner and
  non-UTF-8 `--dir` refusal, stages stripped `nekoterm`, `nekoterm-seed-tests`, and
  `nekoterm-update-fixture` binaries using the unified `nekoterm-core` feature set
  (`scripts/ci/core-features.sh --with-update-hooks`) so `nekoterm-core` compiles once, uploads the
  artifact, and runs `scripts/test-update-hooks.sh` in the same target dir. Cache writes stay off
  the critical path (`cache-warm.yml` + WebDAV `sccache` warm builds). Non-update E2E scripts have
  all `NEKOTERM_UPDATE_TEST_*` variables unset by `scripts/ci/e2e-run.sh`.
- `test`: compiles non-Docker workspace unit and integration test targets via
  `scripts/ci/compile-unit-tests.sh` under `[profile.ci-unit]` (skipping skipped Docker-only
  binaries and duplicate `libnekoterm.rlib`/`nekoterm` bin builds via `[[bin]] test = false`),
  executes them concurrently via `scripts/ci/run-test-bins-parallel.sh` (`TEST_JOBS=8`, avoiding
  per-test exec overhead on the large `nekoterm` test binary), verifies zero runnable doctests
  (`scripts/ci/check-no-doctests.sh`), and runs `scripts/ci/check-no-test-hooks.sh --check-features`.
- `cross-windows`: a 2-job parallel matrix (`aarch64-pc-windows-msvc`, `x86_64-pc-windows-msvc`)
  running `scripts/ci/cross-windows.sh --target <triple>` (full Clippy on `aarch64-pc-windows-msvc`
  and fast `check` via `CROSS_SKIP_CLIPPY=1` on `x86_64-pc-windows-msvc`, see
  [windows-arm64.md](windows-arm64.md)). Auto-uses `/opt/xwin-sdk` (skipping the `xwin-sdk` cache
  restore/save) when baked into `nekoterm-ci-cross` and uses WebDAV `sccache` + `-Z threads=8`.
- `selftest`: headless GUI under Xvfb + lavapipe, uploads `result.json` and the screenshot.
- `docker`: container integration suites under `NEKOTERM_DOCKER_PROFILE=ci-test` with the unified
  `nekoterm-core` feature set shared with `build` (reusing WebDAV `sccache` objects) and
  hash-verified pre-baked fixture images (`scripts/ci/prebaked-fixture-env.sh`); prebuilds all
  container test binaries once and executes them directly in parallel (`ssh-tests.sh`,
  `telnet-tests.sh` at `--test-threads 4`, and `inband-tests.sh`) without Cargo target-lock
  contention.
- `e2e` (`ssh-1`, `ssh-2`, `mixed`) and `e2e (gui)`: headless GUI scripts under Xvfb + lavapipe
  with `LP_NUM_THREADS=2`, `E2E_JOBS=5` (`ssh-1`/`ssh-2`), `E2E_JOBS=7` (`mixed`), `E2E_JOBS=6`
  (`gui`), deterministic slot displays (`NEKOTERM_E2E_DISPLAY`), hash-verified pre-baked fixture
  images (`SKIP_FLOOD=1` in modern-only mode), and event-driven `test-hooks` readiness/SSH markers
  (`E2E_READY`, `E2E_EVENT`) replacing blind sleeps. Besides the SSH ones: `E2E_EVENT modals n=<open dialogs>` (every dialog
  opened or closed) and `E2E_EVENT quick_list` / `quick_editor_open` / `quick_saved` (Settings, Quick commands);
  `PERF files-row-cleaned` marks a cancelled transfer leaving its clean-up state.

Caching jobs use two-level cache keys (dependency/toolchain/`third_party` hash plus a
second-level hash of `crates/nekoterm-core` and `crates/nekoterm-store`, or `crates/nekoterm-core`
only for `docker`), restore caches with `actions/cache/restore`, prune final executables and
throwaway output dirs with `scripts/ci/prune-target-cache.sh` (keeping libraries, metadata,
unchanged core/store test binaries, and `.ci-tree-stamp-*` stamps), and only write on a cache miss
outside ephemeral merge-queue branches (`!startsWith(github.ref, 'refs/heads/forgejo-mq/')`) via
`actions/cache/save`. Affected `e2e` groups run on pull requests as well as `forgejo-mq/**` branches
(because `forgejo-mq` fast-paths up-to-date PRs without creating a `forgejo-mq/**` branch, so
up-to-date PRs merged via the fast-path remain gated by `e2e`), with full unfiltered `e2e` on
nightly `schedule` and manual `workflow_dispatch`. (`labeled` events remain omitted from
`on.pull_request` so `forgejo-mq`'s `mq/*` label updates do not re-trigger PR runs.) The toolchain is pinned in `rust-toolchain.toml`; helper scripts
live in `scripts/ci/`, including `scripts/ci/restore-third-party-mtime.sh`, a two-phase helper
(`restore` before Cargo, `stamp` after Cargo succeeds) that restores fixed past mtimes
(`2020-01-01T00:00:00Z`) on unchanged `third_party/*` crates and self-contained internal crates
(`nekoterm-store`, `nekoterm-core`, `nekoterm-report`, `nekoterm-term-core`, `nekoterm-ipc`,
`nekoterm-ui`, plus independent `tests/` stamps) when the target cache's tree stamp matches so Cargo skips rebuilding
unchanged dependencies after checkout, and `scripts/ci/setup-ci-build-env.sh`, which configures
each Linux Rust build job:
- **Fast linker selection** (`--linker=fast`): selects `mold` (`-C link-arg=-fuse-ld=mold`) automatically when installed, falling back to `lld` (`-C link-arg=-fuse-ld=lld`) when `mold` is not installed (`lint`, `audit` and `cross-windows` use `--linker=none`).
- **Optional shared `sccache` WebDAV cache**: when `vars.SCCACHE_WEBDAV_ENDPOINT` is configured (with optional `secrets.SCCACHE_WEBDAV_USERNAME` and `secrets.SCCACHE_WEBDAV_PASSWORD`, scoped only to the `Configure CI build environment` step so subsequent build/test processes never receive the credentials) and `sccache` is installed in the image, starts the `sccache` server and exports `RUSTC_WRAPPER=sccache`, `SCCACHE_IDLE_TIMEOUT=0`, and `SCCACHE_IGNORE_SERVER_IO_ERROR=1` (never writing credentials to `$GITHUB_ENV` or logs), stopping the server and printing hit-rate stats via `sccache --stop-server` at job end. If the endpoint is unset, `sccache` is absent, or `sccache --start-server` fails, the helper logs a notice/warning and continues cleanly without `sccache`.

A companion workflow (`.forgejo/workflows/cache-warm.yml`,
kept in sync with `ci.yml` by `scripts/ci/test-cache-keys-match.sh`) runs compile-only warm jobs
(`warm-lint`, `warm-build`, `warm-test`, `warm-docker`, and 2-target `warm-cross-windows`) on
`main` pushes that touch dependency, toolchain, or CI-infrastructure inputs (`Cargo.toml`,
`Cargo.lock`, `crates/*/Cargo.toml`, `rust-toolchain.toml`, `third_party/**`, Windows SDK
inputs, CI Dockerfiles, or the workflows themselves) — excluding ordinary Rust source edits that
are already warmed during PR/MQ runs via WebDAV `sccache`.

### End-to-end scripts in CI

Every `scripts/e2e*.sh` runs in the `e2e` / `e2e (gui)` jobs for affected groups on pull requests
and merge-queue branches (`forgejo-mq/**`) — ensuring up-to-date PRs merged via `forgejo-mq`'s
fast-path are still gated by `e2e` — and unconditionally (full unfiltered `e2e`) on the nightly
`main` schedule and manual `workflow_dispatch`. The job is a matrix of groups; which script belongs to which
group is `scripts/ci/e2e-groups.txt`:

| group | needs | scripts |
|---|---|---|
| `gui` | nothing (own fake devices and servers) | `e2e-autolock.sh`, `e2e-shell-integration.sh`, `e2e-tmux.sh`, `e2e-update.sh`, `e2e-keychain-wait.sh`, `e2e-bindings.sh`, `e2e-mcp-bridge.sh`, `e2e-ai-mcp.sh`, `e2e.sh`, `e2e-serial.sh`, `e2e-flight-recorder.sh` |
| `ssh-1` | SSH fixture | `e2e-batch.sh`, `e2e-x11.sh`, `e2e-focus.sh`, `e2e-secrets.sh`, `e2e-external-passwords.sh` |
| `ssh-2` | SSH fixture | `e2e-sftp-browser.sh`, `e2e-app.sh`, `e2e-panes.sh`, `e2e-paths.sh`, `e2e-ssh.sh` |
| `mixed` | telnet fixture (`e2e-telnet.sh`, `e2e-logging.sh`), both (`e2e-deep-links.sh`) or SSH (`e2e-quick-commands.sh`, `e2e-secrets-offers.sh`, `e2e-multi-runner.sh`) or the resilient fixture (`e2e-resilient.sh`) | `e2e-quick-commands.sh`, `e2e-logging.sh`, `e2e-telnet.sh`, `e2e-deep-links.sh`, `e2e-secrets-offers.sh`, `e2e-multi-runner.sh`, `e2e-resilient.sh` |

**Adding a script**: create `scripts/e2e-<name>.sh` and add one line `<group> e2e-<name>.sh` to
`scripts/ci/e2e-groups.txt`. A script listed nowhere (or twice, or a group the workflow does not
have) fails every `e2e` job at its first step (`scripts/ci/e2e-run.sh check`), so a new script cannot
be forgotten. Keep each group under about 25 minutes; a new group is one line in the workflow's
matrix. A script that cannot run in CI goes on a line `excluded <script> <reason>`; none is
excluded today.

**How a script counts as passed** (`scripts/ci/e2e-run.sh`): it exits 0, prints at least one passing
check (`ok:` or `PASS`: a script that prints nothing fails), prints no line starting with `FAIL` and no
line starting with `skip` (a case that did not run must not look like a pass). Expected skips are
listed as `allow-skip` lines (none today: the CI image pre-bakes PowerShell 7.7.0, with
`scripts/ci/install-pwsh.sh` as a fallback in `gui` if `pwsh` is missing, pinned by the sha256 GitHub
publishes for the release asset, so the pwsh part of `test-shell-snippets.sh` runs; the Windows runs
stay in `pwsh_snippet.rs`). Every script of a group runs even after one failed; in CI, `E2E_JOBS=5`
runs up to five scripts concurrently per group (staggered by 2 seconds to reduce Xvfb display-picking
races, with non-interleaved grouped logs printed as each script finishes). Every Xvfb a script in
`scripts/` starts runs with `-noreset` (`scripts/ci/test-xvfb-noreset.sh` checks it). To avoid redundant work in
CI, `e2e-run.sh` exports `NEKOTERM_E2E_DEFER_PNG=1` (visual-review `shot` calls keep raw `.xwd` dumps
and only batch-encode them to `.png` via `scripts/xwd2png.py --batch` if the script fails, deleting
them on pass; pixel-asserted screenshots always use `shot_png` immediately), `NEKOTERM_XINPUT_TYPE_DELAY=0.01`,
`NEKOTERM_XINPUT_KEY_DELAY=0.02`, and (for fixture groups) `NEKOTERM_FIXTURE_MODERN_ONLY=1` so SSH
E2E scripts spin up only `bastion` on port 2201 with ed25519 keys (`e2e-ssh.sh` opts back into the
full fixture for keyboard-interactive and multi-prompt ports). `e2e-run.sh` also
refuses a `target/release/nekoterm` whose `--version` says
"test hooks", and stops starting scripts after 30 minutes (`E2E_GROUP_BUDGET`): the rest are listed as
"NOT RUN" and fail the group. On failure the job uploads the numbered screenshots and the logs
(`*.png`, `*.log`) of `target/e2e-out/` as an artifact named `e2e-<group>`; data directories, databases,
vault files and keys are deleted first.

**Where it runs**: the GUI needs the Debian 13 container (Ubuntu 22.04's Mesa gives black
screenshots); the fixtures need a container runtime. The fixture groups run in the Debian 13 container
on the `docker-socket` runner: the runner mounts the host's podman socket into the job container, so
`docker-cli` from Debian works against it, and the existing wrappers (`docker-publish-all.sh`,
`forward-ports.sh`) bring published ports to the job's `127.0.0.1`. The `gui` group runs in the
dedicated `e2e-gui` job on `ubuntu-latest` in the same container image. Every group downloads the
`ci-test` `nekoterm` (and `nekoterm-seed-tests`) built once by `build` instead of compiling `nekoterm`
again; `e2e (gui)` depends on `build` and `build-update-hooks` (which always runs whenever
`e2e_gui == 'true'`, using the `trixie-update-hooks-v7-` cache) and unconditionally downloads
`nekoterm-update-hooks-bin` with zero cache restore or compilation.

**Seeded profiles and the What's new tab.** The app opens a What's new tab by itself when the profile
already existed (a settings row or a bookmark) and no version is stored (`docs/features/updates.md`).
A seeded throwaway profile is such a profile, and `CHANGES.md` has a section for the version being
built from the release commit on, so an unstamped seed would open an extra tab at the first start and
shift tab positions and focus in every script. Every `nekoterm-seed` helper therefore stamps
`last_run_version` with the version of `crates/nekoterm/Cargo.toml` when it opens the profile (a
seeded profile stands for one that was used before). A script that writes a profile by other means
before its first start must stamp it too. `scripts/e2e-update.sh` section W starts without the stamp
on purpose and checks the fresh install (nothing), a profile from rc.2 (the tab once, then never) and
an older stored version (again).

**Fixtures**: names carry the id from `scripts/ci/fixture-id.sh` (run, attempt, job and the group
through `NEKOTERM_CI_MATRIX`), so concurrent runs on one host never share a container. When
`E2E_JOBS > 1`, the wrapper pre-builds the fixture images once before starting workers and assigns
each concurrent script slot its own derived fixture id (`-s<slot>-<hash>`), while keeping the
per-run image tags (`NEKOTERM_FIXTURE_IMAGE`, `NEKOTERM_TELNET_IMAGE`). It removes both the base and
all worker-slot containers, networks and volumes before and after each script's slot and in a final
step that runs even when the job failed. A job that is cancelled hard can still leave containers on the
runner host (as the `docker` job can).

**Differences from a desktop that mattered** (fixed in the scripts, no check weakened): CI runs as
root, so root's write access ignores a read-only folder (`e2e-sftp-browser.sh` runs without
`CAP_DAC_OVERRIDE`, see `drop-dac` in the list) and `sudo` never asks root for a password
(`scripts/ci/shims/sudo` stands in, so the "sudo prompt is not logged" case of `e2e-logging.sh` runs
instead of skipping); the window fonts are Debian's DejaVu, so text wraps differently (`e2e-app.sh`
finds the review box's tick box in the screenshot instead of clicking a fixed row); software-rendered
floods take longer (`e2e-logging.sh` waits for the flood to reach the log).
