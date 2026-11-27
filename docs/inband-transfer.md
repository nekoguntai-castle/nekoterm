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
* **Sinks create `<name>.part` exclusively and rename with `link`** (atomic, fails if the name exists); overwriting
  needs `Collision::Overwrite`. A cut transfer keeps the partial; the next ZMODEM attempt resumes from it
  (`ZRPOS` with the sink's length). A sender asks the receiver to resume with `FileMeta::resume` (ZCRECOV).
* **Errors shrink ZMODEM subpackets.** After a ZRPOS the sender halves its subpacket (down to 128 bytes), goes
  stop-and-wait for four subpackets and grows again; this keeps a damaged pipe from amplifying traffic 60-fold
  (measured in the lossy tests before the change).
* **After an abort the driver drops protocol leftovers** up to the last byte only a protocol writes (control
  characters other than the usual text ones, bit 7, ZDLE, XON/XOFF) and shows what follows (the remote's own
  message, the prompt); at most 3 s, until 250 ms of quiet, or when text arrives. A real `sz` echoes our CAN
  sequence back and prints its prompt in the same read, which is why the cut is per byte, not per chunk.
* **The last EOT of an XMODEM file (and the closing header of a YMODEM batch) is never repeated on a clean pipe.**
  lrz's `rx` and `rb` were seen to exit about a second after it without answering, and an EOT that reaches a shell
  is Ctrl-D (the shell logs out). Text where the answer was due ends the transfer as complete and goes to the
  terminal (the sender used to swallow the prompt as a non-answer); silence ends it at `retry_timeout`. On a pipe
  that can lose bytes the EOT is repeated, at most twice.
* **ZMODEM data CRC after a HEX header** (ZSINIT when the sender escapes control characters) is not stated by the
  header; real senders use CRC-16 there although the receiver announced CRC-32, so either width is accepted.

## What each test layer covers

| layer | where | needs |
| --- | --- | --- |
| frames, CRC vectors, escaping, chunk independence, hostile scripts | `src/inband/*` unit tests | nothing |
| detector against every split point of every signature, near misses | `src/inband/detect.rs` | nothing |
| driver: offer, accept, decline, cancel, session end, flood | `tests/inband_driver.rs` | nothing |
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
