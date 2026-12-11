# Formal verification phase 2: in-band transfers (ZMODEM, XMODEM/YMODEM, trzsz)

- Session: Windows
- Branch: `verify/inband-model`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: `verify-pool-tla-pilot.md`

Model-based tests that run sender against receiver for every protocol over a pipe that drops,
duplicates, corrupts and splits bytes in virtual time (`inband/model_tests.rs`), and randomized and
mutated input fed to every decoder (`inband/decode_props.rs`: no panic, bounded memory, termination).
Test-only; no product change. Stable Rust, no cargo-fuzz.

## Follow-ups

Each is an ignored test in `inband/model_tests.rs` that fails today.

- ZMODEM: after one lost ZSKIP reply, a file the user chose to skip is received in full, and a
  refused file is counted twice.
- XMODEM-CRC: after a garbled frame the receiver stays misaligned and NAKs until it gives up.
- XMODEM: two 0x18 data bytes seen while hunting for a frame start end the transfer as a cancel.
- YMODEM: one lost or damaged reply to a file's last EOT ends the batch; later files are lost.
- YMODEM: a short closing header leaves the receiver stalled until its timer.
- YMODEM: one `C` prompt flipped to `G` switches the sender to streaming and the batch stalls.
- YMODEM: the sender accepts an empty name, which ends the batch.
