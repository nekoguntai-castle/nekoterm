#!/usr/bin/env python3
"""A tiny full-screen program for testing mouse reporting end to end.

Switches to the alternate screen, turns on button-event tracking (1002) with
SGR encoding (1006) and alternate scroll (1007), and shows every mouse report
and key it receives. Reports are also appended to the file named by
$MOUSE_PROBE_LOG (one line each: `mouse <button-code> <col> <row> <press|release>`
or `key <repr>`), which scripts/e2e.sh checks. Press q to quit.
"""
import os
import re
import select
import sys
import termios
import tty

LOG = os.environ.get("MOUSE_PROBE_LOG")
SGR = re.compile(rb"\x1b\[<(\d+);(\d+);(\d+)([Mm])")
MODES = [1049, 1002, 1006, 1007]


def put(s):
    sys.stdout.write(s)
    sys.stdout.flush()


def log(line):
    if LOG:
        with open(LOG, "a") as f:
            f.write(line + "\n")


def main():
    fd = sys.stdin.fileno()
    old = termios.tcgetattr(fd)
    tty.setraw(fd)
    put("".join(f"\x1b[?{m}h" for m in MODES) + "\x1b[2J\x1b[H")
    put("mouse probe: click, drag, scroll; shift+drag selects text locally; q quits\r\n")
    lines = []
    buf = b""
    try:
        while True:
            if not select.select([fd], [], [], 30)[0]:
                break
            buf += os.read(fd, 4096)
            while buf:
                m = SGR.match(buf)
                if m:
                    code, col, row, end = int(m[1]), int(m[2]), int(m[3]), m[4].decode()
                    kind = "press" if end == "M" else "release"
                    lines.append(f"mouse code={code} col={col} row={row} {kind}")
                    log(f"mouse {code} {col} {row} {kind}")
                    buf = buf[m.end():]
                    continue
                if buf[:1] == b"q":
                    return
                # Anything else is a key (or an escape sequence); show it whole.
                n = 1
                if buf[:1] == b"\x1b":
                    m2 = re.match(rb"\x1b(\[[0-9;<?]*[A-Za-z~]|O[A-Za-z]|.)", buf, re.S)
                    n = m2.end() if m2 else 1
                lines.append(f"key {buf[:n]!r}")
                log(f"key {buf[:n]!r}")
                buf = buf[n:]
            put("\x1b[2;1H\x1b[J" + "\r\n".join(lines[-18:]) + "\r\n")
    finally:
        put("".join(f"\x1b[?{m}l" for m in reversed(MODES)))
        termios.tcsetattr(fd, termios.TCSADRAIN, old)


main()
