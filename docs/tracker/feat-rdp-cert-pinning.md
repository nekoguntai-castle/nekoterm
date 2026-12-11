# RDP certificate pinning (trust on first use), bug scrub F-2

- Session: Windows
- Branch: `feat/rdp-cert-pinning`
- State: in review
- Started: 2026-12-10
- Replaces: new
- Follows: none
- PR: not opened yet

Fixes finding F-2 of the bug scrub (decision (a)): once "accept self-signed" was set on an RDP bookmark, any certificate was accepted on every later connect and NLA credentials went into that TLS session.

Now the leaf SHA-256 is pinned per host and port on first accept (machine-local setting `ui.rdp_cert_pins`, a text list of `host:port SHA256:...`; no migration, a missing setting means nothing is pinned). A different certificate is refused inside the TLS handshake, before CredSSP, as `RemoteDesktopError::CertChanged` and shown as a banner with both fingerprints and a "Trust the new certificate and reconnect" button (mouse only; Enter and the letters never trust). The "Unverified TLS" chip stays. Core: `CertPins` trait and `RemoteDesktopConfig::cert_pins`; app: `rdp_pins.rs`.

Review fixes: a damaged settings row for the pins refuses (never first use); only the exact `SHA256:` + 43 base64 form counts as a fingerprint; unreadable or damaged pin data refuses the connection (never "nothing pinned"); the pin is written by one compare and set after the TLS handshake succeeded; accepting self-signed with no pin store is refused; a full list refuses a new host; hosts that cannot round-trip are refused; the pin is read once before connecting.

Not covered: the banner button was not clicked on screen; a connection that is pinned and then fails to authenticate keeps its pin; pins are not listed or revoked in Settings; the records carry no keyed tag (unlike trusted X11 hosts).

## Follow-ups

- A Settings list of pinned RDP certificates with a Forget button.
- A way to list and remove pins (a full list of 256 hosts refuses new ones and tells the user to edit the setting by hand).
