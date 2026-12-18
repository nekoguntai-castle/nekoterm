# Remote desktop input, scrolling and lost-connection fixes (scrub 2, stream 7)

- Session: Windows
- Branch: `fix/scrub2-remote-desktop`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (set when opened)

Six findings from bug scrub 2, one commit each:

- A1f-1: RDP keys with no scancode (accented letters, numpad, and so on) were dropped. They now go as fast-path Unicode keyboard events when the server's Input capability set has `INPUT_FLAG_UNICODE` (the client advertises it too); otherwise one notice per session.
- A1f-2: a touchpad scrolled a full notch per tiny event. `WheelAccumulator` adds fractions up (3 lines or 20 pixels to a notch; a mouse click of a line or more is at least a notch), for RDP and VNC.
- A1f-3: RDP wheel-down was -136, now -120 (0x188).
- A1f-5: no liveness after the handshake. `remote_desktop/liveness.rs`: `LiveReader` notes every byte and fails after 60 s without one; `Prober` sends a one-pixel question after 20 s of silence (RDP Refresh Rect, VNC non-incremental update request). The end shows as `DisconnectReason::ConnectionLost` ("Connection lost", retryable).
- A1f-8: on VNC, Ctrl+Alt held together (AltGr) is held back at the modifiers change; the key decides.
- A1b-1: the VNC bookmark box is now "Require TLS, accept self-signed certificates" (one constant, `VNC_TLS_LABEL`, used by the editor and the refusal text). The stored key `tls_accept_self_signed` is unchanged.

Tests: pure encoders and mappings, a mock RDP server and a mock VNC server over in-memory streams, the liveness timing with a paused clock. Not covered (needs a live server): that real RDP servers answer the one-pixel Refresh Rect on an idle desktop and accept Unicode events; that real VNC servers answer the one-pixel request; touchpad delta sizes gpui reports on real hardware; feel of the scrolling. TCP keep-alive on the socket was not added.

## Follow-ups

- Horizontal wheel events are still not forwarded (RDP has a horizontal wheel flag, VNC buttons 6 and 7).
- Ctrl+Alt with a mouse click on VNC does not carry the two modifiers (A1f-8 trade-off).
- Check the probe and Unicode input against a real Windows RDP server, xrdp, TigerVNC and x11vnc.
