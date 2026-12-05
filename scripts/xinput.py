#!/usr/bin/env python3
"""Tiny XTest driver (libX11 + libXtst via ctypes) for end-to-end tests under Xvfb.

  xinput.py move X Y            warp the pointer
  xinput.py type TEXT           type printable ASCII (delay per key: NEKOTERM_XINPUT_TYPE_DELAY, default 0.02 s)
  xinput.py key [ctrl+][shift+][alt+]KEYSYM   press one key combination (e.g. ctrl+shift+t, Return;
                                delay after key: NEKOTERM_XINPUT_KEY_DELAY, default 0.05 s)
  xinput.py wheel up|down N     mouse wheel clicks
  xinput.py click X Y [BUTTON] [shift]  move, press and release a button (1 left, 2 middle, 3 right)
  xinput.py shiftdrag X1 Y1 X2 Y2  drag with Shift held
  xinput.py hover X Y X2 Y2     move to X Y, then to X2 Y2 in steps, no button
  xinput.py drag X1 Y1 X2 Y2    press, drag and release the left button
  xinput.py resize WINID W H    resize a window (no window manager needed)
  xinput.py focus WINID         give a window the X input focus (no window manager needed)
  xinput.py close WINID         ask a window to close, as a window manager does for the close button
                                (a WM_DELETE_WINDOW client message)
  xinput.py seq ACTION ...      run multiple actions in one process and one X11 connection:
                                key COMBO | type TEXT | sleep SECS | move X Y |
                                click X Y [BUTTON] [shift] | focus WINID
"""
import ctypes
import math
import os
import sys
import time


def _parse_delay(env_name, default):
    raw = os.environ.get(env_name)
    if raw is None or raw == "":
        return default
    try:
        delay = float(raw)
    except ValueError:
        sys.exit(f"invalid {env_name}={raw!r}: expected a number")
    if not math.isfinite(delay) or delay < 0:
        sys.exit(f"invalid {env_name}={raw!r}: expected a non-negative finite number")
    return delay


TYPE_DELAY = _parse_delay("NEKOTERM_XINPUT_TYPE_DELAY", 0.02)
KEY_DELAY = _parse_delay("NEKOTERM_XINPUT_KEY_DELAY", 0.05)

MODS = {"ctrl": "Control_L", "shift": "Shift_L", "alt": "Alt_L"}

NAMES = {" ": "space", "\n": "Return", "-": "minus", ".": "period", "/": "slash", "_": "underscore",
         ":": "colon", "'": "apostrophe", '"': "quotedbl", "$": "dollar", "(": "parenleft",
         ")": "parenright", "+": "plus", "=": "equal", ";": "semicolon", "|": "bar", "~": "asciitilde",
         "*": "asterisk", "@": "at", "#": "numbersign", "!": "exclam", "[": "bracketleft", "]": "bracketright",
         "\\": "backslash", "%": "percent", "&": "ampersand", "<": "less", ">": "greater", "{": "braceleft",
         "}": "braceright", "^": "asciicircum", "`": "grave", ",": "comma", "?": "question"}

x11 = None
xt = None
dpy = None


def _init_x11():
    global x11, xt, dpy
    if dpy is not None:
        return
    x11 = ctypes.CDLL("libX11.so.6")
    xt = ctypes.CDLL("libXtst.so.6")
    x11.XOpenDisplay.restype = ctypes.c_void_p
    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XStringToKeysym.restype = ctypes.c_ulong
    x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
    x11.XKeysymToKeycode.restype = ctypes.c_ubyte
    x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
    x11.XResizeWindow.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_uint, ctypes.c_uint]
    x11.XSetInputFocus.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
    x11.XFlush.argtypes = [ctypes.c_void_p]
    x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
    xt.XTestFakeKeyEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
    xt.XTestFakeButtonEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint, ctypes.c_int, ctypes.c_ulong]
    xt.XTestFakeMotionEvent.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_ulong]

    dpy = x11.XOpenDisplay(None)
    if not dpy:
        sys.exit("cannot open display")


def parse_key_combo(combo):
    if not combo:
        sys.exit("invalid key combo: empty")
    parts = combo.split("+")
    key_name = parts[-1]
    if not key_name:
        sys.exit(f"invalid key combo {combo!r}: missing keysym")
    mod_names = []
    for m in parts[:-1]:
        if m not in MODS:
            sys.exit(f"invalid key combo {combo!r}: unknown modifier {m!r}")
        mod_names.append(MODS[m])
    return key_name, mod_names


def _parse_int(raw, label):
    try:
        return int(raw)
    except ValueError:
        sys.exit(f"invalid {label}={raw!r}: expected an integer")


def _is_ascii_digits(raw):
    return bool(raw) and raw.isascii() and raw.isdigit()


def _parse_button(raw):
    if not _is_ascii_digits(raw):
        sys.exit(f"invalid click button={raw!r}: expected a positive integer")
    btn = int(raw)
    if btn < 1:
        sys.exit(f"invalid click button={raw!r}: expected >= 1")
    return btn


def _parse_winid(raw, label="focus WINID"):
    try:
        win = int(raw, 16)
    except ValueError:
        sys.exit(f"invalid {label}={raw!r}: expected a positive hex window id")
    if win <= 0:
        sys.exit(f"invalid {label}={raw!r}: expected > 0")
    return win


def parse_click_args(args):
    if len(args) < 2 or len(args) > 4:
        sys.exit("click: expected X Y [BUTTON] [shift]")
    x = _parse_int(args[0], "click x")
    y = _parse_int(args[1], "click y")
    rest = args[2:]
    btn = 1
    shift = False
    if rest and rest[0] != "shift":
        btn = _parse_button(rest[0])
        rest = rest[1:]
    if rest:
        if rest == ["shift"]:
            shift = True
        else:
            sys.exit(f"click: unexpected arguments {rest!r}")
    return x, y, btn, shift


