# In-band transfers: recover from lost and damaged bytes (fixes found by the model tests)

- Session: Windows
- Branch: `fix/inband-lossy-recovery`
- State: in review
- Started: 2026-12-11
- Replaces: new
- Follows: `verify-inband-model.md`

Fixes the seven bugs that the ignored `bug_*` tests of `verify/inband-model` showed. Each test is
un-ignored under a name that says what now holds, and failed before its fix.

- ZMODEM (`zmodem.rs`): the receiver remembers the raw name and size of the last file it answered
  with ZSKIP and answers a repeated ZFILE for it with ZSKIP again, with no new events. A file the
  user skipped stays skipped, and a refused file is counted once.
- XMODEM receiver (`xmodem.rs`): after a damaged frame it discards input until the line has been
  quiet for 300 ms, then NAKs (as lrz and rz purge the line). The fall back to checksum mode needs
  that no frame start was ever seen. A run of two CAN is a cancel after 250 ms of silence, a run of
  five or more at once when a backspace follows (what lrz and sz send); 0x18 data bytes met while
  hunting are no longer a cancel. 0x04 data met after 16 hunted bytes is not an EOT.
- YMODEM sender: a `C` or `G` while waiting for the answer to the last EOT counts as the ACK once a
  NAK was seen (or, for a file with data, after one resend); a `C` after the closing header sends
  that header again; streaming (G) is decided by the first prompt only; an empty name or a NUL in
  a name is refused at once (and cancels the receiver); two NAKs to an EOT within 50 ms count as
  one; a NAK that comes before the ACK in the same read is skipped.
- YMODEM receiver: a repeated EOT for the file just stored gets ACK and the prompt again.

The model test no longer excuses the fixed issues. Over 600 cases per test: ZMODEM, XMODEM,
YMODEM-G and trzsz 0 excused, YMODEM 5 (0.8%); the cap is 2%. The ZMODEM result-count allowance for
repeated refusals is gone (the count must match exactly).

Not run here: the Docker reference tests against lrzsz and trzsz (`tests/inband_interop.rs` passes
without Docker only for its non-Docker parts).

## Follow-ups

Excused in `check()` in `inband/model_tests.rs` (YMODEM, several faults in one batch; no single-fault
test yet):

- the sender gives up after three lost or unanswered EOTs in a row (3 of 600 cases; the cap of two
  repeats protects a shell when the receiver is gone);
- NAKs and resends of both sides crossing and feeding each other (1 of 600);
- both sides stalled after 12 faults (1 of 600).
