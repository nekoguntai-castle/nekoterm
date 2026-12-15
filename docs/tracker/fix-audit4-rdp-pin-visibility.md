# Implicit-state audit 4 item 11: RDP pins visible and manageable

- Session: Windows
- Branch: `fix/audit4-rdp-pin-visibility`
- State: in review
- Started: 2026-12-14
- Replaces: new
- Follows: [fix-audit4-rdp-trust-cas](fix-audit4-rdp-trust-cas.md)
- PR: (not opened yet)

Findings C3, C4, C5. The owner decided that pins are managed from a Settings list and that editing or
deleting a bookmark leaves its pin alone.

- C3: the RDP session start reports what the pin store said as an event, `RemoteDesktopEvent::CertPin(PinStatus)`
  (`FirstUse(fp)` or `Matched(fp)`), once after the TLS handshake and before `Connected`. The verifier notes
  a match (`matched` slot); `settle_pin` writes a first use and returns the status. The view shows
  "Certificate pinned for host:port: SHA256:..." once on a first use, and the TLS chip reads "Pinned
  certificate" with the fingerprint in its tooltip (`Unverified TLS` only until the store has answered).
- C4: Settings, Security, "Pinned RDP certificates": one row per stored entry (host:port, shortened
  fingerprint, full one on hover and Copy) with Forget. Forget is `rdp_pins::forget_in_store`: a guarded
  compare and remove of that exact stored item. A damaged entry is a row too. A pin that cannot be read is
  its own core error and banner reason (`PinUnreadable` / `Reason::RdpPinDamaged`, "Stored certificate pin is
  damaged"), whose first button opens the list. The full-list and damaged-pin errors name the list.
- C5: the pin key drops one trailing dot and the brackets of an IPv6 literal (and is lower-cased, as
  before); records stored before that still match because the stored token is normalised on read. The
  editor hint and docs say the pin is for the host name as typed.

Tests: core `first_use_reports_the_pinned_fingerprint`, `an_unreadable_pin_surfaces_as_pin_unreadable`,
`a_matching_pin_is_noted_for_the_session`; app `trailing_dot_and_brackets_share_the_pin` (red before the key
was normalised), `forget_removes_only_that_record`, `the_list_shows_damaged_entries_and_can_forget_them`,
`forget_in_the_store_is_guarded_and_keeps_the_rest`, `damaged_pin_maps_to_its_own_reason`,
`the_first_use_notice_and_the_tls_chip_name_the_pin`. Not covered: no gpui test of the notice, the chip or
the Settings rows (none written; they would be Linux-only); the root arm that opens Settings from the
banner button is not tested.

Review fixes: the pin report is sent right after the pin store answers (before CredSSP), so a wrong
password on the first try keeps the first-use notice (`settle_and_report`; no TLS server fixture exists, so
the test checks that function's contract and the refusal mapping, not that `run_session` calls it before CredSSP; that ordering is by inspection only). Old-form and new-form records for one host with
the same fingerprint are one pin; with different ones they are named "two different pins" (not damaged), the
list marks both rows and Forget repairs it (`PinRow::conflict`). A refused first pin (full list) is
`PinUnreadable`, so the banner button opens the list. The chip tooltip says the pin is the one the session
started with.

## Follow-ups

- A settings row that is not valid JSON, or a pins value that is not a list, cannot be shown or forgotten
  from the list (the guarded write refuses it); the list shows the error naming itself. It needs a
  "reset the list" action.
- Two pins that differ only by name form (short name, full name, IP) stay separate by design.
