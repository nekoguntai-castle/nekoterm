//! Real-server VNC integration tests against TigerVNC and x11vnc (tests/fixture/rd-fixture.sh).
//!
//! A missing fixture fails the test unless `NEKOTERM_RD_TESTS=skip`.
#![cfg(all(feature = "remote-desktop", unix))]

use nekoterm_core::remote_desktop::vnc::{VncDecoders, decode_zrle, vnc_des_response};
use nekoterm_core::remote_desktop::{
    DirtyRect, Framebuffer, RemoteDesktopCommand, RemoteDesktopConfig, RemoteDesktopEvent,
    RemoteDesktopProtocol, RemoteDesktopSession, ResizeResult, VncQuality,
};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use zeroize::Zeroizing;

const REF_W: u16 = 800;
const REF_H: u16 = 600;
const TIMEOUT: Duration = Duration::from_secs(20);

struct Fixture {
    runtime: String,
    container: String,
    tigervnc_port: u16,
    x11vnc_port: u16,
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
                runtime: get("FIXTURE_RUNTIME")?,
                container: get("RD_CONTAINER")?,
                tigervnc_port: get("TIGERVNC_PORT")?.parse().ok()?,
                x11vnc_port: get("X11VNC_PORT")?.parse().ok()?,
                password: get("VNC_PASSWORD")?,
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

/// Serialize tests that share the TigerVNC display (`:1`) so resizes and motion frames never
/// collide across parallel test threads.
fn tiger_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

impl Fixture {
    fn paint_display(&self, display: &str, image_path: &str) {
        let status = Command::new(&self.runtime)
            .args([
                "exec",
                "-e",
                &format!("DISPLAY={display}"),
                &self.container,
                "feh",
                "--no-fehbg",
                "--bg-tile",
                image_path,
            ])
            .status()
            .expect("docker exec feh");
        assert!(status.success(), "feh failed for {display} {image_path}");
    }

    fn vnc_config(&self, port: u16, quality: VncQuality) -> RemoteDesktopConfig {
        RemoteDesktopConfig {
            protocol: RemoteDesktopProtocol::Vnc,
            host: "127.0.0.1".into(),
            port,
            password: Some(Zeroizing::new(self.password.clone())),
            width: REF_W,
            height: REF_H,
            vnc_quality: quality,
            connect_timeout: Duration::from_secs(10),
            ..Default::default()
        }
    }
}

/// Exact reference 800x600 BGRA pixels matching `tests/fixture/rd/pattern.py` (phase 0).
fn reference_bgra() -> Vec<u8> {
    const PALETTE6: [[u8; 3]; 6] = [
        [220, 40, 40],
        [40, 200, 60],
        [30, 80, 220],
        [240, 220, 40],
        [200, 40, 200],
        [40, 210, 210],
    ];
    let tri = |v: usize| -> u8 {
        let m = v % 512;
        if m < 256 { m as u8 } else { (511 - m) as u8 }
    };

    let w = usize::from(REF_W);
    let h = usize::from(REF_H);
    let mut out = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            let [r, g, b] = if x < 400 && y < 300 {
                if x < 200 && y < 150 {
                    [220, 40, 40]
                } else if x >= 200 && y < 150 {
                    [40, 200, 60]
                } else if x < 200 {
                    [30, 80, 220]
                } else {
                    [240, 220, 40]
                }
            } else if x >= 400 && y < 300 {
                let lx = x - 400;
                let ly = y;
                [
                    ((lx * 255) / 399) as u8,
                    ((ly * 255) / 299) as u8,
                    (((lx + ly) * 255) / 698) as u8,
                ]
            } else if x < 400 {
                if y < 450 {
                    if ((x / 4) + (y / 4)) % 2 == 0 {
                        [16, 16, 16]
                    } else {
                        [240, 240, 240]
                    }
                } else {
                    PALETTE6[((x / 8) + (y / 8)) % 6]
                }
            } else {
                let lx = x - 400;
                let ly = y - 300;
                [
                    tri(lx * 2 + ly + (lx * ly) / 128),
                    tri(lx + ly * 3 + (lx * lx) / 256),
                    tri(lx * 3 + ly * 2 + (ly * ly) / 192),
                ]
            };
            out.extend_from_slice(&[b, g, r, 0xff]);
        }
    }
    out
}

