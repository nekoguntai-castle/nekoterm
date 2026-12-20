# Fuzz fixes from scrub 3: seeds, bookmark parser target, long colour cap

- Session: Windows
- Branch: `test/scrub3-fuzz`
- State: in review
- Started: 2026-12-20
- Replaces: new
- Follows: `ci-scrub2-fuzz-nightly.md`
- PR: (set when opened)

Scrub 3 stream 9 (findings A4-1, A4-2, A6 note).

- A4-2: `ssh_config` seeds and a "port is never 0" check for the fixed port and `Include` bugs, a sparse file
  and a FIFO in the scratch directory so an `Include` that reads either hangs or runs out of memory; new target
  `bookmark_parse` (parser only, far faster than `bookmark_import`) in the `fuzz.yml` matrix with five seeds.
- A4-1: vte 0.15.0 (the newest release, and master has the same code) shifts right by 64 on a `#` colour of 49 or
  more digits in OSC 4, 10, 11, 12: a panic in debug and fuzz builds, a wrong colour in release. `StreamScanner`
  now cancels such an OSC with the existing `AbortOsc` path (`MAX_COLOUR_SPEC_DIGITS` = 48, the most vte takes: 49 already panics, because the division remainder lands in the third part, so do not raise it; real programs send 12 at
  most). The count runs from `#` to the next `;`, across chunk boundaries, so an OSC 4 with many short colours is
  untouched. Crash input added as seed `fuzz/seeds/term_stream/vte-colour-shift-min`.
- Found by the 5-minute run after that cap: the scanner went to its ground state on any byte after `ESC` that was not a known introducer, but the emulator's parser stays in its escape state for C0 controls (not CAN, SUB), DEL and bytes 0x80 and up, so `ESC <byte> ] 4;0;#...` was an OSC for the emulator and nothing for the scanner (the cap, and any shell event or OSC cancel, was bypassed). The scanner's escape state now stays on those bytes. Seed `vte-colour-after-esc-ignored-byte`.
- `specs/README.md`: `SyncSecretsStrict.cfg` has 1.63M distinct states (TLC 2026.12.16), not 1.0M.

Tests: in `nekoterm-core` `terminal::tests`: spec of 12 and 48 digits passes unchanged for OSC 4/10/11/12; 49, 50 and 51 digits
cancels (event `AbortOsc`, no terminator fed, the rest `Discard`); cancelled with chunks of 1, 2 and 7 bytes; many
short colours and a long `rgb:` spec are not cancelled; the CI crash input is cancelled; a gap byte after `ESC` (0x00, 0x07, 0x0a, 0x19, 0x1c, 0x7f, 0x80, 0xd3, 0xff) does not hide the OSC, CAN and SUB still end the escape, `ESC NUL ] 133;A BEL` still gives its shell event. Also run: the crash input
and 5 minutes of `term_stream` in the fuzz build.

Also: the watch state is set in `skip_osc` and cleared when the OSC ends or is cancelled (test: a normal colour OSC, then an over-size OSC 133 with a `#` run, is cancelled at the 2 MiB cap and not at the run). `nekoterm-term-core` has a test that feeds 12 to 80 digit specs through scanner and a real alacritty_terminal `Processor`; it only can panic in a build with overflow checks (plain `cargo test`), not in the release-derived CI profiles.

Not covered: OSC 40..49 and 100..129 are watched too (the scanner reads only the first digits), so a 49-digit `#`
run in them is cancelled as well; none of them takes one. Other `#` colour users (OSC 104, the SGR 38/48 forms) go
through different vte code.

## Follow-ups

- Drop `MAX_COLOUR_SPEC_DIGITS` and the watch state in `StreamScanner` when vte releases a fix for `parse_legacy_color`.
