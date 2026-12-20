# RDP license answer for xrdp 0.9, NLA-only wording, idle tab after wake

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
  user and machine name; PLATFORM_CHALLENGE -> PLATFORM_CHALLENGE_RESPONSE with MAC and hardware id). NEW_LICENSE,
  UPGRADE_LICENSE and the error alert end it: STATUS_VALID_CLIENT, or any code with ST_NO_TRANSITION, ends it;
  ST_TOTAL_ABORT is the named error "This server asks for RDP licensing that NekoTerm cannot complete";
  ST_RESET_PHASE_TO_START starts over; ST_RESEND_LAST_MESSAGE waits (as FreeRDP does). The server certificate may be
  proprietary or an X.509 chain (the key is read from the last certificate, then the one before it, as FreeRDP does).
  A PDU counts as licensing only with a valid preamble (known message type, version 2 or 3 (xrdp 0.9 sends 2), size within
  the body), so a Demand Active-like PDU whose length has bit 7 set is not taken for one. All server bytes go through
  a bounds-checked cursor; `fuzz/fuzz_targets/rdp_decoders.rs` has a license mode (`mode % 8 == 6`).
  New dependencies of the `remote-desktop` feature: `num-bigint` 0.4 (modular exponentiation for the RSA step; already
  in the lock file through other crates) and `sha1` (already used by `ssh`). MD5 and RC4 are the ones in `rdp/ntlm.rs`.
- **A3-8.** "NLA only" against a server that chose standard RDP says "This server does not offer NLA (it chose standard
  RDP). Use Auto or TLS only."
- **A1a-2.** The liveness reader failed a silence of 60 s even if the session loop had never sent its probe (the clock
  counted a sleep of the computer). The probe time is now shared through the `HeardClock`; the reader gives the loop
  15 s to ask (`PROBE_GRACE`), and gives a probe that is already older than the limit when the machine wakes one grace
  period too. It fails only when a probe that went out after the last byte stayed unanswered.

Tests: mock licensing server (xrdp 0.9.21 LICENSE_REQUEST layout, test RSA key from two Mersenne primes) in `rdp/mod.rs`
(`a3_1_*`), unit tests in `rdp/license.rs`, `a3_8_*`, and paused-clock tests in `liveness.rs`.

The key derivation is checked against a fixed vector computed with an independent implementation (PowerShell/.NET MD5 and
SHA-1 following MS-RDPELE 5.1.3 and FreeRDP's security.c); no published vector exists (MS-RDPELE has no numeric example and
FreeRDP's tests have none). xrdp ignores the content of the client's answer, so the platform challenge and a real Windows
license server are untested against real servers. The fuzz target was not run here (Linux and CI only); seeds for the
license mode are in `fuzz/seeds/rdp_decoders/` (a full synthetic request, and the 64 bytes captured of the xrdp 0.9.21
request).

## Follow-ups

- A real Windows server with a license server (platform challenge path) has not been tried.
