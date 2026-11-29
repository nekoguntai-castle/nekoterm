#!/usr/bin/env python3
"""Tiny XTest driver (libX11 + libXtst via ctypes) for end-to-end tests under Xvfb.

  xinput.py move X Y            warp the pointer
  xinput.py type TEXT           type printable ASCII (delay per key: NEKOTERM_XINPUT_TYPE_DELAY, default 0.02 s)
  xinput.py key [ctrl+][shift+][alt+]KEYSYM   press one key combination (e.g. ctrl+shift+t, Return)
  xinput.py wheel up|down N     mouse wheel clicks
  xinput.py click X Y [BUTTON] [shift]  move, press and release a button (1 left, 2 middle, 3 right)
  xinput.py shiftdrag X1 Y1 X2 Y2  drag with Shift held
  xinput.py hover X Y X2 Y2     move to X Y, then to X2 Y2 in steps, no button
  xinput.py drag X1 Y1 X2 Y2    press, drag and release the left button
  xinput.py resize WINID W H    resize a window (no window manager needed)
  xinput.py focus WINID         give a window the X input focus (no window manager needed)
  xinput.py close WINID         ask a window to close, as a window manager does for the close button
                                (a WM_DELETE_WINDOW client message)
"""
import ctypes
import math
import os
import sys
import time


def _parse_type_delay():
    raw = os.environ.get("NEKOTERM_XINPUT_TYPE_DELAY")
    if raw is None or raw == "":
        return 0.02
    try:
        delay = float(raw)
    except ValueError:
        sys.exit(f"invalid NEKOTERM_XINPUT_TYPE_DELAY={raw!r}: expected a number")
    if not math.isfinite(delay) or delay < 0:
        sys.exit(f"invalid NEKOTERM_XINPUT_TYPE_DELAY={raw!r}: expected a non-negative finite number")
    return delay


TYPE_DELAY = _parse_type_delay()

x11 = ctypes.CDLL("libX11.so.6")
xt = ctypes.CDLL("libXtst.so.6")
x11.XOpenDisplay.restype = ctypes.c_void_p
x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
x11.XStringToKeysym.restype = ctypes.c_ulong
x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
x11.XKeysymToKeycode.restype = ctypes.c_ubyte
x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
x11.XResizeWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_uint, ctypes.c_uint]
x11.XFlush.argtypes = [ctypes.c_void_p]
x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
xt.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
xt.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
xt.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]

dpy = x11.XOpenDisplay(None)
if not dpy:
    sys.exit("cannot open display")

NAMES = {" ": "space", "\n": "Return", "-": "minus", ".": "period", "/": "slash", "_": "underscore",
         ":": "colon", "'": "apostrophe", '"': "quotedbl", "$": "dollar", "(": "parenleft",
         ")": "parenright", "+": "plus", "=": "equal", ";": "semicolon", "|": "bar", "~": "asciitilde",
         "*": "asterisk", "@": "at", "#": "numbersign", "!": "exclam", "[": "bracketleft", "]": "bracketright",
         "\\": "backslash", "%": "percent", "&": "ampersand", "<": "less", ">": "greater", "{": "braceleft",
         "}": "braceright", "^": "asciicircum", "`": "grave", ",": "comma", "?": "question"}


def keycode(name):
    ks = x11.XStringToKeysym(name.encode())
    kc = x11.XKeysymToKeycode(dpy, ks)
    if not kc:
        sys.exit(f"no keycode for {name}")
    return kc


def press(kc, down):
    xt.XTestFakeKeyEvent(dpy, kc, 1 if down else 0, 0)
    x11.XFlush(dpy)


def tap(name, mods=(), delay=0.05):
    for m in mods:
        press(keycode(m), True)
    kc = keycode(name)
    press(kc, True)
    press(kc, False)
    for m in reversed(mods):
        press(keycode(m), False)
    x11.XSync(dpy, 0)
    if delay > 0:
        time.sleep(delay)


def type_text(text):
    for ch in text:
        if ch.isupper():
            tap(ch.lower(), ["Shift_L"], delay=TYPE_DELAY)
        elif ch.isalnum():
            tap(ch, delay=TYPE_DELAY)
        elif ch in NAMES:
            # shifted symbols
            shifted = ch in '_:"$()+|~*@#!%&<>{}^?'
            tap(NAMES[ch], ["Shift_L"] if shifted else [], delay=TYPE_DELAY)
        else:
            sys.exit(f"cannot type {ch!r}")


class ClientMessage(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("serial", ctypes.c_ulong), ("send_event", ctypes.c_int),
                ("display", ctypes.c_void_p), ("window", ctypes.c_ulong), ("message_type", ctypes.c_ulong),
                ("format", ctypes.c_int), ("data", ctypes.c_long * 5)]


