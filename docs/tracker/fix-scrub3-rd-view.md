# Remote desktop view fixes from scrub 3 (keys, strip, clipboard, certificate, wording)

- Session: Windows
- Branch: `fix/scrub3-rd-view`
- State: in review
- Started: 2026-12-20
- Replaces: new
- Follows: none
- PR: (not opened yet)

What changed (items A3-2 to A3-6, A3-9 to A3-13, B1-9, F28 of scrub 3):

- A3-2: on RDP an ASCII character the key does not type on a US keyboard (AZERTY, Dvorak, AltGr `@`) goes as the scancode of the US key that types it, with Shift if needed (`rdp_ascii_remap`), so a server that ignores Unicode (xrdp) types it. Only a non-ASCII character goes as a Unicode event (`rdp_text_char`), with no Shift, Ctrl or Alt held; whether it types depends on the server's Unicode support (the tab says once when it does not).
- A3-3: the Shift (or other modifier) a key press added on its own (for `@`, `{`) is released with that key (`modifiers_added`, `borrowed_to_release`). A key repeat leaves the record alone; with rollover a Shift stays until no key that borrowed it is down; the records are cleared where `pressed_keys` is. Ctrl and Alt pressed together are held back on RDP as on VNC, so an AltGr character does not show the server a bare Alt release.
- A3-4: the control strip wraps onto a second row when narrow.
- A3-5: VNC gets Send clipboard and Copy remote clipboard (both existed in core), a once-per-session hint on a paste key, and a note when text holds characters Latin-1 cannot carry.
- A3-6: core now reports a refused certificate with its fingerprint and a kind taken from the TLS error's type (`CertRejected`, `CertFault`). Only a missing trust anchor (unknown issuer) is a Security notice with the fingerprint and a "Trust and reconnect" button. Expired, wrong name, revoked and broken certificates say so and offer no trust. Trust is click-only on every path (Enter in the window, Enter in the pane and the letter show a notice); the click pins exactly the fingerprint shown, then connects for this tab with accept-self-signed on, so a different certificate on the retry is refused. The tab leaves its bookmark (the notice says so; the bookmark is unchanged).
- A3-9: remote desktop wording: "Password not accepted" (no "key"), only NekoTerm's known setup sentences become a headline (`known_setup_sentence`); a server's own text stays under Details as "From the server or system".
- A3-10: the pin notice is one line. A3-11: a hang-up after a working session is "Connection lost" (Linux and Windows wording, including 10053). A3-13: no "(in N s)" on Reconnect.
- A3-12: the Menu key is forwarded (RDP and VNC).
- B1-9: the host is checked before the RDP password question; only a refusal, an unreachable network or an unresolvable name is shown early, a timeout goes ahead and asks; the strip's Reconnect shows only while connected.
- F28: the horizontal wheel (RDP HWHEEL, VNC buttons 6 and 7).

Tests: pure-function unit tests in `remote_desktop_view.rs`, `banner.rs`, and one in `rdp/mod.rs`; all run on Windows.

Not covered: no screen check (strip wrap, banner button), no real server. Numpad Enter cannot be told from Enter (gpui gives both the key name "enter"). The probe before the password question is off under `cfg!(test)`, so no gpui test covers it. "Edit and retry" still offers only host, port and user.

## Follow-ups

- RDP Ctrl+Alt+click reaches the server as a plain click (noted in usage.md).
- Core reports `CaUsedAsEndEntity` only as an opaque error (matched by its name); a webpki upgrade may change that.

- Numpad Enter needs a gpui change to tell the keys apart.
- Edit and retry could offer security and certificate options.
