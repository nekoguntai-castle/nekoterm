#!/usr/bin/env python3
"""Tiny clipboard owner for end-to-end tests under Xvfb (libX11 via ctypes): no xclip needed.

  xclip.py SECONDS TEXT   own the CLIPBOARD selection with TEXT (UTF-8) and answer requests for
                          SECONDS seconds, then exit. Run it in the background, wait a moment,
                          then paste in the app.
"""
import ctypes
import sys
import time

x11 = ctypes.CDLL("libX11.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XDefaultRootWindow.restype = ctypes.c_ulong
x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
x11.XCreateSimpleWindow.restype = ctypes.c_ulong
x11.XCreateSimpleWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong] + [ctypes.c_int] * 2 + [ctypes.c_uint] * 2 + [
    ctypes.c_uint, ctypes.c_ulong, ctypes.c_ulong]
x11.XInternAtom.restype = ctypes.c_ulong
x11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
x11.XSetSelectionOwner.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
x11.XPending.argtypes = [ctypes.c_void_p]
x11.XNextEvent.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
x11.XChangeProperty.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_int,
                                ctypes.c_int, ctypes.c_char_p, ctypes.c_int]
x11.XSendEvent.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_long, ctypes.c_void_p]
x11.XFlush.argtypes = [ctypes.c_void_p]

SELECTION_REQUEST, SELECTION_NOTIFY = 30, 31
XA_ATOM, XA_STRING = 4, 31


def main(seconds, text):
    dpy = x11.XOpenDisplay(None)
    if not dpy:
        sys.exit("cannot open display")
    win = x11.XCreateSimpleWindow(dpy, x11.XDefaultRootWindow(dpy), 0, 0, 1, 1, 0, 0, 0)
    atom = lambda n: x11.XInternAtom(dpy, n, 0)
    clipboard, utf8, targets = atom(b"CLIPBOARD"), atom(b"UTF8_STRING"), atom(b"TARGETS")
    x11.XSetSelectionOwner(dpy, clipboard, win, 0)
    x11.XFlush(dpy)
    data = text.encode()
    end = time.time() + float(seconds)
    ev = ctypes.create_string_buffer(192)
    while time.time() < end:
        if not x11.XPending(dpy):
            time.sleep(0.02)
            continue
        x11.XNextEvent(dpy, ev)
        if ctypes.c_int.from_buffer(ev, 0).value != SELECTION_REQUEST:
            continue
        requestor = ctypes.c_ulong.from_buffer(ev, 40).value
        selection = ctypes.c_ulong.from_buffer(ev, 48).value
        target = ctypes.c_ulong.from_buffer(ev, 56).value
        prop = ctypes.c_ulong.from_buffer(ev, 64).value or target
        reply = ctypes.create_string_buffer(192)
        ctypes.c_int.from_buffer(reply, 0).value = SELECTION_NOTIFY
        ctypes.c_ulong.from_buffer(reply, 32).value = requestor
        ctypes.c_ulong.from_buffer(reply, 40).value = selection
        ctypes.c_ulong.from_buffer(reply, 48).value = target
        ctypes.c_ulong.from_buffer(reply, 64).value = ctypes.c_ulong.from_buffer(ev, 72).value
        done = 0
        if target == targets:
            arr = (ctypes.c_ulong * 3)(targets, utf8, XA_STRING)
            x11.XChangeProperty(dpy, requestor, prop, XA_ATOM, 32, 0, ctypes.cast(arr, ctypes.c_char_p), 3)
            done = prop
        elif target in (utf8, XA_STRING):
            x11.XChangeProperty(dpy, requestor, prop, target, 8, 0, data, len(data))
            done = prop
        ctypes.c_ulong.from_buffer(reply, 56).value = done
        x11.XSendEvent(dpy, requestor, 0, 0, reply)
        x11.XFlush(dpy)


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    main(sys.argv[1], sys.argv[2])
