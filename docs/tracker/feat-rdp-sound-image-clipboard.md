# RDP sound playback and image clipboard

- Session: Linux
- Branch: `feat/rdp-sound-image-clipboard`
- State: in review
- Started: 2027-01-02
- Replaces: Build order, item 5 (Remote desktop — PR 20C: RDP sound and image clipboard)
- Follows: feat-rdp-gfx-pipeline
- PR: pending (queued behind #502)

Implements PR 20C (RDP audio playback over `rdpsnd` and image clipboard over `cliprdr`):

- Core (`nekoterm-core`): `rdp/rdpsnd.rs` (`SNDC_FORMATS` PCM-only 16-bit LE 1–2 ch 8–48 kHz, `SNDC_TRAINING`, `SNDC_WAVE2` + `SNDC_WAVE`/`SNDWAV`, unconditional `SNDC_WAVECONFIRM`, per-stream software `SNDC_SETVOLUME`, 4/s format-change limit, sink-failure latch, mute immediate close/drain, initial pre-loop mute drain, silent `rdpdr` stub announcing 0 devices after `PAKID_CORE_USER_LOGGEDON` so Windows plays sound); `rdp/cliprdr.rs` (`CB_FORMAT_LIST_RESPONSE` tracking, `CF_DIB` manual 1/4/8/24/32 bpp parser + PNG sanitizer inside `catch_unwind`, on-demand 32 MiB reassembler limit strictly during user-requested image fetch and lowered on completion/failure/discard/local-override/disable/deactivation, explicit `ServerClipboardImageCleared` / `ServerClipboardImageFailed` lifecycle events); fuzz targets `rdp_rdpsnd` and `clipboard_dib` + seeds.
- Store (`nekoterm-store`): `exchange.rs` turns off `clipboard_images` on file import with a warning (preserving it across trusted device sync).
- Audio seam (`crates/nekoterm/src/audio/`): bounded 500 ms `PcmRingBuffer` (never blocks, drops oldest whole frames to preserve stereo L/R alignment), `AppAudioSink` implementing `AudioSink` with one-time `on_unavailable` notification, Linux backend on pure-Rust `pulseaudio = "=0.3.2"` with tuned low-latency `BufferAttr` and bounded stream delete (zero `libasound`), and Windows/macOS backend on `cpal = "=0.18.2"`.
- Image clipboard seam (`crates/nekoterm/src/image_clipboard.rs`): bounded PNG decode/re-encode (`<= 4096x4096`, `<= 8,388,608` px, `<= 36 MiB`, `catch_unwind`), raw-byte hash fast path for focus-in dedup, OS clipboard writes via `arboard = "=3.7.0"` (`wayland-data-control`), Wayland missing data-control detection, GPUI `ClipboardItem` image extraction, and `save_png_to_file` fallback.
- Remote desktop view (`crates/nekoterm/src/remote_desktop_view.rs`): `RemoteDesktopPlan::{play_sound, clipboard_images}`, `EditCarry` dropping `clipboard_images` on target change, tab-owned `audio_muted` toggle (`rd-audio-mute`, works in view-only and survives reconnects), on-demand `"Copy remote image"` (`rd-copy-image`), Wayland `"Save image as..."` fallback (`rd-save-image`), off-UI-thread outbound image re-encoding with `session_gen` stale-write guard, and Private tab manual-only clamping.
- Bookmark editor (`crates/nekoterm/src/editor/{form.rs, mod.rs}`): **Also share images** (`rdp-clip-images`, shown when clipboard mode is not Off) and **Sound / Play remote audio** (`rdp-play-sound`) with round-trip and dirty tracking.
- Dependencies & docs: pinned `arboard`, `pulseaudio`, and `cpal`, updated `docs/licences.md`, `docs/features/remote-desktop.md`, and `docs/usage.md`.

Verified: `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, full `cargo test --locked --profile ci-unit --workspace` (4,032 `nekoterm` + all workspace tests, 0 failed), Docker `tests/rdp_real.rs` (4/4) & `tests/vnc_real.rs` (5/5), fuzz target compilation (`rdp_rdpsnd`, `clipboard_dib`), and `scripts/ci/cross-windows.sh` (`aarch64-pc-windows-msvc` and `x86_64-pc-windows-msvc`). Independent read-only review found 5 confirmed and 3 plausible issues; all 8 fixed with regression tests. Not covered: real Windows server WASAPI/CoreAudio playback timing and real Windows `CF_DIB` clipboard interop.

## Follow-ups

- Verify RDP audio playback (WASAPI / CoreAudio) and real Windows `CF_DIB` clipboard images against Windows servers.
- PR 20D: RDP folder sharing (`rdpdr` on `cap-std`, machine-local consent table).

## Possible later

- H.264 / AVC420 / AVC444 video codecs for the RDP graphics pipeline (revisit if real Windows testing shows video needs it).
- File clipboard over `cliprdr`.
- Several monitors in remote desktop sessions.
- Classic RDP bitmap caches (revision 1/2, persistent).
- Audio input (microphone redirection) and compressed audio codecs (AAC/Opus) over `rdpsnd`.
