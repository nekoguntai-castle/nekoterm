#!/usr/bin/env python3
"""Writes the recorded Mosh vectors (src/resilient/mosh/testdata/vectors.txt) from a real mosh-server.

Run it where mosh-server is installed, with python3-cryptography. Our own client code: it says hello once and keeps
what comes back. The key in the output belongs to that one throwaway session.
"""

import base64
import os
import re
import socket
import struct
import subprocess
import sys
import zlib

from cryptography.hazmat.primitives.ciphers.aead import AESOCB3


def varint(n):
    out = b""
    while n >= 128:
        out += bytes([n & 127 | 128])
        n >>= 7
    return out + bytes([n])


def number(field, n):
    return varint(field << 3) + varint(n)


def text(field, data):
    return varint(field << 3 | 2) + varint(len(data)) + data


def main():
    run = subprocess.run(
        ["mosh-server", "new", "-i", "127.0.0.1", "--", "sh", "-c", "echo VECTOR; sleep 3"],
        capture_output=True,
        env=dict(os.environ, LANG="C.UTF-8", TERM="xterm-256color"),
        check=True,
    )
    found = re.search(rb"MOSH CONNECT (\d+) (\S{22})", run.stdout)
    port, key = int(found[1]), found[2].decode()
    cipher = AESOCB3(base64.b64decode(key + "=="))
    # A resize to 20x3, as the client's first state.
    size = number(5, 20) + number(6, 3)
    diff = text(1, text(3, size))
    instruction = number(1, 2) + number(2, 0) + number(3, 1) + number(4, 0) + number(5, 0) + text(6, diff)
    plain = struct.pack(">HHQH", 0, 0xFFFF, 0, 0x8000) + zlib.compress(instruction)
    seq = struct.pack(">Q", 0)
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(2)
    sock.sendto(seq + cipher.encrypt(b"\0" * 4 + seq, plain, b""), ("127.0.0.1", port))
    out = ["# Datagrams captured from a real mosh-server that ran `sh -c 'echo VECTOR; sleep 3'`.",
           "# The key belongs to that one throwaway session. Captured with tests/fixture/capture-mosh-vectors.py.",
           "key " + key]
    for _ in range(2):
        out.append("datagram " + sock.recv(65536).hex())
    sys.stdout.write("\n".join(out) + "\n")


main()
