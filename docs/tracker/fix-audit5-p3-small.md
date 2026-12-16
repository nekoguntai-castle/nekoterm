# Implicit-state audit 5 phase 3: small fixes

- Session: Windows
- Branch: `fix/audit5-p3-small`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (not opened yet)

One commit per finding. Failing-test-first evidence is in the report that came with the branch.

## Notes per finding

- A5: the file browser re-reads its bookmark's name each time it attaches (a rename in between
  shows in the kept-edit note and in a refused second edit at the next attach, not at once); a
  failed read keeps the known name.
  No test (store read off the UI thread).
- B6: no change. A bookmark layer cannot set `ui.window_opacity` (`validate_layer(Scope::Connection)`
  refuses it, test in `nekoterm-store` profiles), so `profile_see_through` already reads the only
  layer that can make tabs see-through.
- B7: no change. A forward the user stops is removed from the registry (`remove_with` erases the
  entry); only forwards stopped by the connection's end stay as `Stopped`, which is what
  `session_only_specs` is meant to report.
- B8: `Registry::relabel`, called from `EditManager::set_origin`, so another browser's refusal
  names the holder as it is called now. Unit test in `files::registry`.
- C4: `Loaded::ssh_config_error`; an unreadable `~/.ssh/config` (not a missing one) shows
  "SSH Config could not be read: ..." in the section. Unit test `ssh_config_read`. The section still
  refreshes only with the sidebar's reload (not changed).
- C5: the fleet card's labels say "this window" / "all windows"; tmux panes have a row
  (`fleet_rows`, `FleetSummary::tmux_panes`). Unit test.
- C6: the Notes card shows one toast per panel when typing or pasting was trimmed
  (`notes_trim_note`; a carriage return alone is not mentioned). Unit test.
- C7: the Startup layout hint says "could not be read" (`startup_layout_hint`), and the `+`
  menu's layout reload toasts a warning on a store error, once per distinct error across the
  windows (a good read clears it). Unit test for the hint.
- G4: `Settled::caveat` carries `AccentNotDisabled`; a `Caveat` global is shown under the effect
  row on the Background page (`settle_outcome`). Unit test.
- G10: the tint row no longer writes widgets while drawing: it queues the put-back with
  `cx.defer` (`tint_follow_due`). Unit test for the decision; the deferred run needs gpui.
- D10 is left for the sync branch, as agreed.

Overlap with other branches: none of the files named as in flight except `root.rs`
(one line in `fleet_summary` for C5) and `ssh_view.rs` (A5, outside the notice and
pool code).

## Follow-ups

- The SSH Config section still refreshes only when the sidebar reloads.
