# RDP licensing answer for xrdp 0.9, NLA-only wording, idle tab after wake

- Session: Windows
- Branch: `fix/scrub3-rdp-handshake`
- State: in review
- Started: 2026-12-20
- Replaces: new
- Follows: none
- PR: (set when opened)

Scrub 3 stream 2 (A3-1, A3-8, A1a-2; owner decision D11).

- **A3-1.** The RDP handshake skipped licensing PDUs while it waited for Demand Active and never answered, so xrdp 0.9
  (Debian 12, Ubuntu 22.04/24.04) sat waiting until the 15 s timeout. New `rdp/license.rs`: a pure state machine for the
  client side of MS-RDPELE (LICENSE_REQUEST -> NEW_LICENSE_REQUEST with client random, RSA-encrypted premaster secret,
  user and machine name; PLATFORM_CHALLENGE -> PLATFORM_CHALLENGE_RESPONSE with MAC and hardware id; NEW_LICENSE,
  UPGRADE_LICENSE and the error alert STATUS_VALID_CLIENT end it). The server certificate may be proprietary or an
  X.509 chain. Anything else ends with "This server asks for RDP licensing that NekoTerm cannot complete". All server
  bytes go through a bounds-checked cursor; `fuzz/fuzz_targets/rdp_decoders.rs` has a licensing mode (`mode % 8 == 6`).
  New dependencies of the `remote-desktop` feature: `num-bigint` 0.4 (modular exponentiation for the RSA step; already
  in the lock file through other crates) and `sha1` (already used by `ssh`). MD5 and RC4 are the ones in `rdp/ntlm.rs`.
- **A3-8.** "NLA only" against a server that chose standard RDP says "This server does not offer NLA (it chose standard
  RDP). Use Auto or TLS only."
- **A1a-2.** The liveness reader failed a silence of 60 s even if the session loop had never sent its probe (the clock
  counted a sleep of the computer). The probe time is now shared through the `HeardClock`; the reader gives the loop
  15 s to ask (`PROBE_GRACE`) and fails only when a probe that went out after the last byte stayed unanswered.

Tests: mock licensing server (xrdp 0.9.21 LICENSE_REQUEST layout, test RSA key from two Mersenne primes) in `rdp/mod.rs`
(`a3_1_*`), unit tests in `rdp/license.rs`, `a3_8_*`, and two paused-clock tests in `liveness.rs`.

Not covered: the key derivation is checked against the same code on the "server" side of the test, not against an
independent vector; xrdp ignores the content of the client's answer, so a real Windows licence server is untested.
The fuzz target was not run here (Linux and CI only); no seed file was added for the new mode.

## Follow-ups

- A seed input for the licensing mode of `rdp_decoders`.
