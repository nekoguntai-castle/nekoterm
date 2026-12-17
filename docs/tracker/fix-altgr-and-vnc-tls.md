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
