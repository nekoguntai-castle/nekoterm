# Implicit-state audit 4 item 4: RDP certificate trust as a compare and set

- Session: Windows
- Branch: `fix/audit4-rdp-trust-cas`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: none
- PR: (not opened yet)

Findings C1, C2, C6. "Trust the new certificate and reconnect" wrote the pin first, over whatever
was stored, with the unguarded settings update, then asked the root to reconnect.

What changed:

- `rdp_pins::replace_if(host, port, expected_old, new)` replaces `replace`: it writes only if the stored
  pin is still the one the Review showed (`Replaced::Done`), reports `Already` when the new certificate is
  the stored pin, and `Changed(current)` otherwise (nothing written). A damaged record or list is an error.
  `replace_if_in_store` runs it through `update_settings_guarded`, like `pin_if_absent` (C6).
- Trust writes nothing. It keeps a `TrustGrant` (host, port, old, new) in the view. `start` calls
  `rdp_pins::use_grant`, which writes the pin only when the connection starting is to the same host and
  port. A bookmark edited or synced to another host leaves the old pin and the "Certificate does not
  match" banner true (C2). One source of truth: the store; the grant is only intent.
- The grant has no timer. `start` takes it; every dead end drops it: opening the Review, opening the
  Edit form, Cancel at the password prompt, `reconnect_question_open` (the bookmark-changed question), and
  the root's `abort_auto_reconnect` (cancelled unlock, failed prepare), which now calls
  `reconnect_question_open` on a Remote Desktop pane.
- Opening the Review re-reads the pin (`rdp_pins::stored`, `review_state`): another tab's trust shows as
  the new "Trusted before", and if the shown certificate is already the pin the tab connects directly (C1).
  If `start` meets `Changed(Some(current))` it opens the Review again with the stored value; if the save
  fails the banner and Review stay reachable (phase set back to the changed-certificate reason).

Tests: `rdp_pins` unit tests `trust_refuses_when_the_pin_changed_since_the_review_opened`,
`the_review_shows_the_stored_pin_and_skips_itself_when_already_trusted`,
`trust_then_bookmark_host_changed_does_not_write_the_old_hosts_pin`,
`trust_with_a_corrupt_pins_row_writes_nothing`; gpui test
`a_trust_grant_is_written_only_for_the_reviewed_host_and_dies_with_the_attempt` (Linux only, not run on
Windows). Not covered: a truly unparseable settings row cannot be made from the app crate (the store's own
guarded-update tests cover the refusal); the root's `abort_auto_reconnect` arm is not tested.

## Follow-ups

- `replace_if` refuses a damaged record, where the old `replace` repaired it. A damaged pin therefore has
  no in-app repair until the Settings "Pinned RDP certificates" list with Forget (audit 4 plan item 11,
  finding C4).
