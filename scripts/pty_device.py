#!/usr/bin/env python3
"""A fake serial device for the end-to-end scripts: a pseudo-terminal behind a symlink.

  pty_device.py DIR

Creates DIR/ttyFAKE0 (a symlink to the pty slave: the "device node" the app opens), DIR/rx.log (every
byte the app wrote to the device) and the control file DIR/ctl. Prints READY when it is usable.
Commands are lines appended to DIR/ctl:
  send TEXT      the device sends TEXT (\\r \\n \\t and \\xNN escapes are understood)
  unplug         close the pty (the adapter was pulled out)
  replug         a new pty behind the same name (udev gave the adapter its name back)
  quit           exit
"""
import codecs
import os
import pty
import select
import sys
import termios
import time


def main():
    d = sys.argv[1]
    os.makedirs(d, exist_ok=True)
    link = os.path.join(d, "ttyFAKE0")
    rx = open(os.path.join(d, "rx.log"), "ab", buffering=0)
    ctl_path = os.path.join(d, "ctl")
    open(ctl_path, "w").close()
    ctl = open(ctl_path, "r")
    master = slave = None

    def plug():
        nonlocal master, slave
        master, slave = pty.openpty()
        attr = termios.tcgetattr(slave)
        attr[3] &= ~termios.ECHO  # the device does not echo
        termios.tcsetattr(slave, termios.TCSANOW, attr)
        try:
            os.remove(link)
        except FileNotFoundError:
            pass
        os.symlink(os.ttyname(slave), link)

    def unplug():
        nonlocal master, slave
        for fd in (master, slave):
            if fd is not None:
                os.close(fd)
        master = slave = None
        # The device node goes with the device. A symlink left pointing at the old pty number would be
        # reopened by the app as soon as any other process gets that number (another script's shell, a
        # test), and the app would attach to a stranger's terminal.
        try:
            os.remove(link)
        except FileNotFoundError:
            pass

    plug()
    print("READY", flush=True)
    buf = ""
    while True:
        fds = [master] if master is not None else []
        r, _, _ = select.select(fds, [], [], 0.1)
        if master is not None and master in r:
            try:
                data = os.read(master, 65536)
                if data:
                    rx.write(data)
            except OSError:
                pass
        buf += ctl.read()
        while "\n" in buf:
            line, buf = buf.split("\n", 1)
            cmd, _, arg = line.partition(" ")
            if cmd == "send" and master is not None:
                os.write(master, codecs.decode(arg.encode(), "unicode_escape").encode("latin-1"))
            elif cmd == "unplug":
                unplug()
            elif cmd == "replug" and master is None:
                plug()
            elif cmd == "quit":
                unplug()
                return
        time.sleep(0.01)


if __name__ == "__main__":
    main()
