//! Real-server RDP integration tests against xrdp (classic + MS-RDPEGFX + MS-RDPEDISP) and
//! FreeRDP shadow (Fast-Path + MS-RDPEGFX Progressive) using `tests/fixture/rd-fixture.sh`.
//!
//! A missing fixture fails the test unless `NEKOTERM_RD_TESTS=skip`.
#![cfg(all(feature = "remote-desktop", unix))]

use nekoterm_core::remote_desktop::{
    RdpSecurityMode, RemoteDesktopCommand, RemoteDesktopConfig, RemoteDesktopEvent,
    RemoteDesktopProtocol, RemoteDesktopSession, ResizeResult,
};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use zeroize::Zeroizing;

const REF_W: u16 = 800;
const REF_H: u16 = 600;
const TIMEOUT: Duration = Duration::from_secs(25);

/// Sample points well inside each of the 4 solid-color quadrants in `tests/fixture/rd/pattern.py`
/// (phase 0), avoiding borders so lossy wavelet/chroma coding stays tightly within tolerance.
/// Each entry is `(x, y, expected_rgb, label)`.
const SOLID_QUADRANTS: [(u16, u16, [u8; 3], &str); 4] = [
    (100, 75, [220, 40, 40], "red"),
    (300, 75, [40, 200, 60], "green"),
    (100, 225, [30, 80, 220], "blue"),
    (300, 225, [240, 220, 40], "yellow"),
];

struct Fixture {
    xrdp_port: u16,
    shadow_port: u16,
    user: String,
    password: String,
}

fn fixture() -> Option<&'static Fixture> {
    static F: OnceLock<Option<Fixture>> = OnceLock::new();
    F.get_or_init(|| {
        if std::env::var("NEKOTERM_RD_TESTS").is_ok_and(|v| v.eq_ignore_ascii_case("skip")) {
            eprintln!("SKIP (NEKOTERM_RD_TESTS=skip)");
            return None;
        }
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/rd-fixture.sh");
        let out = Command::new("bash").arg(&script).arg("start").output().ok();
        let vars: HashMap<String, String> = out
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter_map(|l| l.split_once('='))
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let get = |k: &str| vars.get(k).cloned();
        let found = || {
            Some(Fixture {
                xrdp_port: get("XRDP_PORT")?.parse().ok()?,
                shadow_port: get("SHADOW_PORT")?.parse().ok()?,
                user: get("RDP_USER")?,
                password: get("RDP_PASSWORD")?,
            })
        };
        Some(found().expect(
            "the remote-desktop fixture is unavailable (needs docker, see tests/fixture/rd-fixture.sh; \
             NEKOTERM_RD_TESTS=skip skips on purpose)",
        ))
    })
    .as_ref()
}

macro_rules! fixture {
    () => {
        match fixture() {
            Some(f) => f,
            None => return,
        }
    };
}

/// Serialize xrdp tests because xrdp-sesman reuses a single Xorg session for user `tester`.
fn xrdp_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Serialize FreeRDP shadow tests so concurrent clients do not collide on `:5`.
fn shadow_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

impl Fixture {
    fn xrdp_config(&self, gfx: bool) -> RemoteDesktopConfig {
        RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: self.xrdp_port,
            username: Some(self.user.clone()),
            password: Some(Zeroizing::new(self.password.clone())),
            width: REF_W,
            height: REF_H,
            security_mode: RdpSecurityMode::Auto,
            cert_verifier: Some(Arc::new(|_| Ok(()))),
            gfx,
            connect_timeout: Duration::from_secs(15),
            ..Default::default()
        }
    }

    fn shadow_config(&self, gfx: bool) -> RemoteDesktopConfig {
        RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Rdp,
            host: "127.0.0.1".into(),
            port: self.shadow_port,
            username: Some(self.user.clone()),
            password: Some(Zeroizing::new(self.password.clone())),
            width: REF_W,
            height: REF_H,
            security_mode: RdpSecurityMode::TlsOnly,
            cert_verifier: Some(Arc::new(|_| Ok(()))),
            gfx,
            connect_timeout: Duration::from_secs(15),
            ..Default::default()
        }
    }
}

