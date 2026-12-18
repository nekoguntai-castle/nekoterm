# Nightly fuzzing of 13 cargo-fuzz targets in CI

- Session: Windows
- Branch: `ci/scrub2-fuzz-nightly`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (set when opened)

Owner decision D2 of scrub 2: fuzz in CI, about 10 minutes per target. This branch carries the 11 new targets from
scrub 2 stream A2 (`term_stream`, `shell_osc`, `deep_link`, `ssh_config`, `ppk_header`, `bookmark_import`,
`vnc_session`, `rdp_decoders`, `inband_machine`, `remote_names`, `files_names`; plus the two existing tmux ones) and
`.forgejo/workflows/fuzz.yml`:

- One matrix job per target, `fail-fast: false`. Nightly (11:00 UTC) and `workflow_dispatch`: 600 s per target. A pull
  request that changes `fuzz/` or the workflow: 60 s per target.
- Pinned stable compiler (`scripts/ci/setup-rust.sh`) with `RUSTC_BOOTSTRAP=1`, because the current nightly cannot
  compile `nekoterm-core` (finding A2-3). `cargo-fuzz` 0.13.2 installed with `--locked` and cached.
- Build cache keyed like the loom job; corpus cache per target, restored from the newest key and saved under a new key
  after each non-PR run. Crash inputs are uploaded on failure and `cargo fuzz fmt` prints the first one into the log.
- Docs: `fuzz/Cargo.toml` header and `specs/README.md` now give the stable + `RUSTC_BOOTSTRAP=1` commands (A2-3, docs
  part only; the compiler error in `ssh/agent_forward.rs` is not fixed).
- `ssh_config` target: scratch directory is now per process under `std::env::temp_dir()` (was a fixed `/tmp` path), and
  the `Include` filter also splits on `=` (`Include=/etc/*` passed the old filter as one relative word and would have
  read outside the scratch directory). The A2-1 (port 0) and A2-2 (Include reads any file) workarounds stay, with
  comments naming the findings; stream 6 fixes the product bugs.

Checked: every target builds and ran 60 s in a Linux container with the exact job commands (numbers in the report).
Not covered: the workflow itself has not run on Forgejo (YAML only reviewed against `formal.yml`); cache keys and the
`cargo-fuzz` cache path are unverified there. Targets that read GUI source files by path
(`cli.rs`, `files/model.rs`) are not in the PR path filter: a change to them can break the build until the next night.

## Follow-ups

- Add `fuzz/seeds/<target>/` with a regression input per fixed crash once A2-1 and A2-2 are fixed, and then let the
  `ssh_config` target allow `Include` outside the scratch directory.
- A parser-only `bookmark_import` target (the store makes it about 76 execs/s).
- Weekly `cargo fuzz cmin` if the corpus caches grow too large.
- Add `crates/nekoterm/src/cli.rs` and `files/model.rs` to the PR path filter if those targets break on main.

## Verification run (Linux container, aarch64, shared host under load)

The job's commands (stable 1.98.1, `RUSTC_BOOTSTRAP=1`, cargo-fuzz 0.13.2, `cargo fuzz build` then `cargo fuzz run` with
`-max_total_time=60 -rss_limit_mb=2048 -timeout=10 -max_len=16384`) ran for all 13 targets. Executions in about 61 s:
tmux_parser 106,486; tmux_layout 1,044,412; term_stream 152,193 and 137,876 (two reruns, see below); shell_osc 415,471;
deep_link 1,132,949; ssh_config 384,094; ppk_header 924,302; bookmark_import 81 (the store opens per input, and the host
was busy); vnc_session 250,611; rdp_decoders 791,617; inband_machine 616,744; remote_names 628,756; files_names 411,732.
No crash, out-of-memory or slow input in any run. One `term_stream` run reported a 10 s timeout on a 17-byte input while
the host load average was above 8; the input replays in 1 ms alone and two reruns were clean, so it is treated as a
stalled process on a busy host. If it recurs on CI with idle runners it is a real finding.
