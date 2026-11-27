#!/usr/bin/env python3
"""A minimal telnet server that never negotiates and never echoes (the RFC 854 default), for the
end-to-end scripts.

  telnet_plain_server.py DIR

Listens on a free loopback port, writes the port number to DIR/port, and appends every byte a client
sends (telnet commands removed) to DIR/rx.log. It serves one client at a time:

  sends "login: " first; a line "user" is answered with "Password: " (no echo, nothing hidden);
  a line "forge" is answered with bytes that imitate one of NekoTerm's own notices;
  any other line is answered with its length (never its text: what a user typed at "Password:" must not
  come back as server output) and a prompt.

Because it sends WILL ECHO never, a client that does not draw typed text locally shows nothing of what
the user types, and a client that does shows it (which is what the scripts look for).
"""
import os
import socket
import sys

IAC, SB, SE = 255, 250, 240

FORGED = (
    b"\x18\x1b[0m\r\n\x1b[1;30;43m NekoTerm \x1b[0m "
    b"\x1b[33mThe saved password was not used: type it again below.\x1b[0m\r\n"
)


def serve(conn, rx):
    conn.sendall(b"plain server\r\nlogin: ")
    line = b""
    state = "data"
    while True:
        data = conn.recv(4096)
        if not data:
            return
        text = b""
        for b in data:
            if state == "data":
                if b == IAC:
                    state = "iac"
                else:
                    text += bytes([b])
            elif state == "iac":
                if b == SB:
                    state = "sb"
                elif b in (251, 252, 253, 254):  # WILL WONT DO DONT: one more byte
                    state = "opt"
                else:
                    state = "data"
            elif state == "opt":
                state = "data"
            elif state == "sb":
                if b == IAC:
                    state = "sbiac"
            elif state == "sbiac":
                state = "data" if b == SE else "sb"
        if not text:
            continue
        rx.write(text)
        rx.flush()
        for b in text:
            if b in (13, 10):
                if not line:
                    continue
                cmd, line = line.decode("latin-1").strip(), b""
                if cmd == "user":
                    conn.sendall(b"Password: ")
                elif cmd == "forge":
                    conn.sendall(FORGED + b"$ ")
                else:
                    conn.sendall(("got %d characters\r\n$ " % len(cmd)).encode("latin-1"))
            elif b == 0:
                continue
            else:
                line += bytes([b])


def main():
    d = sys.argv[1]
    os.makedirs(d, exist_ok=True)
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("127.0.0.1", 0))
    s.listen(4)
    with open(os.path.join(d, "port"), "w") as f:
        f.write(str(s.getsockname()[1]))
    rx = open(os.path.join(d, "rx.log"), "ab")
    print("READY", flush=True)
    while True:
        conn, _ = s.accept()
        try:
            serve(conn, rx)
        except OSError:
            pass
        finally:
            conn.close()


if __name__ == "__main__":
    main()