/// Wait until `ev_rx` has delivered `Connected` and `FrameUpdated` covering the entire `(w, h)`
/// framebuffer (plus a short settle pause for any trailing tiles).
async fn wait_for_full_frame(
    ev_rx: &mut tokio::sync::mpsc::Receiver<RemoteDesktopEvent>,
    expect_w: u16,
    expect_h: u16,
) -> (u16, u16) {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    let mut connected = false;
    let mut covered: Option<DirtyRect> = None;
    let mut dims = (0u16, 0u16);

    loop {
        let full = covered
            .is_some_and(|d| d.x == 0 && d.y == 0 && d.width >= expect_w && d.height >= expect_h);
        let wait_until = if connected && full {
            tokio::time::Instant::now() + Duration::from_millis(250)
        } else {
            deadline
        };
        match tokio::time::timeout_at(wait_until, ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::Connected { width, height, .. })) => {
                connected = true;
                dims = (width, height);
            }
            Ok(Some(RemoteDesktopEvent::FrameUpdated { dirty })) => {
                covered = Some(match covered {
                    Some(c) => c.union(dirty),
                    None => dirty,
                });
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(reason))) => {
                panic!("VNC session disconnected unexpectedly: {reason}");
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("VNC event channel closed before full frame arrived"),
            Err(_) => {
                if connected && full {
                    return dims;
                }
                panic!(
                    "timed out waiting for full frame {expect_w}x{expect_h} (connected={connected}, covered={covered:?})"
                );
            }
        }
    }
}

/// Compute `(mean_abs_channel_delta, max_channel_delta, mismatched_pixels)` over RGB channels.
fn compare_bgra(actual: &[u8], expected: &[u8]) -> (f64, u8, usize) {
    assert_eq!(actual.len(), expected.len());
    let mut sum_diff: u64 = 0;
    let mut max_diff: u8 = 0;
    let mut mismatched = 0usize;
    let pixels = actual.len() / 4;
    for (a, e) in actual
        .as_chunks::<4>()
        .0
        .iter()
        .zip(expected.as_chunks::<4>().0.iter())
    {
        assert_eq!(a[3], 0xff, "alpha must be opaque");
        let db = a[0].abs_diff(e[0]);
        let dg = a[1].abs_diff(e[1]);
        let dr = a[2].abs_diff(e[2]);
        let m = db.max(dg).max(dr);
        if m > 0 {
            mismatched += 1;
        }
        max_diff = max_diff.max(m);
        sum_diff += u64::from(db) + u64::from(dg) + u64::from(dr);
    }
    let mean = sum_diff as f64 / (pixels as f64 * 3.0);
    (mean, max_diff, mismatched)
}

