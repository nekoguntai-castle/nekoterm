# Remote desktop (RDP and VNC)

NekoTerm has built-in RDP and VNC clients with no external remote-desktop library. Sessions open in an ordinary tab or
split pane, with a control strip at the top for scaling, view-only mode, clipboard actions, dynamic resize, VNC picture
quality, Ctrl+Alt+Del and Reconnect.

## VNC encodings and picture quality

NekoTerm offers encodings in order: **Tight**, **ZRLE**, **Zlib**, **CopyRect** and **Raw**, together with
**DesktopSize**, **LastRect** and **ExtendedDesktopSize**. Tight leads because it carries JPEG for photographic areas
while keeping text and flat regions palette-coded and sharp.

The quality preset sets the Tight JPEG level and zlib compression level:

| Preset | JPEG level | Compression | When to use it |
| --- | --- | --- | --- |
| Lossless | off | 6 | Exact pixels; no JPEG artefacts |
| High (default) | 8 | 2 | LAN and normal use; JPEG for photos, sharp text |
| Medium | 6 | 6 | Slower links |
| Low | 2 | 9 | Very slow links |

Choose the starting preset in the bookmark editor under **Quality**. While a VNC tab is open, click the **Quality** chip
in the strip (`Quality: High`, etc.) to cycle through `Lossless`, `High`, `Medium` and `Low`. Changing the preset sends a
new `SetEncodings` and requests a full screen refresh; the tab keeps the chosen preset across reconnects.

## Dynamic resize

- **RDP** negotiates Display Control (`Microsoft::Windows::RDS::DisplayControl`) and starts with **Auto-resize** on
  unless turned off in the bookmark.
- **VNC** supports **ExtendedDesktopSize** (`SetDesktopSize`, single-screen desktops only). **Auto-resize** is **off by
  default** for VNC because resizing a VNC desktop changes it for everyone connected to that session. Turn it on per
  bookmark with **Resize remote desktop to fit pane**, or toggle **Auto-resize** in the tab strip.

When the server does not advertise resize support, refuses a resize, or exposes more than one screen on VNC, the
**Auto-resize** chip is disabled and its tooltip says why. Turning **Auto-resize** off or switching on **View-only**
cancels any resize in flight. The tab keeps its strip toggles (**Auto-resize**, **Scale**, **View-only**) across
reconnects and notes on the disconnect banner when they differ from the bookmark.

## Security and certificates

- **RDP** uses TLS with either **Auto (NLA / TLS)**, **NLA only** (CredSSP) or **TLS only**; plaintext RDP is never
  used. The strip shows whether the server negotiated `NLA` or `TLS only`, and NekoTerm notices if a bookmark that
  previously used NLA drops to plain TLS.
- **VNC** supports **None** and **VNC password** (RFB 3.3, 3.7, 3.8; weak DES challenge, not encrypted — use only on
  trusted networks) and **VeNCrypt 0.2** with a server certificate (`X509None`, `X509Vnc`, `X509Plain`). Anonymous
  VeNCrypt (`TLS*`) and unencrypted `Plain` are refused.
- **Certificate pinning**: by default the system must trust the server's certificate. Enabling **Accept self-signed
  certificates** (RDP) or **Require TLS, accept self-signed certificates** (VNC) pins the first leaf certificate's
  SHA-256 fingerprint for that host name and port under **Settings → Security → Pinned certificates (RDP, VNC)**
  (machine-local, never exported or synced). A different certificate later is refused before any password is sent, with
  a **Certificate changed** review window showing old and new fingerprints.

## Clipboard

- **RDP** (`cliprdr`) supports **Off**, **Manual** and **Bidirectional** text modes. Private tabs clamp Bidirectional to
  Manual; View-only disables outbound clipboard.
- **VNC** is manual only: **Send clipboard** sends local text and **Copy remote clipboard** copies text received from
  the server. VNC cut text is Latin-1 only; characters outside Latin-1 arrive as `?` and the tab warns when that
  happens.

## Input and liveness

- **Scale: Fit / 1:1** scales the remote desktop to the pane or displays it at native pixel size with scrollbars.
- **View-only** blocks keyboard and pointer input (and outbound clipboard and auto-resize) without closing the session.
- **Typing and scrolling**: RDP sends US-layout scancodes for ASCII characters and Unicode events for non-ASCII
  characters; VNC sends X11 keysyms directly. Both forward horizontal scroll wheels and handle AltGr without leaving
  modifiers stuck.
- **Dead-link detection**: after 20 seconds without bytes from the server, NekoTerm sends a one-pixel refresh probe
  (where the server supports it) and marks the connection lost after 60 seconds of silence, backed by TCP keep-alive.

## Limits

- Framebuffer size: up to 4096 pixels per side and 8,388,608 pixels in total (32 MiB BGRA).
- Compressed stream payloads: capped at 16 MiB per update; JPEG rectangles capped at 4 MiB and checked against the
  rectangle dimensions before decoding.
- VNC updates: capped at 4096 rectangles per update (65535 is accepted only as the `LastRect` marker, still capped at
  4096 decoded rectangles) plus a per-update decoded-pixel budget.
- Clipboard text: capped at 1 MiB and sanitized before reaching the UI or OS clipboard.
- Certificate pin store: up to 256 pinned hosts (refuses new pins when full; never evicts).

## Not yet included

- RDP graphics pipeline (`MS-RDPEGFX`), audio playback (`rdpsnd`), image clipboard (`CF_DIB` / `PNG`) and folder sharing
  (`rdpdr`) are planned in follow-up work.
- VNC cursor pseudo-encoding, VNC Extended Clipboard, and continuous updates are not implemented.
- RealVNC proprietary login, UltraVNC MS-Logon, Apple Remote Desktop (macOS Remote Management), Tight and RA2 VNC
  security types are not supported; enable standard VNC password or VeNCrypt on the server.
- H.264 video codecs, file clipboard, multiple monitors and classic RDP bitmap caches are out of scope for now.
- VNC encodings and resize have been tested on Linux against TigerVNC and x11vnc (plus scripted mock servers and
  fuzzing); nothing has been run on Windows or macOS yet.
