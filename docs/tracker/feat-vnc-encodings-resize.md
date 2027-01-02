# VNC encodings, quality presets and dynamic resize

- Session: Linux
- Branch: `feat/vnc-encodings-resize`
- State: in review
- Started: 2027-01-02
- Replaces: Build order, item 5 (Remote desktop — PR 20A: VNC encodings and resize)
- Follows: feat-rd-interface
- PR: #500

Implements PR 20A (VNC encodings, quality presets and `ExtendedDesktopSize` dynamic resize):

- Core (`nekoterm-core`): Tight (Fill, JPEG with header-dimension check and `catch_unwind`, Basic with copy/palette/gradient filters and 4 persistent zlib streams), ZRLE (persistent zlib stream, 64×64 tiles), `LastRect`, `ExtendedDesktopSize` / `SetDesktopSize` (single-screen only, unchanged-size suppression for liveness probes), `VncQuality` encoding lists and mid-session `SetVncQuality` renegotiation, strict bounds/pixel/JPEG/zlib limits, fuzz target + seeds (`vnc_session`), `rdbench` example, Docker fixture (`rd-fixture.sh`: TigerVNC 1.15.0 + x11vnc 0.9.17), and pixel-verified real-server tests (`tests/vnc_real.rs`, wired into CI `docker` via `scripts/ci/rd-tests.sh`).
- App (`nekoterm`): `RemoteDesktopPlan::vnc_quality` and `from_vnc` wiring (`quality` parsed leniently, `dynamic_resize` default off); tab-owned `vnc_quality` surviving reconnects and edit-and-retry; `Quality:` strip chip cycling `Lossless -> High -> Medium -> Low` and sending `SetVncQuality` (including during `Phase::Connecting` and retrying if the command channel is full); Auto-resize enabled for VNC (default off) with VNC-specific unavailable tooltip and disconnect-banner toggle notes; bookmark editor VNC **Quality** segmented control and **Resize** checkbox.
- Docs: added `docs/features/remote-desktop.md` and updated `docs/usage.md`.

Verified: `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, full `cargo test --locked --profile ci-unit --workspace`, all `scripts/ci/test-*.sh`, `scripts/ci/cross-windows.sh` (`aarch64-pc-windows-msvc` and `x86_64-pc-windows-msvc`), and real-server Docker `tests/vnc_real.rs` (5/5 passed against TigerVNC 1.15.0 and x11vnc 0.9.17). Measured (`rdbench`, Docker loopback, 800×600 deterministic test pattern, uncompressed 32-bit raw = 1,875 KiB): `high` first frame 127.8 KiB (13.0 ms, 1.1% CPU, 8.1 MiB VmHWM); `lossless` first frame 540.0 KiB (14.7 ms, 0.2% CPU, 8.2 MiB VmHWM). Independent read-only review found 3 confirmed implicit-state issues and 5 plausible issues; all 8 fixed with regression tests. Not covered: on-device Windows GUI run, RealVNC/QEMU servers, and multi-monitor VNC hardware.

## Follow-ups

- PR 20B: RDP base fixes, `drdynvc` multiplexer and graphics pipeline (`MS-RDPEGFX`).
- PR 20C: RDP audio playback (`rdpsnd`) and image clipboard (`CF_DIB` / `PNG`).
- PR 20D: RDP folder sharing (`rdpdr` on `cap-std`, machine-local consent table).
- VNC cursor pseudo-encoding and Extended Clipboard.

## Possible later

- H.264 / AVC420 / AVC444 video codecs for the RDP graphics pipeline (revisit if real Windows testing shows video needs it).
- File clipboard over `cliprdr`.
- Several monitors in remote desktop sessions.
- Classic RDP bitmap caches (revision 1/2, persistent).