/// Check whether all 4 solid-color quadrants of `pattern.py` match in BGRA within `tol` per channel.
/// Returns `Ok(())` on match, or a diagnostic description of the current sampled pixels.
fn check_quadrants_bgra(session: &RemoteDesktopSession, tol: u8) -> Result<(), String> {
    let fb = session.framebuffer().lock().unwrap();
    let mut diffs = Vec::new();
    for (x, y, [er, eg, eb], name) in SOLID_QUADRANTS {
        let Some([b, g, r, a]) = fb.pixel_bgra(x, y) else {
            return Err(format!(
                "quadrant {name} ({x},{y}) out of bounds for {}x{}",
                fb.width(),
                fb.height()
            ));
        };
        if a != 0xff || r.abs_diff(er) > tol || g.abs_diff(eg) > tol || b.abs_diff(eb) > tol {
            diffs.push(format!(
                "{name}@({x},{y}): got bgra=[{b},{g},{r},{a}] expected rgb=[{er},{eg},{eb}] (tol={tol})"
            ));
        }
    }
    if diffs.is_empty() {
        Ok(())
    } else {
        Err(diffs.join("; "))
    }
}

/// Wait until the session connects and decoded pixels match all 4 solid-color quadrants of
/// `pattern.py` within `tol`. Also returns whether `DynamicResizeSupported(true)` was observed
/// during startup.
async fn wait_for_pattern_quadrants(
    session: &RemoteDesktopSession,
    ev_rx: &mut tokio::sync::mpsc::Receiver<RemoteDesktopEvent>,
    tol: u8,
) -> (u16, u16, bool, u32) {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let mut connected = false;
    let mut dims = (0u16, 0u16);
    let mut resize_supported = false;
    let mut frames = 0u32;

    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::Connected { width, height, .. })) => {
                connected = true;
                dims = (width, height);
            }
            Ok(Some(RemoteDesktopEvent::DynamicResizeSupported(v))) => {
                resize_supported = v;
            }
            Ok(Some(RemoteDesktopEvent::FrameUpdated { .. })) => {
                frames += 1;
                if connected && check_quadrants_bgra(session, tol).is_ok() {
                    return (dims.0, dims.1, resize_supported, frames);
                }
            }
            Ok(Some(RemoteDesktopEvent::Resized { width, height })) => {
                dims = (width, height);
            }
            Ok(Some(RemoteDesktopEvent::GraphicsUnsupported { codec })) => {
                panic!("RDP graphics pipeline rejected by server: {codec}");
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(reason))) => {
                panic!("RDP session disconnected unexpectedly: {reason}");
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("RDP event channel closed before pattern matched"),
            Err(_) => break,
        }
    }

    let detail = check_quadrants_bgra(session, tol).unwrap_err();
    panic!(
        "timed out waiting for reference pattern quadrants (connected={connected}, dims={dims:?}, frames={frames}): {detail}"
    );
}

#[tokio::test]
async fn real_xrdp_classic_bitmaps_match_reference_pattern() {
    let f = fixture!();
    let _guard = xrdp_lock().lock().await;

    let (session, mut ev_rx) =
        RemoteDesktopSession::connect(f.xrdp_config(false)).expect("connect xrdp classic");
    let (w, h, _resize, frames) = wait_for_pattern_quadrants(&session, &mut ev_rx, 8).await;
    assert_eq!((w, h), (REF_W, REF_H));
    assert!(frames > 0, "expected at least one classic bitmap frame");

    // Verify gradient interior pixel in top-right quadrant (500, 150) is non-black and matches
    // `pattern.py`: lx=100, ly=150 -> r=63, g=127, b=91.
    let grad = session
        .framebuffer()
        .lock()
        .unwrap()
        .pixel_bgra(500, 150)
        .expect("gradient pixel");
    assert_eq!(grad[3], 0xff, "alpha must be opaque");
    assert!(
        grad[2].abs_diff(63) <= 12 && grad[1].abs_diff(127) <= 12 && grad[0].abs_diff(91) <= 12,
        "xrdp classic gradient pixel mismatch at (500,150): bgra={grad:?}"
    );

    session.disconnect();
}