#[tokio::test]
async fn real_tight_lossless_and_zrle_match_reference_pixels_exactly() {
    let f = fixture!();
    let _guard = tiger_lock().lock().await;
    f.paint_display(":1", "/opt/rd/pattern.png");
    let expected = reference_bgra();

    // 1. TigerVNC Tight Lossless -> bit-exact match on all 800x600 pixels
    {
        let (session, mut ev_rx) =
            RemoteDesktopSession::connect(f.vnc_config(f.tigervnc_port, VncQuality::Lossless))
                .expect("connect TigerVNC Lossless");
        let dims = wait_for_full_frame(&mut ev_rx, REF_W, REF_H).await;
        assert_eq!(dims, (REF_W, REF_H));
        let (w, h, pixels) = session.framebuffer().lock().unwrap().snapshot_bgra();
        assert_eq!((w, h), (REF_W, REF_H));
        let (mean, max_d, mismatched) = compare_bgra(&pixels, &expected);
        assert_eq!(
            mismatched, 0,
            "TigerVNC Tight Lossless pixel mismatch: mismatched={mismatched}, mean={mean:.3}, max={max_d}"
        );
        session.disconnect();
    }

    // 2. x11vnc Tight Lossless -> bit-exact match on all 800x600 pixels
    {
        let (session, mut ev_rx) =
            RemoteDesktopSession::connect(f.vnc_config(f.x11vnc_port, VncQuality::Lossless))
                .expect("connect x11vnc Lossless");
        let dims = wait_for_full_frame(&mut ev_rx, REF_W, REF_H).await;
        assert_eq!(dims, (REF_W, REF_H));
        let (w, h, pixels) = session.framebuffer().lock().unwrap().snapshot_bgra();
        assert_eq!((w, h), (REF_W, REF_H));
        let (mean, max_d, mismatched) = compare_bgra(&pixels, &expected);
        assert_eq!(
            mismatched, 0,
            "x11vnc Tight Lossless pixel mismatch: mismatched={mismatched}, mean={mean:.3}, max={max_d}"
        );
        session.disconnect();
    }

    // 3. Direct ZRLE-only RFB capture against real TigerVNC -> decoded via `vnc::decode_zrle`
    {
        let mut sock = TcpStream::connect(("127.0.0.1", f.tigervnc_port))
            .await
            .expect("tcp connect TigerVNC for ZRLE");
        let mut banner = [0u8; 12];
        sock.read_exact(&mut banner).await.unwrap();
        assert!(banner.starts_with(b"RFB "));
        sock.write_all(b"RFB 003.008\n").await.unwrap();

        let n_sec = sock.read_u8().await.unwrap();
        let mut sec_types = vec![0u8; usize::from(n_sec)];
        sock.read_exact(&mut sec_types).await.unwrap();
        assert!(sec_types.contains(&2), "VncAuth required: {sec_types:?}");
        sock.write_all(&[2]).await.unwrap();

        let mut challenge = [0u8; 16];
        sock.read_exact(&mut challenge).await.unwrap();
        let resp = vnc_des_response(&f.password, &challenge);
        sock.write_all(&*resp).await.unwrap();
        assert_eq!(sock.read_u32().await.unwrap(), 0, "VncAuth OK");

        // ClientInit (shared = 1)
        sock.write_all(&[1]).await.unwrap();
        let sw = sock.read_u16().await.unwrap();
        let sh = sock.read_u16().await.unwrap();
        assert_eq!((sw, sh), (REF_W, REF_H));
        let mut pf = [0u8; 16];
        sock.read_exact(&mut pf).await.unwrap();
        let name_len = sock.read_u32().await.unwrap() as usize;
        let mut name = vec![0u8; name_len];
        sock.read_exact(&mut name).await.unwrap();

        // SetPixelFormat = bgra32()
        let set_pf: [u8; 20] = [
            0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0,
        ];
        sock.write_all(&set_pf).await.unwrap();

        // SetEncodings = [ZRLE (16)] ONLY
        let mut set_enc = vec![2, 0, 0, 1];
        set_enc.extend_from_slice(&16i32.to_be_bytes());
        sock.write_all(&set_enc).await.unwrap();

        // Non-incremental FramebufferUpdateRequest for full screen
        let mut req = vec![3, 0, 0, 0, 0, 0];
        req.extend_from_slice(&REF_W.to_be_bytes());
        req.extend_from_slice(&REF_H.to_be_bytes());
        sock.write_all(&req).await.unwrap();

        let mut fb = Framebuffer::new(REF_W, REF_H).unwrap();
        let mut decoders = VncDecoders::new();
        let mut covered: Option<DirtyRect> = None;
        let mut saw_zrle = false;
        let deadline = Instant::now() + TIMEOUT;

        while Instant::now() < deadline {
            let msg = sock.read_u8().await.unwrap();
            assert_eq!(msg, 0, "expected FramebufferUpdate");
            let _pad = sock.read_u8().await.unwrap();
            let n_rects = sock.read_u16().await.unwrap();
            for _ in 0..n_rects {
                let x = sock.read_u16().await.unwrap();
                let y = sock.read_u16().await.unwrap();
                let w = sock.read_u16().await.unwrap();
                let h = sock.read_u16().await.unwrap();
                let enc = sock.read_i32().await.unwrap();
                assert_eq!(enc, 16, "expected ZRLE encoding from TigerVNC");
                saw_zrle = true;
                let comp_len = sock.read_u32().await.unwrap() as usize;
                let mut comp = vec![0u8; comp_len];
                sock.read_exact(&mut comp).await.unwrap();
                let rect = DirtyRect {
                    x,
                    y,
                    width: w,
                    height: h,
                };
                let mut bgra = vec![0u8; usize::from(w) * usize::from(h) * 4];
                decode_zrle(&comp, &mut decoders, rect, &mut bgra).expect("decode_zrle");
                fb.write_bgra_rect(rect, &bgra).unwrap();
                covered = Some(match covered {
                    Some(c) => c.union(rect),
                    None => rect,
                });
            }
            if covered.is_some_and(|c| c.width >= REF_W && c.height >= REF_H) {
                break;
            }
        }
        assert!(saw_zrle, "TigerVNC must have sent ZRLE");
        let (_, _, pixels) = fb.snapshot_bgra();
        let (mean, max_d, mismatched) = compare_bgra(&pixels, &expected);
        assert_eq!(
            mismatched, 0,
            "TigerVNC ZRLE pixel mismatch: mismatched={mismatched}, mean={mean:.3}, max={max_d}"
        );
    }
}

