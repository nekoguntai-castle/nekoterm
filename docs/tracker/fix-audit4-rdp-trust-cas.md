# Implicit-state audit 4 item 4: RDP certificate trust as a compare and set

- Session: Windows
- Branch: `fix/audit4-rdp-trust-cas`
- State: in review
- Started: 2026-12-15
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
- Trust writes nothing. It keeps a `TrustGrant` (host, port, old, new, time) in the view. `start` calls
  `rdp_pins::use_grant`, which writes the pin only when the connection starting is to the same host and
  port and the grant is younger than `RECONNECT_WAIT` (the existing bound on a requested reconnect). So a
  bookmark edited or synced to another host, or an unlock that is cancelled, leaves the old pin and the
  "Certificate does not match" banner true (C2). One source of truth: the store; the grant is only intent.
- Opening the Review re-reads the pin (`rdp_pins::stored`, `review_state`): another tab's trust shows as
  the new "Trusted before", and if the shown certificate is already the pin the tab connects directly (C1).
  If `start` meets `Changed(Some(current))` it opens the Review again with the stored value.

Tests: `rdp_pins` unit tests `trust_refuses_when_the_pin_changed_since_the_review_opened`,
`the_review_shows_the_stored_pin_and_skips_itself_when_already_trusted`,
`trust_then_bookmark_host_changed_does_not_write_the_old_hosts_pin`,
`trust_with_a_corrupt_pins_row_writes_nothing`. Not covered: a truly unparseable settings row cannot be made
from the app crate (the store's own guarded-update tests cover the refusal); no gpui test (Linux-only,
not run here); the wiring in `start`/`reconnect_or_review` is not exercised by a test.

## Follow-ups

- A reconnect that goes through the password prompt for longer than `RECONNECT_WAIT` drops the grant; the
  user sees the changed-certificate banner again and trusts again.