#[tokio::test]
async fn real_xrdp_gfx_pipeline_decodes_pixels_and_resizes_once() {
    let f = fixture!();
    let _guard = xrdp_lock().lock().await;

    let (session, mut ev_rx) =
        RemoteDesktopSession::connect(f.xrdp_config(true)).expect("connect xrdp gfx");
    let (w, h, mut resize_supported, frames) =
        wait_for_pattern_quadrants(&session, &mut ev_rx, 12).await;
    assert_eq!((w, h), (REF_W, REF_H));
    assert!(frames > 0, "expected at least one GFX frame");

    // Wait for MS-RDPEDISP DynamicResizeSupported(true) if not already received.
    let disp_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !resize_supported && tokio::time::Instant::now() < disp_deadline {
        match tokio::time::timeout_at(disp_deadline, ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::DynamicResizeSupported(v))) => {
                resize_supported = v;
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(r))) => {
                panic!("xrdp GFX disconnected while waiting for DisplayControl: {r}");
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(
        resize_supported,
        "xrdp GFX session must announce DynamicResizeSupported(true)"
    );

    // Request live resize to 1024x600.
    session
        .send(RemoteDesktopCommand::RequestResize {
            width: 1024,
            height: 600,
            id: 1,
        })
        .await;

    let mut saw_sent = false;
    let mut resized_1024_count = 0u32;
    let mut saw_post_resize_frame = false;
    let resize_deadline = tokio::time::Instant::now() + TIMEOUT;
    while tokio::time::Instant::now() < resize_deadline {
        let wait_until = if saw_sent && resized_1024_count >= 1 && saw_post_resize_frame {
            tokio::time::Instant::now() + Duration::from_millis(800)
        } else {
            resize_deadline
        };
        match tokio::time::timeout_at(wait_until, ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::ResizeOutcome(o))) if o.id == 1 => {
                assert_eq!(o.result, ResizeResult::Sent { size: (1024, 600) });
                saw_sent = true;
            }
            Ok(Some(RemoteDesktopEvent::Resized { width, height })) => {
                assert_eq!(
                    (width, height),
                    (1024, 600),
                    "unexpected Resized geometry during 1024x600 resize"
                );
                resized_1024_count += 1;
            }
            Ok(Some(RemoteDesktopEvent::FrameUpdated { .. })) => {
                if resized_1024_count >= 1 {
                    saw_post_resize_frame = true;
                }
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(r))) => {
                panic!("xrdp GFX disconnected during resize: {r}");
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("event channel closed during resize"),
            Err(_) => break,
        }
    }

    assert!(saw_sent, "expected ResizeResult::Sent for 1024x600");
    assert_eq!(
        resized_1024_count, 1,
        "expected exactly one Resized(1024x600) event (no duplicate same-size Resized)"
    );
    {
        let fb = session.framebuffer().lock().unwrap();
        assert_eq!((fb.width(), fb.height()), (1024, 600));
    }

    // Restore 800x600 so subsequent tests reconnecting to tester's session see 800x600.
    session
        .send(RemoteDesktopCommand::RequestResize {
            width: REF_W,
            height: REF_H,
            id: 2,
        })
        .await;
    let restore_deadline = tokio::time::Instant::now() + TIMEOUT;
    let mut restored = false;
    while tokio::time::Instant::now() < restore_deadline {
        match tokio::time::timeout_at(restore_deadline, ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::Resized { width, height }))
                if (width, height) == (REF_W, REF_H) =>
            {
                restored = true;
                break;
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(r))) => {
                panic!("xrdp GFX disconnected while restoring 800x600: {r}");
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(restored, "failed to restore xrdp GFX desktop to 800x600");

    session.disconnect();
}

#[tokio::test]
async fn real_freerdp_shadow_fastpath_connects_and_decodes() {
    let f = fixture!();
    let _guard = shadow_lock().lock().await;

    let (session, mut ev_rx) = RemoteDesktopSession::connect(f.shadow_config(false))
        .expect("connect FreeRDP shadow fast-path");
    let (w, h, _resize, frames) = wait_for_pattern_quadrants(&session, &mut ev_rx, 10).await;
    assert_eq!((w, h), (REF_W, REF_H));
    assert!(frames > 0, "expected at least one Fast-Path frame");

    session.disconnect();
}

#[tokio::test]
async fn real_freerdp_shadow_gfx_pipeline_decodes_pixels() {
    let f = fixture!();
    let _guard = shadow_lock().lock().await;

    let (session, mut ev_rx) =
        RemoteDesktopSession::connect(f.shadow_config(true)).expect("connect FreeRDP shadow GFX");
    let (w, h, _resize, frames) = wait_for_pattern_quadrants(&session, &mut ev_rx, 14).await;
    assert_eq!((w, h), (REF_W, REF_H));
    assert!(frames > 0, "expected at least one GFX Progressive frame");

    session.disconnect();
}