#[tokio::test]
async fn real_tight_lossy_presets_decode_within_expected_pixel_tolerance() {
    let f = fixture!();
    let _guard = tiger_lock().lock().await;
    f.paint_display(":1", "/opt/rd/pattern.png");
    let expected = reference_bgra();

    for (quality, max_mean_delta) in [
        (VncQuality::High, 6.0),
        (VncQuality::Medium, 10.0),
        (VncQuality::Low, 18.0),
    ] {
        let (session, mut ev_rx) =
            RemoteDesktopSession::connect(f.vnc_config(f.tigervnc_port, quality))
                .expect("connect TigerVNC");
        let dims = wait_for_full_frame(&mut ev_rx, REF_W, REF_H).await;
        assert_eq!(dims, (REF_W, REF_H));
        let (_, _, pixels) = session.framebuffer().lock().unwrap().snapshot_bgra();
        let (mean, max_d, _mismatched) = compare_bgra(&pixels, &expected);
        assert!(
            mean <= max_mean_delta,
            "TigerVNC {quality:?} mean channel delta {mean:.2} > {max_mean_delta} (max={max_d})"
        );
        // Verify solid red quadrant interior wasn't channel-swapped or blank
        let red_px = session
            .framebuffer()
            .lock()
            .unwrap()
            .pixel_bgra(100, 75)
            .unwrap();
        assert!(
            red_px[2].abs_diff(220) <= 6
                && red_px[1].abs_diff(40) <= 6
                && red_px[0].abs_diff(40) <= 6,
            "{quality:?} solid red pixel corrupted: {red_px:?}"
        );
        session.disconnect();
    }
}

