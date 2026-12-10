# Core tests: session-log rotation race, ZMODEM batch stall, in-band test peer

- Session: Windows
- Branch: `fix/flaky-core`
- State: in review
- Started: 2026-12-09
- Replaces: new
- Follows: none

- Session logs (product bug): rotation moves the file aside and creates a new one; a session
  opening the same planned name in that gap took it, and the rotating session failed ("File
  exists"). The claim of a name and the rotation now hold one lock per folder (in-process; two
  processes can still race, documented). Reproduced on Linux under load before, 0 in 1000 after.
- ZMODEM send (product bug, user-visible): the grace for a repeated ZRPOS was not reset between
  files, so every file after the first in a batch waited for the 5 s retry. The in-band download
  test went from 40 s to 0.4 s; the regression test fails without the fix ("waited 15 s on timers").
- In-band test peer: the prompt was not sent when the peer finished inside its drain loop.
- serial_pty reconnect failures (12-06): a main breakage fixed by aed91ed4.
- Docker fixture tests (jump-host ConnectFailed, xmodem/ymodem "no prompt"): not reproduced; the
  jump-host failures now include a probe from the bastion (name lookup and port of `inner`).

## Follow-ups

- `inband_random` seed 1796891883093 (Ymodem-G download with faults) fails on main too.
- A late echo of the previous file's ZRPOS is no longer ignored after a file change (review,
  plausible, low); tag the restart grace with the file's index if it shows up.
