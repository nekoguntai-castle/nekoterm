# Remote desktop input, scrolling and lost-connection fixes (scrub 2, stream 7)

- Session: Windows
- Branch: `fix/scrub2-remote-desktop`
- State: in review
- Started: 2026-12-18
- Replaces: new
- Follows: none
- PR: (set when opened)

Six findings from bug scrub 2, one commit each (round 0), then the review round 1 fixes F1 to F6 below:

- A1f-1: RDP keys with no scancode (accented letters, numpad, and so on) were dropped. They now go as fast-path Unicode keyboard events when the server's Input capability set has `INPUT_FLAG_UNICODE` (the client advertises it too); otherwise one notice per session.
- A1f-2: a touchpad scrolled a full notch per tiny event. `WheelAccumulator` adds fractions up (20 pixels to a notch; a click is an event of at least the system's lines-to-a-notch, see F3), for RDP and VNC.
- A1f-3: RDP wheel-down was -136, now -120 (0x188).
- A1f-5: no liveness after the handshake. `remote_desktop/liveness.rs`: `LiveReader` notes every byte and fails after 60 s without one; `Prober` sends a one-pixel question after 20 s of silence (RDP Refresh Rect, VNC non-incremental update request). The end shows as `DisconnectReason::ConnectionLost` ("Connection lost", retryable).
- A1f-8: on VNC, Ctrl+Alt held together (AltGr) is held back at the modifiers change; the key decides.
- A1b-1: the VNC bookmark box is now "Require TLS, accept self-signed certificates" (one constant, `VNC_TLS_LABEL`, used by the editor and the refusal text). The stored key `tls_accept_self_signed` is unchanged.

Tests: pure encoders and mappings, a mock RDP server and a mock VNC server over in-memory streams, the liveness timing with a paused clock. Not covered (needs a live server): that real RDP servers answer the one-pixel Refresh Rect on an idle desktop and accept Unicode events; that real VNC servers answer the one-pixel request; touchpad delta sizes gpui reports on real hardware; feel of the scrolling. 

Review round 1:

- F1: the RDP probe and the 60 s limit apply only to a server whose General capability set has `refreshRectSupport` (body offset 18); any other server is never probed or cut for being idle (also after a reactivation). Both protocols turn on TCP keep-alive (30 s idle, 5 s interval, 6 tries where the system lets them be set; only the on/off state can be tested on a real socket).
- F2 (pre-existing bug): the client General capability set had `extraFlags` (0x040D) at body offset 12 instead of 10. Now both offsets are 0, as servers saw before (no fast-path output, no auto-reconnect, which is not implemented); the byte test checks every field.
- F3: a wheel event counts as a click only when it is a whole notch (the system's lines setting, read on Windows with `SPI_GETWHEELSCROLLLINES`, 3 elsewhere); smaller ones add up; leftover is dropped after 1 s.
- F4: on RDP, a Unicode key event typed with Ctrl+Alt held (AltGr) releases them first; the next key sync presses them again.
- F5: the once-per-session notice offers "Paste it instead." only when the clipboard is on for the session.
- F6: the lost link is a typed `RemoteDesktopError::ConnectionLost` (set by a flag in the liveness reader), not a match on error text.

Still needs a live server: that a real Windows RDP server and xrdp send `refreshRectSupport` and answer the probe on an idle desktop, and that a server without it stays up; that a real dead link (cable pulled, sleep) ends with "Connection lost" through the keep-alive within about a minute when no probe is possible; Unicode input and AltGr on a real server with a non-US layout; wheel sizes on real hardware (mouse with 1, 3, 10 lines per notch; precision touchpad); the paste notice with the clipboard on and off.
## Follow-ups

- Horizontal wheel events are still not forwarded (RDP has a horizontal wheel flag, VNC buttons 6 and 7).
- Ctrl+Alt with a mouse click on VNC does not carry the two modifiers (A1f-8 trade-off).
- Check the probe and Unicode input against a real Windows RDP server, xrdp, TigerVNC and x11vnc.
- Turn on fast-path output (0x0405) after trying it against a real Windows server, xrdp and FreeRDP.