#[tokio::test]
async fn real_mid_session_quality_switch_survives_live_motion_with_lastrect() {
    let f = fixture!();
    let _guard = tiger_lock().lock().await;
    f.paint_display(":1", "/opt/rd/pattern.png");

    let (session, mut ev_rx) =
        RemoteDesktopSession::connect(f.vnc_config(f.tigervnc_port, VncQuality::High))
            .expect("connect TigerVNC");
    let _ = wait_for_full_frame(&mut ev_rx, REF_W, REF_H).await;

    // Drive real screen changes in the container while switching presets High -> Lossless -> Medium -> Low.
    let runtime = f.runtime.clone();
    let container = f.container.clone();
    let motion_task = tokio::task::spawn_blocking(move || {
        for round in 0..8usize {
            let phase = (round % 4) + 1;
            let _ = Command::new(&runtime)
                .args([
                    "exec",
                    "-e",
                    "DISPLAY=:1",
                    &container,
                    "feh",
                    "--no-fehbg",
                    "--bg-tile",
                    &format!("/opt/rd/motion-{phase}.png"),
                ])
                .status();
            std::thread::sleep(Duration::from_millis(120));
        }
    });

    for q in [VncQuality::Lossless, VncQuality::Medium, VncQuality::Low] {
        session.send(RemoteDesktopCommand::SetVncQuality(q)).await;
        let step_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        let mut updates = 0u32;
        while tokio::time::Instant::now() < step_deadline && updates < 2 {
            match tokio::time::timeout(Duration::from_millis(400), ev_rx.recv()).await {
                Ok(Some(RemoteDesktopEvent::FrameUpdated { .. })) => updates += 1,
                Ok(Some(RemoteDesktopEvent::Disconnected(r))) => {
                    panic!("stream broke during motion + quality switch to {q:?}: {r}");
                }
                Ok(Some(_)) => {}
                Ok(None) => panic!("event channel closed unexpectedly during {q:?}"),
                Err(_) => break,
            }
        }
        assert!(updates > 0, "expected frames after switching to {q:?}");
    }

    motion_task.await.unwrap();

    // Restore static pattern, switch back to Lossless, and verify exact pixel match.
    f.paint_display(":1", "/opt/rd/pattern.png");
    session
        .send(RemoteDesktopCommand::SetVncQuality(VncQuality::Lossless))
        .await;
    // Drain updates until full frame settles after the static repaint.
    let settle_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let expected = reference_bgra();
    let mut matched = false;
    while tokio::time::Instant::now() < settle_deadline {
        match tokio::time::timeout(Duration::from_millis(500), ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::FrameUpdated { .. })) => {
                let (_, _, pixels) = session.framebuffer().lock().unwrap().snapshot_bgra();
                if pixels == expected {
                    matched = true;
                    break;
                }
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(r))) => {
                panic!("stream broke restoring Lossless: {r}");
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("event channel closed"),
            Err(_) => {
                let (_, _, pixels) = session.framebuffer().lock().unwrap().snapshot_bgra();
                if pixels == expected {
                    matched = true;
                    break;
                }
            }
        }
    }
    assert!(
        matched,
        "framebuffer did not converge to exact Lossless reference after mid-session switches"
    );
    session.disconnect();
}

#[tokio::test]
async fn real_tigervnc_extended_desktop_size_resize_and_no_spurious_echo() {
    let f = fixture!();
    let _guard = tiger_lock().lock().await;
    f.paint_display(":1", "/opt/rd/pattern.png");

    let (session, mut ev_rx) =
        RemoteDesktopSession::connect(f.vnc_config(f.tigervnc_port, VncQuality::High))
            .expect("connect TigerVNC");

    let mut supported = false;
    let mut spurious_resize = false;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while tokio::time::Instant::now() < deadline && !supported {
        match tokio::time::timeout_at(deadline, ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::DynamicResizeSupported(v))) => supported = v,
            Ok(Some(RemoteDesktopEvent::Resized { width, height })) => {
                if (width, height) == (REF_W, REF_H) {
                    spurious_resize = true;
                }
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(r))) => panic!("disconnected: {r}"),
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(
        supported,
        "TigerVNC must announce ExtendedDesktopSize support"
    );
    assert!(
        !spurious_resize,
        "initial ExtendedDesktopSize must not emit Resized"
    );

    // Request resize to 1024x600
    session
        .send(RemoteDesktopCommand::RequestResize {
            width: 1024,
            height: 600,
            id: 1,
        })
        .await;

    let mut saw_sent = false;
    let mut saw_resized = false;
    let resize_deadline = tokio::time::Instant::now() + TIMEOUT;
    while tokio::time::Instant::now() < resize_deadline && !(saw_sent && saw_resized) {
        match tokio::time::timeout_at(resize_deadline, ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::ResizeOutcome(o))) if o.id == 1 => {
                assert_eq!(o.result, ResizeResult::Sent { size: (1024, 600) });
                saw_sent = true;
            }
            Ok(Some(RemoteDesktopEvent::Resized { width, height })) => {
                assert_eq!((width, height), (1024, 600));
                saw_resized = true;
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(r))) => panic!("disconnected: {r}"),
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(
        saw_sent && saw_resized,
        "TigerVNC resize to 1024x600 failed"
    );
    {
        let fb = session.framebuffer().lock().unwrap();
        assert_eq!((fb.width(), fb.height()), (1024, 600));
    }

    // Trigger a non-incremental update (via SetVncQuality) which makes TigerVNC repeat
    // ExtendedDesktopSize at 1024x600: must NOT emit a spurious Resized event!
    session
        .send(RemoteDesktopCommand::SetVncQuality(VncQuality::Lossless))
        .await;
    let echo_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_frame_after_echo = false;
    while tokio::time::Instant::now() < echo_deadline {
        match tokio::time::timeout(Duration::from_millis(400), ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::Resized { width, height })) => {
                panic!("spurious Resized({width}x{height}) on unchanged ExtendedDesktopSize echo");
            }
            Ok(Some(RemoteDesktopEvent::FrameUpdated { .. })) => {
                saw_frame_after_echo = true;
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(r))) => panic!("disconnected: {r}"),
            Ok(Some(_)) => {}
            Ok(None) => panic!("event channel closed"),
            Err(_) if saw_frame_after_echo => break,
            Err(_) => {}
        }
    }
    assert!(
        saw_frame_after_echo,
        "expected frame update after non-incremental refresh"
    );

    // Restore 800x600 so subsequent tests see the standard reference geometry.
    session
        .send(RemoteDesktopCommand::RequestResize {
            width: REF_W,
            height: REF_H,
            id: 2,
        })
        .await;
    let restore_deadline = tokio::time::Instant::now() + TIMEOUT;
    while tokio::time::Instant::now() < restore_deadline {
        match tokio::time::timeout_at(restore_deadline, ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::Resized { width, height }))
                if (width, height) == (REF_W, REF_H) =>
            {
                break;
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(r))) => panic!("disconnected: {r}"),
            Ok(Some(_)) => {}
            _ => panic!("failed to restore TigerVNC to {REF_W}x{REF_H}"),
        }
    }
    session.disconnect();
    f.paint_display(":1", "/opt/rd/pattern.png");
}

