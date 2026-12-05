#!/usr/bin/env python3
"""Pure-Python unit tests for scripts/xinput.py (no X11 display required)."""
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))
import xinput  # noqa: E402


def expect_exit(label, fn):
    try:
        fn()
    except SystemExit:
        print(f"ok: {label}")
        return
    raise AssertionError(f"{label}: expected SystemExit")


def main():
    # 1. Delay env parsing.
    saved_type = os.environ.pop("NEKOTERM_XINPUT_TYPE_DELAY", None)
    saved_key = os.environ.pop("NEKOTERM_XINPUT_KEY_DELAY", None)
    try:
        assert xinput._parse_delay("NEKOTERM_XINPUT_TYPE_DELAY", 0.02) == 0.02
        assert xinput._parse_delay("NEKOTERM_XINPUT_KEY_DELAY", 0.05) == 0.05
        os.environ["NEKOTERM_XINPUT_KEY_DELAY"] = ""
        assert xinput._parse_delay("NEKOTERM_XINPUT_KEY_DELAY", 0.05) == 0.05
        os.environ["NEKOTERM_XINPUT_KEY_DELAY"] = "0.02"
        assert xinput._parse_delay("NEKOTERM_XINPUT_KEY_DELAY", 0.05) == 0.02
        os.environ["NEKOTERM_XINPUT_KEY_DELAY"] = "0"
        assert xinput._parse_delay("NEKOTERM_XINPUT_KEY_DELAY", 0.05) == 0.0
        print("ok: delay parser accepts default, empty, positive, and zero")

        for bad in ("-0.1", "nan", "inf", "-inf", "abc"):
            os.environ["NEKOTERM_XINPUT_KEY_DELAY"] = bad
            expect_exit(
                f"delay parser rejects {bad!r}",
                lambda: xinput._parse_delay("NEKOTERM_XINPUT_KEY_DELAY", 0.05),
            )
    finally:
        os.environ.pop("NEKOTERM_XINPUT_TYPE_DELAY", None)
        os.environ.pop("NEKOTERM_XINPUT_KEY_DELAY", None)
        if saved_type is not None:
            os.environ["NEKOTERM_XINPUT_TYPE_DELAY"] = saved_type
        if saved_key is not None:
            os.environ["NEKOTERM_XINPUT_KEY_DELAY"] = saved_key

    # 2. Key combo parsing.
    assert xinput.parse_key_combo("Return") == ("Return", [])
    assert xinput.parse_key_combo("ctrl+shift+p") == ("p", ["Control_L", "Shift_L"])
    assert xinput.parse_key_combo("alt+Tab") == ("Tab", ["Alt_L"])
    print("ok: parse_key_combo valid cases")

    expect_exit("parse_key_combo rejects empty", lambda: xinput.parse_key_combo(""))
    expect_exit("parse_key_combo rejects trailing +", lambda: xinput.parse_key_combo("ctrl+"))
    expect_exit("parse_key_combo rejects unknown mod", lambda: xinput.parse_key_combo("super+a"))

    # 3. Standalone click argument parsing.
    assert xinput.parse_click_args(["10", "20"]) == (10, 20, 1, False)
    assert xinput.parse_click_args(["10", "20", "3"]) == (10, 20, 3, False)
    assert xinput.parse_click_args(["10", "20", "1", "shift"]) == (10, 20, 1, True)
    assert xinput.parse_click_args(["10", "20", "shift"]) == (10, 20, 1, True)
    print("ok: parse_click_args valid cases")

    for label, bad_args in (
        ("too few args", ["10"]),
        ("button 0", ["10", "20", "0"]),
        ("negative button", ["10", "20", "-1"]),
        ("non-ASCII digit button ²", ["10", "20", "²"]),
        ("non-numeric button", ["10", "20", "left"]),
        ("unexpected trailing arg", ["10", "20", "1", "ctrl"]),
    ):
        expect_exit(f"parse_click_args rejects {label}", lambda a=bad_args: xinput.parse_click_args(a))

    # 4. seq parsing (valid + invalid).
    acts = xinput.parse_seq([
        "key", "ctrl+shift+p",
        "sleep", "0.4",
        "type", "hello world",
        "sleep", "0",
        "key", "Return",
        "move", "100", "200",
        "click", "300", "400",
        "click", "310", "410", "3",
        "click", "320", "420", "1", "shift",
        "click", "330", "430", "shift",
        "focus", "0x200001",
    ])
    assert acts == [
        ("key", "ctrl+shift+p"),
        ("sleep", 0.4),
        ("type", "hello world"),
        ("sleep", 0.0),
        ("key", "Return"),
        ("move", 100, 200),
        ("click", 300, 400, 1, False),
        ("click", 310, 410, 3, False),
        ("click", 320, 420, 1, True),
        ("click", 330, 430, 1, True),
        ("focus", 0x200001),
    ], f"unexpected actions: {acts!r}"
    print("ok: parse_seq valid multi-action sequence")

    for label, bad_seq in (
        ("empty seq", []),
        ("unknown action", ["bogus"]),
        ("missing key arg", ["key"]),
        ("unknown key modifier", ["key", "super+a"]),
        ("missing type arg", ["type"]),
        ("negative sleep", ["sleep", "-1"]),
        ("nan sleep", ["sleep", "nan"]),
        ("missing move y", ["move", "10"]),
        ("missing click y", ["click", "10"]),
        ("click button 0", ["click", "10", "20", "0"]),
        ("click button non-ASCII ²", ["click", "10", "20", "²"]),
        ("focus negative hex -0x1", ["focus", "-0x1"]),
        ("focus zero 0x0", ["focus", "0x0"]),
        ("focus non-hex", ["focus", "nothex"]),
    ):
        expect_exit(f"parse_seq rejects {label}", lambda s=bad_seq: xinput.parse_seq(s))

    # 5. run_seq dispatch order.
    orig_key, orig_type = xinput.do_key, xinput.type_text
    orig_move, orig_click = xinput.do_move, xinput.do_click
    orig_focus, orig_sleep = xinput.do_focus, xinput.time.sleep
    try:
        log = []
        xinput.do_key = lambda c: log.append(("key", c))
        xinput.type_text = lambda t: log.append(("type", t))
        xinput.do_move = lambda x, y: log.append(("move", x, y))
        xinput.do_click = lambda x, y, b, s: log.append(("click", x, y, b, s))
        xinput.do_focus = lambda w: log.append(("focus", w))
        xinput.time.sleep = lambda s: log.append(("sleep", s))
        xinput.run_seq(acts)
        # Note: sleep 0.0 is intentionally skipped by run_seq.
        expected_log = [a for a in acts if a != ("sleep", 0.0)]
        assert log == expected_log, f"dispatch mismatch: {log!r} != {expected_log!r}"
        print("ok: run_seq dispatches all actions in order")
    finally:
        xinput.do_key, xinput.type_text = orig_key, orig_type
        xinput.do_move, xinput.do_click = orig_move, orig_click
        xinput.do_focus, xinput.time.sleep = orig_focus, orig_sleep

    # 6. tap() resolves all keycodes before pressing any modifier (no stuck modifiers on bad keysym).
    orig_keycode, orig_press = xinput.keycode, xinput.press
    try:
        events = []

        def fake_keycode(name):
            if name == "NoSuchKeysym":
                sys.exit(f"no keycode for {name}")
            return {"Control_L": 37, "Shift_L": 50}.get(name, 38)

        xinput.keycode = fake_keycode
        xinput.press = lambda kc, down: events.append((kc, down))
        expect_exit("tap rejects unknown keysym", lambda: xinput.tap("NoSuchKeysym", ["Control_L", "Shift_L"]))
        assert events == [], f"modifiers were pressed before failing keysym lookup: {events!r}"
        print("ok: tap resolves keycodes before pressing modifiers (no stuck modifiers)")
    finally:
        xinput.keycode, xinput.press = orig_keycode, orig_press


if __name__ == "__main__":
    main()
