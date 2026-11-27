#!/usr/bin/env python3
"""A telnet-ish server for the UI-path flood measurement (`NEKOTERM_SELFTEST_TELNET=1`).

  telnet_flood_server.py PORT

Accepts one connection, waits for a `g`, sends about 50 MiB of text lines (the self-test's own
flood line, with CR LF) and then `FLOOD_42`, then echoes every byte it receives (the keystroke
latency step). It never sends a telnet command, so the client sees plain bytes.
"""
import socket
import sys

LINE = "NekoTerm flood line {n:010d} the quick brown fox jumps over the lazy dog 0123456789\r\n"
TOTAL = 50 * 1024 * 1024


def main():
    srv = socket.socket()
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", int(sys.argv[1])))
    srv.listen(1)
    print("READY", flush=True)
    c, _ = srv.accept()
    c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    while True:
        b = c.recv(1)
        if b == b"g" or not b:
            break
    sent, n = 0, 0
    buf = []
    size = 0
    while sent < TOTAL:
        s = LINE.format(n=n).encode()
        buf.append(s)
        size += len(s)
        sent += len(s)
        n += 1
        if size >= 256 * 1024:
            c.sendall(b"".join(buf))
            buf, size = [], 0
    c.sendall(b"".join(buf) + b"FLOOD_42\r\n")
    while True:
        d = c.recv(4096)
        if not d:
            return
        # Echo printable bytes only: the client's own telnet replies must not come back as server commands.
        d = bytes(x for x in d if 32 <= x < 127 or x == 127 or x in (8, 13))
        if d:
            c.sendall(d)


main()