#[tokio::test]
async fn real_x11vnc_refuses_resize_as_prohibited() {
    let f = fixture!();
    let (session, mut ev_rx) =
        RemoteDesktopSession::connect(f.vnc_config(f.x11vnc_port, VncQuality::High))
            .expect("connect x11vnc");

    // Wait for Connected and initial frame (and ExtendedDesktopSize announcement if sent).
    let init_deadline = tokio::time::Instant::now() + TIMEOUT;
    let mut connected = false;
    let mut saw_frame = false;
    let mut initially_supported = false;
    while tokio::time::Instant::now() < init_deadline {
        let wait = if connected && saw_frame {
            Duration::from_millis(300)
        } else {
            Duration::from_secs(5)
        };
        match tokio::time::timeout(wait, ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::Connected { .. })) => connected = true,
            Ok(Some(RemoteDesktopEvent::DynamicResizeSupported(v))) => initially_supported = v,
            Ok(Some(RemoteDesktopEvent::FrameUpdated { .. })) => saw_frame = true,
            Ok(Some(RemoteDesktopEvent::Disconnected(r))) => panic!("disconnected: {r}"),
            Ok(Some(_)) => {}
            Ok(None) => panic!("channel closed"),
            Err(_) if connected && saw_frame => break,
            Err(_) => {}
        }
    }
    assert!(
        connected && saw_frame,
        "x11vnc did not deliver initial frame"
    );

    session
        .send(RemoteDesktopCommand::RequestResize {
            width: 1024,
            height: 600,
            id: 1,
        })
        .await;

    let mut saw_unsupported = false;
    let mut saw_support_false = !initially_supported;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while tokio::time::Instant::now() < deadline && !(saw_unsupported && saw_support_false) {
        match tokio::time::timeout_at(deadline, ev_rx.recv()).await {
            Ok(Some(RemoteDesktopEvent::ResizeOutcome(o))) if o.id == 1 => {
                if o.result == ResizeResult::Unsupported {
                    saw_unsupported = true;
                }
            }
            Ok(Some(RemoteDesktopEvent::DynamicResizeSupported(false))) => {
                saw_support_false = true;
            }
            Ok(Some(RemoteDesktopEvent::Disconnected(r))) => panic!("disconnected: {r}"),
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(
        saw_unsupported,
        "x11vnc resize request must result in ResizeResult::Unsupported"
    );
    assert!(
        saw_support_false,
        "x11vnc resize refusal must disable DynamicResizeSupported(false)"
    );
    session.disconnect();
}
