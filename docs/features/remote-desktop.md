# Remote desktop (RDP and VNC)

NekoTerm has built-in RDP and VNC clients with no external remote-desktop library. Sessions open in an ordinary tab or
split pane, with a control strip at the top for scaling, view-only mode, clipboard actions, sound mute, dynamic resize,
VNC picture quality, Ctrl+Alt+Del and Reconnect.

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

## RDP graphics pipeline and fast-path output

NekoTerm sends the RDP Extended Info Packet and negotiates fast-path output with multi-fragment reassembly (up to
256 KiB per update), which lets it connect to servers such as FreeRDP's shadow server in addition to xrdp. Dynamic
virtual channels share a single `drdynvc` multiplexer (hosting Display Control and the graphics pipeline; unknown
channels are refused with `0xC0000001`).

The opt-in **RDP graphics pipeline** (`MS-RDPEGFX`) advertises capability sets 8, 8.1, 10 and 10.4 with `SMALL_CACHE`
and `AVC_DISABLED`:

- **Supported codecs**: uncompressed, **Planar**, **ClearCodec**, **RemoteFX Progressive** and **Alpha**. **H.264 /
  AVC** is not advertised or decoded.
- **Opt-in default**: the graphics pipeline is **off by default** until verified against real Windows servers. Enable it
  per bookmark in the editor under **Graphics pipeline** (**Use graphics pipeline (faster, experimental)**). Bookmarks
  that leave the setting untouched follow the app's default; toggling it stores an explicit on/off choice.
- **Decode path**: frames are decoded on a dedicated worker thread behind a bounded queue (8 messages / 32 MiB) so
  keyboard and pointer input stay responsive under heavy updates; codec decoders run inside `catch_unwind`.
- **Unsupported format fallback**: if a server sends a codec NekoTerm cannot show (for example H.264), the session ends
  cleanly with **"This server uses a picture format NekoTerm cannot show"** and a **Reconnect without the graphics
  pipeline** button. Clicking it turns the graphics pipeline off for that tab and reconnects using standard RDP bitmap
  updates without changing the bookmark (no automatic retry loop).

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

## Sound (RDP)

An RDP bookmark can enable **Play remote audio** under **Sound** (off by default) to redirect uncompressed PCM audio
over the `rdpsnd` virtual channel (16-bit signed PCM, mono or stereo, 8 kHz to 48 kHz; AAC and Opus are not used).

- **Per-stream mute and volume**: server volume PDUs adjust only the session's audio stream, never the system volume.
  While sound is enabled, the session strip shows a **Sound: On / Muted** chip; clicking mutes or unmutes the stream
  and is kept across reconnects in that tab. **View-only** does not disable the mute control.
- **Platform audio backends**: Linux uses pure-Rust `pulseaudio` (connecting to PulseAudio or PipeWire's Pulse socket
  with low-latency buffer settings and no `libasound` dependency). Windows and macOS use `cpal` (WASAPI / CoreAudio).
  If no audio server or output device is available, the tab emits one notice and the session continues silently.
- **Windows compatibility**: when sound is enabled without a shared folder, NekoTerm also announces a minimal `rdpdr`
  channel (completing its handshake with no devices) because Windows silences `rdpsnd` unless `rdpdr` is present.

## Clipboard

- **RDP** (`cliprdr`) supports **Off**, **Manual** and **Bidirectional** text modes. Private tabs clamp Bidirectional to
  Manual; View-only disables outbound clipboard.
- **RDP image clipboard**: when RDP clipboard is **Manual** or **Bidirectional**, a bookmark can opt in to **Also share
  images** (off by default). NekoTerm negotiates `PNG` and `CF_DIB` (preferring `PNG`). Remote images are **never**
  fetched automatically on announcement: when the server offers an image, the strip shows **Copy remote image**, which
  fetches, validates, decodes and re-encodes the image as PNG before writing it to the OS clipboard (nothing sent by the
  server reaches the OS clipboard unparsed). Local images sent to the remote desktop are likewise decoded and re-encoded
  as clean PNG, stripping source metadata. Private tabs keep image clipboard manual-only, and edit-and-retry to a
  different host or port drops image sharing.
- **Wayland image clipboard fallback**: OS image writes use `arboard` (`wayland-data-control` on Wayland). If a Wayland
  compositor does not expose the data-control protocol, NekoTerm explains why and shows a **Save image as...** chip in
  the strip so the fetched PNG can be saved directly to a file.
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
- RDP fast-path and `drdynvc`: fast-path multi-fragment reassembly capped at 256 KiB; at most 8 open dynamic channels,
  per-channel reassembly capped (64 KiB for Display Control, 16 MiB for the graphics pipeline) and 32 MiB overall.
- RDP graphics pipeline (`MS-RDPEGFX`): at most 64 surfaces and 16,777,216 pixels (64 MiB) across all surfaces; bitmap
  cache capped at 16 MiB and 4096 slots (`SMALL_CACHE`); ZGFX segments at most 65,535 bytes and 64 MiB total
  decompressed; per-frame painted pixels capped at 8× the output size.
- Clipboard text: capped at 1 MiB and sanitized before reaching the UI or OS clipboard.
- Clipboard images (RDP): capped at 32 MiB encoded payload, 4096 pixels per side and 8,388,608 pixels in total; DIB
  headers are parsed and bounds-checked by hand (1/4/8/24/32 bpp, no embedded JPEG/PNG) and re-encoded as PNG.
- Audio playback (RDP `rdpsnd`): wave PDUs capped at 1 MiB, 500 ms bounded PCM ring buffer (dropping oldest whole frames
  when full to preserve stereo L/R alignment), format changes capped at 4 per second.
- Certificate pin store: up to 256 pinned hosts (refuses new pins when full; never evicts).

## Not yet included

- RDP folder sharing (`rdpdr`) is planned in follow-up work.
- VNC cursor pseudo-encoding, VNC Extended Clipboard, and continuous updates are not implemented.
- RealVNC proprietary login, UltraVNC MS-Logon, Apple Remote Desktop (macOS Remote Management), Tight and RA2 VNC
  security types are not supported; enable standard VNC password or VeNCrypt on the server.
- H.264 / AVC video codecs, file clipboard, multiple monitors and classic RDP bitmap caches are out of scope for now.
- VNC encodings/resize and the RDP graphics pipeline have been tested on Linux against TigerVNC, x11vnc, xrdp and
  FreeRDP shadow (plus scripted mock servers and fuzzing); nothing has been run against real Windows servers or on
  Windows/macOS yet.
