# AltGr characters in terminal panes, and VNC over TLS (VeNCrypt)

- Session: Windows
- Branch: `fix/altgr-and-vnc-tls`
- State: in review
- Started: 2026-12-17
- Replaces: new
- Follows: none
- PR: (not opened yet)

Two items from the v0.2.1 new-user critique (#16: non-US layouts; F6 and F7).

**AltGr.** gpui 0.2.2 on Windows reports AltGr as plain keys (no Ctrl, no Alt) only on the layouts it lists as AltGr
layouts (German, French, Spanish, Polish, Dutch, Portuguese, Swedish, Norwegian, Finnish, Turkish, Russian, Czech,
Hungarian, Slovenian, Slovak, Romanian). On any other layout (Danish, Italian, Swiss, Belgian, Brazilian, ...) it
arrives as Ctrl+Alt with the layout's character as `key_char`. Found by reading the code: (i) the app's shortcut
dispatch already lets such a key through (`ctrl_alt_is_text` in `root.rs`), so Ctrl+Alt+7 is not swallowed when it
types `{`; (ii) the terminal encoder then turned it into ESC and a control code (`{` became `ESC 0x1F`). Fixed in
`keys.rs` (`altgr_text`, used first in `key_to_bytes_with_mode`, Windows only). Tests: the pure decision on every
platform, the encoder on Windows (it failed before the change: `left: [27, 31] right: [123]`), and the unchanged
chord elsewhere. Not covered: a physical non-US keyboard, dead keys, an input method; the Windows-only encoder test
does not run on Linux CI.

**VNC over TLS (VeNCrypt).** `remote_desktop/vnc.rs` now negotiates security type 19, VeNCrypt 0.2, with the
certificate sub-types X509None, X509Vnc and X509Plain, on the RDP TLS stack (rustls, `build_tls_connector`) and the
RDP pin model (`CertPins`, trust on first use, a changed certificate refused before any login, keyed by host and
port; the store and Settings list are shared with RDP). Not done on purpose: TLSNone, TLSVnc and TLSPlain use
anonymous Diffie-Hellman, which rustls does not offer and which gives no protection against a man in the middle;
Plain without TLS is never chosen. The negotiation is split from the login (`negotiate_security`,
`finish_handshake`) so TLS can start in between; `run_on_stream` (tests) refuses VeNCrypt. A server offering both
VeNCrypt and a VNC password stays on the password unless the bookmark accepts self-signed certificates (otherwise an
untrusted certificate would break a connection that worked). App: a VNC bookmark has the same "Accept self-signed
certificates" box (new `VncSession.tls_accept_self_signed`, default off, not written when off) and a User name row,
and the pin and chip code is no longer RDP-only. Errors for unsupported types name what the server offered.
Review fixes: the strip shows the security chosen (new `NegotiatedSecurity` variants, VNC never recorded in `ui.rdp_last_security`); TLS asked for but not offered is refused; X509Plain without a user name says so; one AltGr predicate; shared error and list wording.
Tests: scripted negotiation (sub-type choice, version 0.1 refused, plain and anonymous types refused), and a real
TLS server on loopback with two throwaway certificates in `remote_desktop/testdata/` (first-use pin, matching pin,
changed certificate refused with no login, unpinned self-signed refused, X509Plain login). The negotiation test
failed before the change with "server requires an unsupported VNC security type". Not covered: a real VNC server;
Linux CI runs of the app tests.

## Follow-ups

- Rename the Settings list "Pinned RDP certificates" now that VNC pins are in it.
- VNC encodings (Tight, ZRLE) and RealVNC, MS-Logon and Apple Remote Desktop logins.
- Dead keys and an input method on a physical non-US keyboard.
- Pins are keyed by host and port, so SSH tunnels to localhost (different servers on one forwarded port at different times) collide; this is true of RDP too.
