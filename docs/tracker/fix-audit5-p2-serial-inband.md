# Implicit-state audit 5 phase 2: serial and in-band

- Session: Windows
- Branch: `fix/audit5-p2-serial-inband`
- State: in review
- Started: 2026-12-16
- Replaces: new
- Follows: none
- PR: (not opened yet)

Plan items 12 and 13 of audit 5 (finding details in the audit's area F report), one commit each.

## Item 12: serial data bits and bar changes (F2, F3)

- F2: `PipeProps::of_session` read a serial line as 8-bit clean whatever its data bits. It now asks
  the session (`SerialSession::data_bits`) through `PipeProps::for_serial`: 5, 6 and 7 bits are not
  8-bit clean (ZMODEM escapes the high bit, trzsz does not use binary mode); control characters stay
  escaped on every serial line. A serial session the check cannot read is treated as cautious. The
  in-band offer shows a line ("This line is 7-bit, not 8-bit clean ...") when the line is not clean.
- F3: the tab's view owns `SerialOverrides` (baud, DTR, RTS), written only when the port accepted a
  change from the bar. A reconnect the user asks for opens the new session from the bookmark with
  the overrides laid over it; the bar shows "(changed)" after each value that differs from the
  bookmark. When the bookmark itself was edited (`target_changed`) the overrides are dropped.
- Tests: core `data_bits_below_eight_are_not_eight_bit_clean_for_in_band_transfers` (mock port, all
  four widths; failed on the unfixed code: Five gave `eight_bit` true); app
  `bar_changes_are_laid_over_the_saved_serial_settings` (pure) and
  `the_offer_names_a_line_that_is_not_eight_bit_clean`. The `(changed)` text, the carry through
  `start()` and the offer line are gpui code and were not run.

## Item 13: one outcome for strip and ledger, banners that stay (F4, F5)

- F4: `DoneState` carries `outcome` and `note` next to the tone; both the transfer strip
  (`inband_outcome`) and the ledger write read them, so a partly failed transfer (warning tone) is
  Failed in both (the strip said Completed). Constructors: `DoneState::new(tone, message)` derives
  the outcome from the tone, `with_outcome` overrides it (partial failure, a refused start, a
  cancel for folders, a skipped-only finish).
- F5: a Done state with an error or warning tone no longer auto-dismisses; it stays until dismissed
  and marks the pane and its tab (`inband_needs_you` in `Pane::needs_you`). Success and info still
  go after 8 s.
- Tests: `done_state_carries_one_outcome_and_note_for_strip_and_ledger` (table over every
  `summarize_finished` result; did not compile on the unfixed code, which had no outcome field),
  `every_ending_of_a_transfer_sets_the_outcome_with_the_tone`.
- Not covered: the attention mark on a background tab is gpui rendering, not run here; an error text
  for a completed transfer with a recovered file error is now empty (it was "Some files failed"
  only when a file failed).

## Follow-ups

- A cancel-by-remote still shows as Cancelled; whether a remote abort should be Failed is a separate decision.

## Review fixes

- Bar overrides are also dropped when any serial setting of the bookmark changed (`serial_bookmark_changed`) or when "Edit and retry" changes the port.
- A refused start while transferring is Failed; the table and state-machine tests drive it and the folder cancel through `apply_msg`.
- The ledger note no longer repeats the status ("Transfer cancelled" / "Transfer failed: " are left out) and a partial failure keeps the last file error.
- Esc dismisses a result banner when one is showing (Linux-only gpui test; Esc with no banner still reaches the shell). The 7-bit note also shows in the manual picker.
