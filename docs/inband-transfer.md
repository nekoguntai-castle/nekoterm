# In-band file transfer: design notes

Engine: `crates/nekoterm-core/src/inband/` (cargo feature `inband`). User-facing description and the
wiring example: the core README, section "In-band file transfer". This file records the decisions behind
it and what is and is not verified.

## Shape

```
SessionEvent::Data --> Detector --> ordinary output (same Bytes, no copy) --> GUI
                          |
                          +--> trigger --> Offered --(accept)--> Machine <--> session.write
                                                      (decline)--> held bytes shown as ordinary output
```

* `Machine` is sans-IO: `input`, `tick` (timers, driven by `deadline()`), `pump` (senders produce one burst of
  at most 64 KiB), `control`. It never blocks and owns no thread; the driver in `driver.rs` is the only async
  code. Every protocol is tested without a clock or a socket through `testkit::Sim` (two machines, a virtual
  clock, any chunking, injected faults).
* Exactly one final event per transfer (`Finished`, `Cancelled`, `Failed`); a session that ends under a transfer
  turns it into `Failed(SessionEnded)` before the session's `End` event is forwarded.
* The driver reads the session through the original bounded channel (backpressure to the session's reader) and
  writes through a separate task, so two sides that both write cannot deadlock on full buffers.

## Decisions

* **Offer first.** A signature is only a claim by the remote. Nothing is sent and nothing is created until the
  caller accepts. Declining without aborting the remote returns the held bytes as ordinary output.
* **Names are refused or reduced, never trusted** (`names.rs`); the sink never sees a separator or `..`. trzsz
  directory paths that try to leave the destination fail the whole transfer.
* **Sinks receive into a temporary file only they create, and publish with `link`** (atomic, fails if the name exists);
  overwriting needs `Collision::Overwrite`. The temporary file has a random name with a marker
  (`.nekoterm-recv-<random>.part`) and is opened with `create_new`: an existing file of any name, `<name>.part` included, is never
  touched (a first version received into `<name>.part` and truncated, resumed into and removed a user's file of that name).
  **There is no receive-side resume** in version 1 (same reasoning as SFTP: a risky mode is removed, not patched): every received
  file starts from zero, the receiver never reports an existing file's length to the remote, and a cut or failed transfer removes
  its temporary file. Sending still starts where the remote asks (ZRPOS, ZCRECOV via `FileMeta::resume`): that is the protocol.
  A crash or power cut can still leave a temporary file. When the destination folder of a receive offer or a manual receive holds any, the banner says so (read once per folder, off the UI thread, `InbandPaneState::leftovers_*`) and offers **Remove**; the list (`list_removable_leftovers`) leaves out the temporary file of every transfer running in this process (`DirSink` registers its file while it lives, by its random name) and any file written to in the last 10 minutes (another process may be receiving into it), and the read is for one offer or picker only (the next one reads the folder again). Remove checks the same rules again for each file, removes only regular files directly in that folder with a temporary name, never a link or directory (`remove_leftover_temp_files`), counts a file that is already gone apart from one that could not be removed, and says how many went. Nothing is removed without that click.
* **Dotfiles and directories are opt-in.** `DirSink` refuses names with a leading dot (`HiddenNames::Refuse`, or prefix them),
  refuses directories unless `allow_directories(true)`, and never merges a received tree into an existing directory (the top-level
  directory is created exclusively; `Rename` picks `name (1)`, `Skip`/`Overwrite` refuse). trzsz says a batch carries directories
  only after the accept: `TransferEvent::CarriesDirectories` lets a UI stop it.
* **Offers have ids; controls name them.** Every event carries the id of its offer or transfer; a control with another id, or one
  that does not apply to the state (accept while running, start while an offer is pending), changes nothing and gets
  `InbandEvent::ControlIgnored`. A timeout is `OfferExpired`, not a cancel by the user.
* **An offer storm is bounded.** Detection is suppressed after a decline or timeout (for the held rest and for a quiet period without
  signatures), offers are rate limited, and detection can be paused per session: output is never held for more than one offer
  timeout per burst. The quiet period lasts until `quiet_after_decline` (5 s) passes with no signature: each signature in it is shown
  as output and starts the period again. The first one in a period puts one notice in the pane ("... No offer is made until 5 s pass
  with no transfer starting; then start it again to be asked."), so the raw bytes are explained. A signature dropped only by the rate
  limit (within `min_offer_interval`, 2 s, of the last offer, outside a quiet period) is shown as output with no notice: that limit is
  for repeats sent faster than anyone could answer (a storm), where one notice per repeat would be noise and the offer just made
  is already on screen.
* **Errors shrink ZMODEM subpackets.** After a ZRPOS the sender halves its subpacket (down to 128 bytes), goes
  stop-and-wait for four subpackets and grows again; this keeps a damaged pipe from amplifying traffic 60-fold
  (measured in the lossy tests before the change). A ZRPOS restart also drops what the driver still has queued (stale data
  that looks like header starts to the receiver, each costing it an error), and a repeat of the same ZRPOS within 400 ms of the
  restart is the receiver's reaction to data that was already in flight: it is ignored, so it neither halves the subpacket again
  nor restarts the stream again.
* **Garbage is not progress.** Bad ZMODEM headers do not refresh the stall timer; a run of more than `max_retries` ends the
  transfer. The driver's queue of replies is capped at 1 MiB (the transfer fails with `Stalled` when the remote never reads).
* **After an abort the driver drops protocol leftovers** up to the last byte only a protocol writes (control
  characters other than the usual text ones, bit 7, ZDLE, XON/XOFF) and holds what follows (the remote's own
  message, the prompt) until the line has been quiet for 250 ms; more protocol bytes in the meantime discard it, because it
  was binary data that looked like text (ending the drain at the first text-looking tail let the rest of a still running
  tool's stream reach the terminal: `trzsz_directories_and_cancel` failed about 1 in 50 under load). Fallback: after 3 s the
  drain ends whatever arrives. A real `sz` echoes our CAN sequence back and prints its prompt in the same read, which is why
  the cut is per byte, not per chunk.
* **The last EOT of an XMODEM file (and the closing header of a YMODEM batch) is never repeated on a clean pipe.**
  lrz's `rx` and `rb` were seen to exit about a second after it without answering, and an EOT that reaches a shell
  is Ctrl-D (the shell logs out). Text where the answer was due ends the transfer and goes to the
  terminal (the sender used to swallow the prompt as a non-answer); silence ends it at `retry_timeout`. Both end as
  `Finished { confirmed: false }`: every block was acknowledged, but nobody confirmed the end, and a UI must not show that as
  plain success. A sender started with `start()` waits for the receiver's first `C`/NAK; it never types a block before the
  remote tool asked for it. On a pipe that can lose bytes the EOT is repeated, at most twice.
* **ZMODEM data CRC after a HEX header** (ZSINIT when the sender escapes control characters) is not stated by the
  header; real senders use CRC-16 there although the receiver announced CRC-32, so either width is accepted.

## What each test layer covers

| layer | where | needs |
| --- | --- | --- |
| frames, CRC vectors, escaping, chunk independence, hostile scripts | `src/inband/*` unit tests | nothing |
| detector against every split point of every signature, near misses | `src/inband/detect.rs` | nothing |
| driver: offer, accept, decline, cancel, session end, flood | `tests/inband_driver.rs` | nothing |
| driver regressions from the review: lost output, ids, ignored controls, storms, ordering, link loss, a remote that never reads | `tests/inband_regress.rs` | nothing |
| the filesystem sink against files that are already there, hidden names, directories | `tests/inband_sink.rs` | nothing |
| every decoder against mutated recordings and random bytes (fixed seeds), garbage headers | `tests/inband_fuzz.rs` | nothing |
| randomised faults with a hash checker and a terminal-returns check | `tests/inband_random.rs` | nothing |
| real tools over a PTY and over SSH | `tests/inband_interop.rs` | Docker (`inband-fixture.sh`) |
| trzsz reference tools over pipes | `trzsz.rs` `#[ignore]` tests | Docker |
| numbers | `tests/inband_bench.rs`, `tests/fixture/inband/ref_bench.py` | Docker for the real tools |

## Not verified

* Windows: it compiles for both Windows targets (see the PR); nothing was run there.
* Real serial lines and real telnet servers: telnet binary mode is mapped to `PipeProps` by a unit-tested function,
  but no ZMODEM transfer was run over a telnet or serial session.
* Other implementations: only lrzsz 0.12.21rc and the Python trzsz 1.1.7 tools were exercised. Other ZMODEM,
  XMODEM or YMODEM implementations, and the Go and JavaScript trzsz tools, are untested. YMODEM-G has no real
  counterpart in lrzsz; it is tested against its own sender only.
* A remote that sends valid data very slowly is never stopped by the engine; the caller's cancel is the bound.
