# Scrub 3: Low findings no stream fixed

- Session: Windows
- Branch: `docs/scrub3-followups`
- State: in progress
- Started: 2026-12-20
- Replaces: new
- Follows: none
- PR: (not opened yet)

Scrub 3 of 2026-12-19 and 2026-12-20 found 56 new problems. Ten fix streams cover every High and Medium one. This
file lists the Low findings below the cut line of the ranked list that no stream fixed, one row each. None of them
shares files with a stream. Finding detail (trigger, evidence, fix idea, regression test) is in the scrub 3 findings
files, kept outside the repository. Every row is "not started".

The round 2 backlog rows that the re-check found still open stay in `docs-scrub2-followups.md` (the rows closed by
scrub 3 are marked there); they are not repeated here.

| ID | Sev | Problem | Where | State |
|---|---|---|---|---|
| A1b-1 | Low | Back in the "Move tab to window" list goes to the tab menu's top, skipping a level. | `root/tab_menu.rs` (`BACK_ID`, `open_tab_menu`) | not started |
| A1b-2 | Low | A crash report keeps up to 80 characters of a run-time message that has no ": ". | `crash_report.rs` (`kept_message`) | not started |
| A1b-3 | Low | Sync keeps a deleted password deleted, with no way to ask for it back. | `nekoterm-store/src/sync.rs`, `sync_ui.rs` | not started |
| A1b-4 | Low | A toolbar saved before the default names changed keeps the old button names. | `nekoterm-store/src/toolbar.rs` (`default_items`) | not started |
| B4-4 | Low | Edit and retry asks host, port and user again and does not update the bookmark (8 steps, could be 4). | `disconnect.rs`, `banner.rs`, `conn_mode.rs` | not started |
| B4-6 | Low | Two near-identical finder windows (hosts, containers) and two key windows (keys, key generator). | `host_discovery_ui.rs`, `containers_ui.rs`, `keygen_ui.rs`, `keys_ui.rs` | not started |
| B4-8 | Low | Keepalive, connect timeout and reconnect live in different places for SSH and telnet; placeholders do not show the inherited value; no per-bookmark auto reconnect for SSH. | `editor/mod.rs`, `editor/stream_ui.rs`, `settings_ui.rs` | not started |
| B5-1 | Low | Theme: pick, Apply, Close is 4 steps and the Welcome tab shows no preview. | `settings_ui/theme_pick.rs` | not started |
| B5-3 | Low | Shorter-path proposals for the costliest tasks (no new defect). | see each line in the findings file | not started |
| B3-15 | Low | Copy on Ctrl+C on Windows when a selection exists (a decision for the owner, not a bug). | `term_menu.rs` | not started |
| F12 | - | The palette has no "New quick command" (the round 2 row assumed one). | `docs-scrub2-followups.md` row F12 | not started |

## Follow-ups

- Stream 8 (`fix/scrub3-words`) did not change the `--profile` option, `already running for this profile` (a log line the
  end-to-end script `e2e-paths.sh` matches) or the single-instance messages in `nekoterm-ipc`.
