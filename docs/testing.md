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
requests and `forgejo-mq/**` pushes so only the jobs affected by the changed paths run (nightly
schedules and manual runs always run the full suite): `lint`
(format check and clippy), `build` (GUI binary compiled under `[profile.ci-test]` with
dependencies at `-O2` and workspace crates at `-O1`, and, when `e2e` runs, the UI-free
`crates/nekoterm-seed` `nekoterm-seed-tests` helper for `selftest` and `e2e`, whose
`nekoterm-core` feature set is kept aligned with `crates/nekoterm/Cargo.toml` by
`scripts/ci/test-seed-features-match.sh`), `build-update-hooks` (runs in parallel whenever
`rust_test` or `e2e (gui)` runs: executes `scripts/test-update-hooks.sh` in `target-update-hooks/`
under the `trixie-update-hooks-v7-` cache, builds `nekoterm --features update-test-hooks` with
the `--version` `"update test hooks"` control check under `[profile.ci-test]`, and uploads
`nekoterm-update-hooks-bin` when `e2e (gui)` will run), `test` (compiles
workspace tests once under `[profile.ci-unit]` — inheriting `[profile.ci-test]` with `nekoterm` at
`-O0` while `nekoterm-core`/`nekoterm-store` stay at `-O1` and third-party dependencies stay at
`-O2` — then runs compiled test binaries in parallel via
`scripts/ci/run-test-bins-parallel.sh`, doctests, and `scripts/ci/check-no-test-hooks.sh --check-features`
to verify via `cargo metadata` that default workspace features never enable `test-hooks` or
`update-test-hooks`), `cross-windows`
(compile and clippy for both Windows targets from Linux, see [windows-arm64.md](windows-arm64.md)),
`selftest` (headless GUI under Xvfb + lavapipe, uploads `result.json` and the screenshot),
`docker` (container runtime check; runs the SSH, telnet and in-band integration tests),
`e2e` (`ssh-1`, `ssh-2`, `mixed`), and `e2e (gui)` (dedicated `e2e-gui` job for `scripts/e2e*.sh`,
below). Caching jobs use two-level cache keys (dependency/toolchain/`third_party` hash plus a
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
(`2020-01-01T00:00:00Z`) on unchanged `third_party/*` crates as well as `crates/nekoterm-store` and
`crates/nekoterm-core` when the target cache's tree stamp matches so Cargo skips rebuilding
unchanged dependencies after checkout, and `scripts/ci/setup-ci-build-env.sh`, which configures
each Linux Rust build job:
- **Fast linker selection** (`--linker=fast`): selects `mold` (`-C link-arg=-fuse-ld=mold`) automatically once the rebuilt `nekoterm-ci-linux` image is published, falling back to `lld` (`-C link-arg=-fuse-ld=lld`) when `mold` is not installed (`lint` uses `--linker=none`). Note: the follow-up PR that pins the rebuilt `nekoterm-ci-linux` image digest with `mold` must bump the 4 linker-using cache key versions (`build`, `update-hooks`, `test`, `ssh`) in lockstep in both `.forgejo/workflows/ci.yml` and `.forgejo/workflows/cache-warm.yml`, because Cargo hashes `RUSTFLAGS` into dependency fingerprints and an unbumped exact hit on old `lld` caches would recompile dependencies on every PR without re-saving.
- **Optional shared `sccache` WebDAV cache**: when `vars.SCCACHE_WEBDAV_ENDPOINT` is configured (with optional `secrets.SCCACHE_WEBDAV_USERNAME` and `secrets.SCCACHE_WEBDAV_PASSWORD`, scoped only to the `Configure CI build environment` step so subsequent build/test processes never receive the credentials) and `sccache` is installed in the image, starts the `sccache` server and exports `RUSTC_WRAPPER=sccache`, `SCCACHE_IDLE_TIMEOUT=0`, and `SCCACHE_IGNORE_SERVER_IO_ERROR=1` (never writing credentials to `$GITHUB_ENV` or logs), stopping the server and printing hit-rate stats via `sccache --stop-server` at job end. If the endpoint is unset, `sccache` is absent, or `sccache --start-server` fails, the helper logs a notice/warning and continues cleanly without `sccache`.

A companion workflow (`.forgejo/workflows/cache-warm.yml`,
kept in sync with `ci.yml` by `scripts/ci/test-cache-keys-match.sh`) runs 6 compile-only warm jobs
(`warm-lint`, `warm-build`, `warm-build-update-hooks`, `warm-test`, `warm-docker`,
`warm-cross-windows`) on
`main` pushes that touch `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `third_party/*`,
`crates/nekoterm-core`, `crates/nekoterm-store`, Windows SDK
inputs (`scripts/ci/setup-xwin.sh`, `scripts/ci/xwin-sysroot.sha256`), or `cache-warm.yml` itself
so subsequent PRs land on warm caches (and warm the shared `sccache` backend when enabled).

### End-to-end scripts in CI

Every `scripts/e2e*.sh` runs in the `e2e` / `e2e (gui)` jobs for affected groups on pull requests
and merge-queue branches (`forgejo-mq/**`) — ensuring up-to-date PRs merged via `forgejo-mq`'s
fast-path are still gated by `e2e` — and unconditionally (full unfiltered `e2e`) on the nightly
`main` schedule and manual `workflow_dispatch`. The job is a matrix of groups; which script belongs to which
group is `scripts/ci/e2e-groups.txt`:

| group | needs | scripts |
|---|---|---|
| `gui` | nothing (own fake devices and servers) | `e2e-autolock.sh`, `e2e-shell-integration.sh`, `e2e-update.sh`, `e2e-keychain-wait.sh`, `e2e-bindings.sh`, `e2e.sh`, `e2e-serial.sh` |
| `ssh-1` | SSH fixture | `e2e-batch.sh`, `e2e-x11.sh`, `e2e-focus.sh`, `e2e-secrets.sh` |
| `ssh-2` | SSH fixture | `e2e-sftp-browser.sh`, `e2e-app.sh`, `e2e-panes.sh`, `e2e-paths.sh`, `e2e-ssh.sh` |
| `mixed` | telnet fixture (`e2e-telnet.sh`, `e2e-logging.sh`), both (`e2e-deep-links.sh`) or SSH (`e2e-quick-commands.sh`, `e2e-secrets-offers.sh`) | `e2e-quick-commands.sh`, `e2e-logging.sh`, `e2e-telnet.sh`, `e2e-deep-links.sh`, `e2e-secrets-offers.sh` |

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
races, with non-interleaved grouped logs printed as each script finishes). To avoid redundant work in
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