def close_window(win):
    """What the close button of a title bar sends: ClientMessage WM_PROTOCOLS / WM_DELETE_WINDOW."""
    x11.XInternAtom.restype = ctypes.c_ulong
    x11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
    x11.XSendEvent.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_long, ctypes.c_void_p]
    ev = ClientMessage()
    ev.type = 33  # ClientMessage
    ev.send_event = 1
    ev.display = dpy
    ev.window = win
    ev.message_type = x11.XInternAtom(dpy, b"WM_PROTOCOLS", 0)
    ev.format = 32
    ev.data[0] = x11.XInternAtom(dpy, b"WM_DELETE_WINDOW", 0)
    ev.data[1] = 0  # CurrentTime
    # XEvent is a union of 24 longs: the structure is copied into a buffer of that size.
    buf = ctypes.create_string_buffer(192)
    ctypes.memmove(buf, ctypes.byref(ev), ctypes.sizeof(ev))
    x11.XSendEvent(dpy, win, 0, 0, buf)
    x11.XSync(dpy, 0)


def main():
    a = sys.argv[1:]
    if not a:
        sys.exit(__doc__)
    cmd = a[0]
    if cmd == "move":
        xt.XTestFakeMotionEvent(dpy, -1, int(a[1]), int(a[2]), 0)
        x11.XSync(dpy, 0)
    elif cmd == "close":
        close_window(int(a[1], 0))
    elif cmd == "type":
        type_text(a[1])
    elif cmd == "key":
        parts = a[1].split("+")
        mods = {"ctrl": "Control_L", "shift": "Shift_L", "alt": "Alt_L"}
        tap(parts[-1], [mods[m] for m in parts[:-1]])
    elif cmd == "wheel":
        b = 4 if a[1] == "up" else 5
        for _ in range(int(a[2])):
            xt.XTestFakeButtonEvent(dpy, b, 1, 0)
            xt.XTestFakeButtonEvent(dpy, b, 0, 0)
            x11.XSync(dpy, 0)
            time.sleep(0.05)
    elif cmd == "click":
        xt.XTestFakeMotionEvent(dpy, -1, int(a[1]), int(a[2]), 0)
        x11.XSync(dpy, 0)
        time.sleep(0.1)
        shift = "shift" in a[4:]
        if shift:
            press(keycode("Shift_L"), True)
        b = int(a[3]) if len(a) > 3 and a[3].isdigit() else 1
        xt.XTestFakeButtonEvent(dpy, b, 1, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.05)
        xt.XTestFakeButtonEvent(dpy, b, 0, 0)
        if shift:
            press(keycode("Shift_L"), False)
        x11.XSync(dpy, 0)
        time.sleep(0.1)
    elif cmd == "hover":
        x1, y1, x2, y2 = map(int, a[1:5])
        xt.XTestFakeMotionEvent(dpy, -1, x1, y1, 0)
        x11.XSync(dpy, 0)
        for i in range(1, 9):
            xt.XTestFakeMotionEvent(dpy, -1, x1 + (x2 - x1) * i // 8, y1 + (y2 - y1) * i // 8, 0)
            x11.XSync(dpy, 0)
            time.sleep(0.03)
    elif cmd in ("drag", "shiftdrag"):
        x1, y1, x2, y2 = map(int, a[1:5])
        if cmd == "shiftdrag":
            press(keycode("Shift_L"), True)
        xt.XTestFakeMotionEvent(dpy, -1, x1, y1, 0)
        x11.XSync(dpy, 0)
        time.sleep(0.1)
        xt.XTestFakeButtonEvent(dpy, 1, 1, 0)
        x11.XSync(dpy, 0)
        for i in range(1, 11):
            xt.XTestFakeMotionEvent(dpy, -1, x1 + (x2 - x1) * i // 10, y1 + (y2 - y1) * i // 10, 0)
            x11.XSync(dpy, 0)
            time.sleep(0.03)
        xt.XTestFakeButtonEvent(dpy, 1, 0, 0)
        if cmd == "shiftdrag":
            press(keycode("Shift_L"), False)
        x11.XSync(dpy, 0)
    elif cmd == "focus":
        # Give a window the X input focus (there is no window manager under Xvfb), so the
        # application sees itself as active and focused.
        x11.XSetInputFocus.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
        x11.XSetInputFocus(dpy, int(a[1], 16), 2, 0)
        x11.XSync(dpy, 0)
    elif cmd == "resize":
        x11.XResizeWindow(dpy, int(a[1], 16), int(a[2]), int(a[3]))
        x11.XSync(dpy, 0)
    else:
        sys.exit(__doc__)


main()
