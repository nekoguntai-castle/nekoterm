# Deeper RDP and VNC support: shared interfaces and bookmark fields

- Session: Linux
- Branch: `feat/rd-interface`
- State: in review
- Started: 2027-01-02
- Replaces: Build order, item 5 (Remote desktop — groundwork for PR 20 split A–D)
- Follows: none
- PR: #499

Adds the shared interface types and additive bookmark fields for the four follow-up remote desktop PRs (A: VNC encodings and resize, B: RDP base fixes + DVC multiplexer + graphics pipeline, C: sound and image clipboard, D: folder sharing), with no behavioural change yet:

- `nekoterm-store`: additive optional fields omitted at their defaults on `RdpSession` (`gfx: Option<bool>`, `play_sound: bool`, `clipboard_images: bool`) and `VncSession` (`quality: String`, `dynamic_resize: bool`), keeping wire compatibility with older builds and existing bookmark hashes (both `""` and `"high"` omit `quality` on serialization and produce identical sync hashes; control characters and >64-byte values are rejected by `VncSession::problem()`).
- `nekoterm-core`: `VncQuality`, `PcmFormat`, `AudioSink`, `RemoteDesktopConfig` fields (`gfx`, `audio`, `clipboard_images`, `vnc_quality`), `RemoteDesktopEvent` variants (`ServerClipboardImageOffered`, `ServerClipboardImage`, `GraphicsUnsupported`, `FolderActivity`, `FolderSharingStopped`), and `RemoteDesktopCommand` variants (`ClientClipboardImage`, `RequestClipboardImage`, `SetAudioMuted`, `StopFolderSharing`, `SetVncQuality`). Manual `Debug` on `RemoteDesktopEvent` and `RemoteDesktopCommand` redacts clipboard text and bounds image byte summaries. `SharedFolder` (which depends on `cap-std`) is deferred to the folder-sharing PR (D) so this PR adds zero dependencies.

Verified: `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, full `cargo test --locked --profile ci-unit --workspace`, and `scripts/ci/cross-windows.sh` for `aarch64-pc-windows-msvc` and `x86_64-pc-windows-msvc`. Independent read-only review found 2 confirmed and 4 plausible issues (unredacted/unbounded clipboard `Debug`, `""` vs `"high"` `VncSession::quality` serialization/sync-hash drift, `..Default::default()` relaxing exhaustiveness in `remote_desktop_view.rs`, `GraphicsUnsupported` terminal lifecycle docs, wildcard `_ => {}` in RDP `wait_for_reactivation`, and `VncSession::quality` validation); all 6 fixed with regression tests. Not covered: runtime behaviour for the new interfaces (lands in PRs A–D).

## Follow-ups

- PR A: VNC Tight/ZRLE/LastRect/ExtendedDesktopSize, quality presets, dynamic resize, Docker fixture, `docs/features/remote-desktop.md`.
- PR B: RDP Extended Info Packet, fast-path multifragment, `drdynvc` multiplexer, graphics pipeline (`ironrdp-graphics`, AVC disabled, default off until verified on real Windows).
- PR C: RDP sound (`rdpsnd`) and image clipboard (`CF_DIB` / `PNG`).
- PR D: RDP folder sharing (`rdpdr` on `cap-std`, machine-local consent table, security review).

## Possible later

- H.264 / AVC420 / AVC444 video codecs for RDP graphics pipeline (revisit if real Windows testing shows video needs it).
- File clipboard over `cliprdr`.
- Multi-monitor remote desktop sessions.
- Classic RDP bitmap caches (revision 1/2, persistent).
