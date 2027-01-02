# RDP base fixes, DVC multiplexer, and graphics pipeline

- Session: Linux
- Branch: `feat/rdp-gfx-pipeline`
- State: in review
- Started: 2027-01-02
- Replaces: Build order, item 5 (Remote desktop — PR 20B: RDP base fixes, DVC multiplexer, and graphics pipeline)
- Follows: feat-vnc-encodings-resize
- PR: #502

Implements PR 20B (RDP base fixes, `drdynvc` multiplexer, and opt-in `MS-RDPEGFX` graphics pipeline):

- Core (`nekoterm-core`): Extended Info Packet (192 bytes), fast-path output with stateful multi-fragment reassembly (256 KiB cap) and multifragment capability (`0x001A`), corrected `INFO_ENABLEWINDOWSKEY` (`0x0100`) / `INFO_NOAUDIOPLAYBACK` (`0x0008_0000`) flags, 32bpp negotiation when `gfx: true` (keeping 24bpp and planar refusal when `gfx: false`) with planar fallback for classic compressed 32bpp bitmaps under `gfx: true`, standalone `drdynvc` multiplexer (`rdp/dvc.rs`) and static-channel dispatch table, `MS-RDPEGFX` pipeline (`rdp/gfx/`) supporting uncompressed, Planar, ClearCodec, RemoteFX Progressive, and Alpha (via pinned `ironrdp-graphics = "=0.12.0"`, AVC disabled, all decoder calls inside `catch_unwind`) with strict surface/cache/ZGFX/per-frame budgets and dedicated bounded decode thread (8 messages / 32 MiB) with back-pressure and liveness activity tracking.
- App (`nekoterm`): `DEFAULT_RDP_GFX = false` (stays off until verified on real Windows), `RemoteDesktopPlan::gfx` wired from `RdpSession::gfx` into `RemoteDesktopConfig::gfx`, terminal `CoreEvent::GraphicsUnsupported { codec }` teardown into `Reason::RdpGraphicsUnsupported { codec }` (`"This server uses a picture format NekoTerm cannot show"`) with `"Reconnect without the graphics pipeline"` primary action (delegates via `ask_reconnect` so bookmark/vault/external-secret reload works, keeps `gfx` off for the same host/port without modifying the bookmark, clears on edit-and-retry target change), and bookmark editor **Graphics pipeline** checkbox (`rdp_gfx: Option<bool>`, untouched stays `None`).
- Fuzz, fixture, E2E & docs: added `rdp_gfx` fuzz target + seeds, extended `rd-fixture.sh` with xrdp 0.10.1 + FreeRDP 3.15.0 shadow, added pixel-verified `tests/rdp_real.rs` and `scripts/e2e-remote-desktop.sh` (`mixed` group), updated `docs/features/remote-desktop.md`, `docs/usage.md`, and regenerated `docs/licences.md`.

Verified: `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, full `cargo test --locked --profile ci-unit --workspace`, all `scripts/ci/test-*.sh`, `scripts/ci/check-no-test-hooks.sh --check-features`, `scripts/ci/cross-windows.sh` (`aarch64-pc-windows-msvc` and `x86_64-pc-windows-msvc`), Docker `tests/rdp_real.rs` (4/4) & `tests/vnc_real.rs` (5/5), and `scripts/e2e-remote-desktop.sh` (14/14, screenshots visually verified). Measured (`rdbench`, 800×600 static reference pattern, 3 s, Docker loopback): xrdp classic 820.1 KiB RX / 0.3% CPU / 8.4 MiB VmHWM vs xrdp GFX 201.2 KiB RX (4.1× reduction) / 0.8% CPU / 23.7 MiB VmHWM; FreeRDP shadow classic 314.5 KiB RX / 0.2% CPU / 8.4 MiB VmHWM vs FreeRDP shadow GFX 127.2 KiB RX (2.5× reduction) / 0.5% CPU / 23.6 MiB VmHWM. Independent read-only review found 6 confirmed and 4 plausible issues; all 10 fixed with regression tests. Not covered: real Windows RDP server verification (why `DEFAULT_RDP_GFX` stays `false`) and on-device Windows GUI run.

## Follow-ups

- Verify the RDP graphics pipeline against real Windows servers, then flip `DEFAULT_RDP_GFX` to `true` once verified.
- PR 20C: RDP audio playback (`rdpsnd`) and image clipboard (`CF_DIB` / `PNG`).
- PR 20D: RDP folder sharing (`rdpdr` on `cap-std`, machine-local consent table).

## Possible later

- H.264 / AVC420 / AVC444 video codecs for the RDP graphics pipeline (revisit if real Windows testing shows video needs it).
- File clipboard over `cliprdr`.
- Several monitors in remote desktop sessions.
- Classic RDP bitmap caches (revision 1/2, persistent).
