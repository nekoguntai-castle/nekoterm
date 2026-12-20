# Remote desktop view fixes from scrub 3 (keys, strip, clipboard, certificate, wording)

- Session: Windows
- Branch: `fix/scrub3-rd-view`
- State: in review
- Started: 2026-12-20
- Replaces: new
- Follows: none
- PR: (not opened yet)

What changed (items A3-2 to A3-6, A3-9 to A3-13, B1-9, F28 of scrub 3):

- A3-2: on RDP a character the same key does not type on a US keyboard goes as a Unicode event, with no Shift, Ctrl or Alt held on the server (`rdp_text_char`). A key that types its US character keeps its scancode.
- A3-3: the Shift (or other modifier) a key press added on its own (for `@`, `{`) is released with that key (`modifiers_added`, `borrowed_to_release`). Ctrl and Alt pressed together are held back on RDP as on VNC, so an AltGr character does not show the server a bare Alt release.
- A3-4: the control strip wraps onto a second row when narrow.
- A3-5: VNC gets Send clipboard and Copy remote clipboard (both existed in core), a once-per-session hint on a paste key, and a note when text holds characters Latin-1 cannot carry.
- A3-6: an untrusted TLS certificate says so plainly and the first button is "Trust and reconnect" (this tab only, pins on first use, never by a key press).
- A3-9: remote desktop wording: "Password not accepted" (no "key"), NekoTerm's own setup sentence is the headline.
- A3-10: the pin notice is one line. A3-11: a hang-up after a working session is "Connection lost". A3-13: no "(in N s)" on Reconnect.
- A3-12: the Menu key is forwarded (RDP and VNC).
- B1-9: the host is checked before the RDP password question; the strip's Reconnect shows only while connected.
- F28: the horizontal wheel (RDP HWHEEL, VNC buttons 6 and 7).

Tests: pure-function unit tests in `remote_desktop_view.rs`, `banner.rs`, and one in `rdp/mod.rs`; all run on Windows.

Not covered: no screen check (strip wrap, banner button), no real server. Numpad Enter cannot be told from Enter (gpui gives both the key name "enter"). The probe before the password question is off under `cfg!(test)`, so no gpui test covers it. "Edit and retry" still offers only host, port and user.

## Follow-ups

- Numpad Enter needs a gpui change to tell the keys apart.
- Edit and retry could offer security and certificate options.
