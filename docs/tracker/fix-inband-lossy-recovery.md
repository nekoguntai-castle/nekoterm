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
YMODEM-G and trzsz 0 excused, YMODEM 2 (0.3%; 5 of 3000); the cap is 2%, with no allowance for a single case. The ZMODEM result-count allowance for
repeated refusals is gone (the count must match exactly).

Not run here: the Docker reference tests against lrzsz and trzsz (`tests/inband_interop.rs` passes
without Docker only for its non-Docker parts).

Rare edge cases looked at in a later pass (tests that failed before are named in the code; the
rest stays as a known limit, with the cost of each option):

- XMODEM/YMODEM receiver: two or more CAN that are the first bytes after our prompt, ACK or NAK
  are no longer a cancel at once. They are one when text follows (`CAN_TEXT` = 8 bytes that are not NUL, SOH, STX or EOT; bytes
  from 0x80 up only while they form valid UTF-8, so localized messages cancel and binary does not), or the line is quiet for 250 ms; five or more followed by
  a backspace still cancel at once. A byte that is not text right after the run (frame data that
  lost its SOH, block numbers and first bytes and starts 0x18 0x18) means data. Cost: a cancel by
  a sender that sends only two to four CAN and then goes quiet ends 250 ms later than before.
  Left: a frame whose payload begins with 0x18 0x18 and then eight bytes that are all text-like
  (a rare frame of a rare loss).
- YMODEM sender: a `C` (or `G`) that is the whole of a read after the closing header waits until
  the header is 1.5 s old (and the line has been quiet for 200 ms) before it counts as the
  receiver asking for the header again. A receiver that dropped the header asks on its own timer
  (seconds); the first letter of a shell prompt comes at once, and its rest may be late. Cost: a
  header that really was dropped is sent again up to 1.3 s later than before (still before the
  retry limit and the 1 s grace). Left: a prompt whose rest comes later than 1.5 s.
- YMODEM sender: an ACK read together with the answer that made us write a header (a duplicated
  EOT answered twice with ACK and `C`) no longer counts as the ACK of that header; for the closing
  header it used to end the batch as confirmed before the receiver had seen it (3 faults).
- YMODEM sender: a NAK after the EOT (the receiver is there) starts the cap of two silent EOT
  repeats over, so EOTs lost three times in a row no longer end a file with data while the
  receiver keeps NAKing. Only a NAK within one retry time of our write counts, and the EOTs of one
  file are capped in all at `max_retries` (line noise that looks like a NAK on a serial console
  with no receiver cannot draw Ctrl-D into the shell without end). Two NAKs in separate reads
  within two retry times after an ACK that we took for the EOT's (a stale ACK) send the EOT again,
  once per file.

Known limits of the sender's guard against shell text:

- A `C` or `G` that arrives in a read of its own and is followed by the rest of a prompt more than
  1.5 s later is taken as a request and the closing header is sent again (once, within the retry
  limit).
- A `C` held for that quiet time is dropped when an ACK or NAK arrives first (the ACK or NAK is
  handled instead).
- The receiver cannot tell data that starts with 0x18 0x18 followed by eight bytes that are neither
  NUL, SOH, STX nor EOT, and valid UTF-8 where 0x80 or above, right after our prompt (a frame that lost its SOH, block numbers and first bytes) from a cancel.

## Follow-ups

Excused in `check()` in `inband/model_tests.rs` (YMODEM, several faults in one batch; no single-fault
test yet). Each excuse also needs a minimum number of applied faults (the cause check), so a
failure after fewer faults is a bug. A replay with `NEKOTERM_INBAND_MODEL_SEED` does not excuse, so
it shows the trace. 600 cases: 2 excused; 3000 cases: 5.

- The sender gives up after three lost EOTs in a row of an EMPTY file (cases 303, 1155, 1911; needs
  3 faults). For a file with data a NAK from the receiver counts as a sign of life, so this was
  closed there. For an empty file the receiver's repeated prompt is a `C` after the EOT, and a `C`
  cannot be told from the first letter of a shell prompt; a third EOT is Ctrl-D, which logs a shell
  out. Cost of closing it: a shell logged out when a receiver has left; cost of leaving it: a
  transfer of an empty file fails after three lost EOTs in a row (the receiver is told, nothing is
  corrupted).
- Two of the receiver's first prompts corrupted to `G` (cases 414, 1591; the model counts the `C` to `G` flips and needs two): the first prompt decides streaming, so the sender streams to a receiver that ACKs
  each block and either aborts on its NAK or ends with the receiver reporting a short file, or
  both stall. A sender that switched to ACK mode on ACKs for data blocks could recover; it would
  have to know which of the streamed blocks the receiver took, which needs numbers on the ACKs
  that XMODEM does not have. Not done.
- Removed: the "NAK and resend storm" excuse (was case 102): a duplicated ACK and prompt after a
  duplicated EOT made the sender take the second pair for the answers to its next header; fixed
  by the causality rule above. The "both sides stalled" excuse (case 414) was the `G` shape above.

CI flake (`inband_random`, seed 1797024679746, Ymodem upload, "the terminal did not come back"):
reproduced locally under load (8 parallel runs, about 1 in 25) and also with the code from before
this branch's fixes, so it is not from the new sender paths. A slow run is stopped by the user after
12 s; the remote's machine then still answers its backlog (ACKs, prompts), and the driver drops
text held behind such protocol bytes while draining, as designed. The test now sends its prompt
line again (every 2 s, 4 times) until the remote is quiet. Found on the way: the receiver wrote its
timer prompts and NAKs while a CAN run at a boundary was waiting for the quiet time; it writes
nothing now while `can_hold` is set (test `a_receiver_writes_nothing_while_a_cancel_is_pending`).