def _parse_nonneg_float(raw, label):
    try:
        val = float(raw)
    except ValueError:
        sys.exit(f"invalid {label}={raw!r}: expected a number")
    if not math.isfinite(val) or val < 0:
        sys.exit(f"invalid {label}={raw!r}: expected a non-negative finite number")
    return val


def parse_seq(tokens):
    if not tokens:
        sys.exit("seq: expected at least one action")
    actions = []
    i = 0
    n = len(tokens)
    while i < n:
        op = tokens[i]
        i += 1
        if op == "key":
            if i >= n:
                sys.exit("seq: 'key' requires COMBO")
            combo = tokens[i]
            parse_key_combo(combo)
            actions.append(("key", combo))
            i += 1
        elif op == "type":
            if i >= n:
                sys.exit("seq: 'type' requires TEXT")
            actions.append(("type", tokens[i]))
            i += 1
        elif op == "sleep":
            if i >= n:
                sys.exit("seq: 'sleep' requires SECS")
            secs = _parse_nonneg_float(tokens[i], "sleep")
            actions.append(("sleep", secs))
            i += 1
        elif op == "move":
            if i + 1 >= n:
                sys.exit("seq: 'move' requires X Y")
            x = _parse_int(tokens[i], "move x")
            y = _parse_int(tokens[i + 1], "move y")
            actions.append(("move", x, y))
            i += 2
        elif op == "click":
            if i + 1 >= n:
                sys.exit("seq: 'click' requires X Y [BUTTON] [shift]")
            x = _parse_int(tokens[i], "click x")
            y = _parse_int(tokens[i + 1], "click y")
            i += 2
            btn = 1
            shift = False
            if i < n and _is_ascii_digits(tokens[i]):
                btn = _parse_button(tokens[i])
                i += 1
            if i < n and tokens[i] == "shift":
                shift = True
                i += 1
            actions.append(("click", x, y, btn, shift))
        elif op == "focus":
            if i >= n:
                sys.exit("seq: 'focus' requires WINID")
            win = _parse_winid(tokens[i], "seq: focus WINID")
            actions.append(("focus", win))
            i += 1
        else:
            sys.exit(f"seq: unknown action {op!r}")
    return actions


def keycode(name):
    ks = x11.XStringToKeysym(name.encode())
    kc = x11.XKeysymToKeycode(dpy, ks)
    if not kc:
        sys.exit(f"no keycode for {name}")
    return kc


def press(kc, down):
    xt.XTestFakeKeyEvent(dpy, kc, 1 if down else 0, 0)
    x11.XFlush(dpy)


def tap(name, mods=(), delay=None):
    if delay is None:
        delay = KEY_DELAY
    mod_kcs = [keycode(m) for m in mods]
    kc = keycode(name)
    for mkc in mod_kcs:
        press(mkc, True)
    press(kc, True)
    press(kc, False)
    for mkc in reversed(mod_kcs):
        press(mkc, False)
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


def do_move(x, y):
    xt.XTestFakeMotionEvent(dpy, -1, x, y, 0)
    x11.XSync(dpy, 0)


def do_key(combo):
    key_name, mod_names = parse_key_combo(combo)
    tap(key_name, mod_names)


def do_click(x, y, button=1, shift=False):
    xt.XTestFakeMotionEvent(dpy, -1, x, y, 0)
    x11.XSync(dpy, 0)
    time.sleep(0.1)
    if shift:
        press(keycode("Shift_L"), True)
    xt.XTestFakeButtonEvent(dpy, button, 1, 0)
    x11.XSync(dpy, 0)
    time.sleep(0.05)
    xt.XTestFakeButtonEvent(dpy, button, 0, 0)
    if shift:
        press(keycode("Shift_L"), False)
    x11.XSync(dpy, 0)
    time.sleep(0.1)


def do_focus(win):
    # Give a window the X input focus (there is no window manager under Xvfb), so the
    # application sees itself as active and focused.
    x11.XSetInputFocus(dpy, win, 2, 0)
    x11.XSync(dpy, 0)


def run_seq(actions):
    for act in actions:
        op = act[0]
        if op == "key":
            do_key(act[1])
        elif op == "type":
            type_text(act[1])
        elif op == "sleep":
            if act[1] > 0:
                time.sleep(act[1])
        elif op == "move":
            do_move(act[1], act[2])
        elif op == "click":
            do_click(act[1], act[2], act[3], act[4])
        elif op == "focus":
            do_focus(act[1])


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
    if cmd == "seq":
        actions = parse_seq(a[1:])
        _init_x11()
        run_seq(actions)
        return
    _init_x11()
    if cmd == "move":
        do_move(int(a[1]), int(a[2]))
    elif cmd == "close":
        close_window(int(a[1], 0))
    elif cmd == "type":
        type_text(a[1])
    elif cmd == "key":
        do_key(a[1])
    elif cmd == "wheel":
        b = 4 if a[1] == "up" else 5
        for _ in range(int(a[2])):
            xt.XTestFakeButtonEvent(dpy, b, 1, 0)
            xt.XTestFakeButtonEvent(dpy, b, 0, 0)
            x11.XSync(dpy, 0)
            time.sleep(0.05)
    elif cmd == "click":
        x, y, b, shift = parse_click_args(a[1:])
        do_click(x, y, b, shift)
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
        do_focus(_parse_winid(a[1]))
    elif cmd == "resize":
        x11.XResizeWindow(dpy, int(a[1], 16), int(a[2]), int(a[3]))
        x11.XSync(dpy, 0)
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
