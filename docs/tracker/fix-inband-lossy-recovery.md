# In-band transfers: recover from lost and damaged bytes (fixes found by the model tests)

- Session: Windows
- Branch: `fix/inband-lossy-recovery`
- State: in review
- Started: 2026-12-11
- Replaces: new
- Follows: `verify-inband-model.md`

Fixes the seven bugs that the ignored `bug_*` tests of `verify/inband-model` showed. Each test is
un-ignored under a name that says what now holds, and failed before its fix.

- ZMODEM (`zmodem.rs`): the receiver remembers the whole raw ZFILE information subpacket (name,
  size, lsz's files and bytes left) of the last file answered with ZSKIP and answers a repeated
  ZFILE with the same bytes with ZSKIP again, with no new events; another file with the same name
  and size is offered as usual. The sender keeps the subpacket it first sent, so a repeat is byte
  for byte the same. A file the
  user skipped stays skipped, and a refused file is counted once.
- XMODEM receiver (`xmodem.rs`): after a damaged frame it discards input until the line has been
  quiet for 300 ms, then NAKs (as lrz and rz purge the line); a line that never goes quiet gets the
  NAK after 3 s anyway. Two or more CAN that are the very first bytes after our ACK, prompt or NAK are a
  cancel at once, whatever follows (bootloaders send CAN CAN and then text); a run that does not
  start the input (for example after a frame that stopped coming) counts as hunting. While hunting through data after
  damage a run of CAN is a cancel only after 250 ms of silence, or at once for five or more
  followed by a backspace. 0x04 data met after 16 hunted bytes is not an EOT; the count starts over
  with every prompt or NAK we send, and does not apply before any frame start was heard (an `sx`
  banner, then the EOT of an empty file). The fall back to checksum mode needs that no frame start
  was heard, or that frames one byte short of a CRC frame came three times in a row; after a
  fall back, a frame that is whole as CRC-16 (one byte longer) switches back to CRC and is taken. The "EOT
  repeated, our ACK was lost" memory ends after 30 s (lsz repeats its EOT every 10 s) or at the
  first other byte.
- YMODEM sender: a `C` or `G` while waiting for the answer to the last EOT counts as the ACK only
  for a file with data, once a NAK was seen or after one resend; a `C` after the closing header
  sends that header again only if it ends the read and no text follows within 200 ms (a shell
  prompt such as `C:\>` is text for the terminal); streaming (G) is decided by the first prompt
  only; an empty name or a NUL in a name is refused at once (and cancels the receiver); two NAKs to
  an EOT in the same read, or within 50 ms when the EOT was not repeated on a timer or by a second
  NAK in between, count as one (the receiver's prompt timer next to its answer); other NAKs are
  each answered; a NAK that comes
  before the ACK in the same read is skipped (the last ACK position is found once per read).
- YMODEM receiver: a repeated EOT for the file just stored gets ACK and the prompt again.

The model test no longer excuses the fixed issues. Over 600 cases per test: ZMODEM, XMODEM,
YMODEM-G and trzsz 0 excused, YMODEM 5 (0.8%); the cap is 2%, with no allowance for a single case. The ZMODEM result-count allowance for
repeated refusals is gone (the count must match exactly).

Not run here: the Docker reference tests against lrzsz and trzsz (`tests/inband_interop.rs` passes
without Docker only for its non-Docker parts).

Known limits of the sender's guard against shell text:

- A `C` or `G` that arrives in a read of its own and is followed by the rest of a prompt more than
  200 ms later is taken as a request and the closing header is sent again (once, within the retry
  limit).
- A `C` held for that quiet time is dropped when an ACK or NAK arrives first (the ACK or NAK is
  handled instead).
- The receiver cannot tell data that starts with two 0x18 bytes right after our prompt (a frame that
  lost its SOH, block numbers and first bytes) from a cancel.

## Follow-ups

Excused in `check()` in `inband/model_tests.rs` (YMODEM, several faults in one batch; no single-fault
test yet). Each excuse also needs a minimum number of applied faults (the cause check), so a
failure after fewer faults is a bug:

- the sender gives up after three lost or unanswered EOTs in a row (3 of 600 cases, needs 3 faults;
  the cap of two repeats protects a shell when the receiver is gone);
- NAKs and resends of both sides crossing and feeding each other (1 of 600, needs 6 faults);
- both sides stalled (1 of 600, needs 6 faults; seen with 12).
