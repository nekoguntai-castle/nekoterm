# RDP: logon flags xrdp requires

- Session: Windows
- Branch: `fix/rdp-logon-flags-xrdp`
- State: in review
- Started: 2026-12-12
- Replaces: new
- Follows: none
- PR: 349

Found in the on-screen check before v0.2.0: RDP to xrdp (0.10, Alpine) got through TLS and
then the server closed the connection; xrdp logged "received wrong flags, likely decrypt not
working". xrdp refuses a Client Info PDU whose flags lack any bit of its `RDP_LOGON_NORMAL`
(INFO_MOUSE, INFO_DISABLECTRLALTDEL, INFO_UNICODE, INFO_MAXIMIZESHELL); NekoTerm did not send
INFO_DISABLECTRLALTDEL. `encode_client_info_pdu` now sends all four, as mstsc and FreeRDP do.

Test: `remote_desktop::rdp::tests::client_info_flags_carry_every_bit_xrdp_requires` (core, run
on Windows; it failed on the unfixed code with flags 0x271).

Not covered: no Windows RDP server was tried; only xrdp.

## Follow-ups

- Review: the flag meant as INFO_ENABLEWINDOWSKEY is sent as 0x200 (a CompressionTypeMask bit, ignored while INFO_COMPRESSION is off); the real value is 0x100. Not changed in this PR, so the bits sent stay the ones seen working against xrdp; the comments now say what each bit is.

## Second fix: Confirm Active length

With the logon accepted, xrdp dropped the connection at the Confirm Active PDU ("TS_SHARECONTROLHEADER Not enough bytes in the stream: expected 6, remaining 4"). Its totalLength left out numberCapabilities and pad2Octets, so it was 4 bytes short. Test: `remote_desktop::rdp::tests::share_pdus_total_length_is_the_whole_pdu` (failed with 314 vs 318 before the fix).

## Third fix: no 32 bpp session

Then the first bitmap failed ("truncated FGBG mask"): the client asked for a 32 bpp session (supportedColorDepths and RNS_UD_CS_WANT_32BPP_SESSION), and compressed 32 bpp bitmaps are RDP 6.0 planar, not interleaved RLE. The client now asks for 24 bpp at most, and a compressed 32 bpp bitmap is refused with a message that names planar. Test: `remote_desktop::rdp::tests::the_client_does_not_ask_for_32_bpp_and_refuses_planar_bitmaps` (failed before the fix). Follow-up: a planar decoder, if a server ever sends 32 bpp anyway.

## Fourth fix: RLE first scanline per order

Characters typed into an xterm over xrdp were drawn sheared. The interleaved RLE decoder decided "first scanline" per pixel; the reference decides it once per order (a run that starts on the first scanline uses black as the row above for its whole length) and drops a pending foreground insert when the first scanline ends. Test: `remote_desktop::rdp::tests::an_rle_order_that_starts_on_the_first_scanline_keeps_first_line_rules` (failed before the fix). Seen on screen: typed text and `ls -la` output draw cleanly.

## Fifth fix: modifiers and shifted symbols on Windows

On Windows, capitals, shifted symbols and Ctrl or Alt chords never reached the server. gpui on Windows reports Shift, Ctrl and Alt only as `ModifiersChanged`, and with Shift held it names a symbol key by its shifted character ("|", ">"), which had no scancode. `remote_desktop_view.rs`: `on_modifiers_changed` presses and releases the remote Shift, Ctrl and Alt (`modifier_key_changes`, held state in `pressed_keys` so focus loss releases them), and the scancode table maps shifted symbols to their key (US layout, as before). Tests: `remote_desktop_view::tests::{modifier_changes_become_remote_modifier_key_presses, shifted_symbols_map_to_the_key_that_makes_them}` (run on Windows, both failed before the fix) and the gpui test `modifier_changes_press_and_release_the_remote_modifier_keys` (CI only). Seen on screen: `aB1 -_=+|\;:'",.<>/?~``!@#$%^&*()[]{}` typed into `cat` over xrdp arrived exactly, and Ctrl+D ended it.

Not covered: VNC on Windows uses the same handler but was not tried; non-US keyboard layouts send US scancodes for symbols (as before).

## Review fixes (fifth fix)

The independent review found: modifier releases dropped while an overlay held the keyboard (confirmed); a resize cleared held keys without telling the server (confirmed); modifiers held when the pane got focus never sent; AltGr on VNC now sending Ctrl+Alt with the character; a symbol key released after Shift leaving its shifted entry held (plausible). Fixed: releases always go out (`modifier_changes_to_send`), a resize uses `release_held_inputs`, a key press first lines up the remote modifiers with its own (`remote_modifiers_for_key`, which drops Ctrl+Alt for an AltGr character on VNC and keeps Shift for a shifted symbol), and a release finds a shifted entry by scancode (`held_key_for_release`). Tests: `modifier_releases_go_out_even_when_input_is_not_forwarded`, `an_altgr_character_on_vnc_is_sent_without_ctrl_and_alt`, `a_symbol_key_released_after_shift_ends_its_shifted_entry`, `a_shifted_symbol_keeps_the_remote_shift_down` (written with the fixes; the last one after the on-screen recheck showed `|` arriving as `\`), and the resize test in `gpui_tests` now checks the key and button releases (CI only). On screen again after the fixes: `echo Hi A|B`, the full symbol line through `cat` and Ctrl+D arrived exactly over xrdp.

Not fixed: left and right Shift share one entry, so letting go of one while the other is held releases Shift early (minor).
