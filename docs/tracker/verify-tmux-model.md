# Formal verification target 6: the tmux control-mode client

- Session: Windows
- Branch: `verify/tmux-model`
- State: in progress
- Started: 2026-12-11
- Replaces: new
- Follows: `verify-inband-model.md`

Model-based test of `TmuxClient` against a fake tmux server (`tmux_cc/tests/model.rs`: replies with
right numbering and flags, interleaved notifications, random chunking, faults; a reference model
for events, phase, command queue and tracked state), randomized decoder properties for the parser
and the layout parser (`parser/tests/props.rs`, `layout/tests/props.rs`) and cargo-fuzz targets
(`fuzz/`, outside the workspace). Described in `specs/README.md`, last section. Stable Rust, test
code plus one product fix.

Run: `cargo test --release -p nekoterm-core --lib tmux_cc` (about 2 s). Replay with
`NEKOTERM_TMUX_MODEL_SEED=<case>`, scale with `NEKOTERM_TMUX_MODEL_CASES=<n>`. The default 1500
model cases run in 1.5 s (230,036 commands queued, 118,501 answered, 260,333 events, 116 MB of stream,
27,601 protocol errors, 1,340 exits, 108 aborts; the rest of the commands were queued into
attachments that ended); 5000 cases ran clean in 4.7 s. The test was checked by breaking the code on purpose: a reply
queue popped from the wrong end, and `%output` over 3000 bytes dropped, were both caught in the
first cases.

## Findings

- Confirmed, fixed: `prune_removed_paused_panes` built the set of every pane of every window on each
  `%layout-change` once any pane was paused. 30-byte layout lines cost 65 microseconds each (0.5 MB/s,
  a 100-fold amplification; 660 KB took 1.3 s, 16 MB would take half a minute of UI thread). Test
  `small_layout_changes_against_a_full_window_table_cost_time_in_proportion_to_their_size` failed first
  (0.5 MB/s, 400 times the no-pause baseline), then about 1 times after the fix (the test compares with the same flood without a paused pane, in the same process, setup not timed). Same results otherwise (model test, existing prune
  tests). The worst case that is left (a paused pane leaves a layout on every other line, so the
  other windows are searched) costs about 19 times the baseline (limit 60).
- Plausible, not changed (by design): a block whose `%end` has a different time, number or flags, or
  that never ends, is never closed; the client takes all that follows as its content (also `%exit`
  and ST) until 65,536 lines or 16 MiB, then aborts. Commands stay unanswered until then. A real
  tmux does not do this; it matters only for a damaged stream, where the app's end-of-stream handling
  has to end the session. The model test covers it as an excused case (about 9%, cap 15%).
- Plausible, not changed: the layout parser accepts a layout whose children do not fill the parent
  (`80x24,0,0{10x10,0,0,1,500x500,0,0,2}`). `convert_node` in `tmux_ui.rs` uses ratios of the child
  extents, so the result is a valid split; no wrong behaviour seen.
- Plausible, not changed: `%pause` of a 129th pane is not recorded in `TmuxState::paused_panes` (the
  event is still delivered; the app keeps its own set).
- Plausible, not changed: a `TmuxState` can hold up to 64 windows with two layout strings of 256 KiB
  each (32 MiB); bounded, not small.

## Not done

- No fuzz job in CI. `.forgejo/workflows/formal.yml` runs on a digest-pinned Linux image, but a
  fuzz job needs a pinned nightly toolchain and `cargo-fuzz` (or its sources) added to that image or
  downloaded in the job: a decision for the owner. Suggested job once decided: nightly schedule only,
  the same container image, `rustup toolchain install nightly-<date>` and `cargo install cargo-fuzz
  --version <pin> --locked` cached under `target/`, then `cd fuzz && cargo +nightly-<date> fuzz run
  <target> -- -max_total_time=180 -rss_limit_mb=2048` for `tmux_parser` and `tmux_layout`, uploading
  `fuzz/artifacts` on failure. The targets are written; they compile on stable against the public
  API (checked by running their bodies as tests) but were not built with libFuzzer.
- The app side of tmux is not modelled (see `specs/README.md`).

## Follow-ups

- Decide on the nightly fuzz job above.
- Seed corpora for the fuzz targets from the model test's streams.
