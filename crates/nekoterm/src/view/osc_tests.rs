//! GPUI view tests for OSC 52 clipboard writes/refusals and terminal notification events.

use super::*;
use crate::notifications::NotifyMode;
use crate::osc52::Osc52Mode;
use crate::session::{EventSource, Session, SessionEvent};
use bytes::Bytes;
use gpui::{
    AppContext as _, ClipboardItem, Entity, IntoElement, ParentElement, Render, Styled,
    TestAppContext, VisualTestContext, div, size,
};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

struct RecordingSession {
    writes: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Session for RecordingSession {
    fn write(&self, data: &[u8]) {
        self.writes.lock().unwrap().push(data.to_vec());
    }
    fn resize(&self, _cols: u16, _rows: u16) {}
    fn close(&self) {}
}

struct Events(Receiver<SessionEvent>);

impl EventSource for Events {
    fn recv(&mut self) -> Option<SessionEvent> {
        self.0.recv().ok()
    }
}

struct Probe {
    term: Entity<TerminalView>,
}

impl Render for Probe {
    fn render(&mut self, _w: &mut gpui::Window, _cx: &mut gpui::Context<Self>) -> impl IntoElement {
        div().size_full().child(self.term.clone())
    }
}

type Writes = Arc<Mutex<Vec<Vec<u8>>>>;

fn rig(
    cx: &mut TestAppContext,
    osc52: Osc52Mode,
    notifications: NotifyMode,
) -> (
    Entity<TerminalView>,
    Sender<SessionEvent>,
    Writes,
    &mut VisualTestContext,
) {
    let (out, rx) = channel();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let session = Arc::new(RecordingSession {
        writes: writes.clone(),
    });
    let term = cx.update(|cx| {
        cx.new(|cx| {
            let settings = TermSettings {
                osc52,
                notifications,
                ..TermSettings::default()
            };
            TerminalView::from_connected_with(
                settings,
                Arc::new(Theme::default()),
                "osc-probe".into(),
                Connected {
                    session,
                    events: Box::new(Events(rx)),
                },
                None,
                60,
                20,
                cx,
            )
        })
    });
    let t2 = term.clone();
    let (_, cx) = cx.add_window_view(move |_, _| Probe { term: t2 });
    cx.simulate_resize(size(px(800.0), px(400.0)));
    cx.run_until_parked();
    (term, out, writes, cx)
}

fn send_and_pump(
    term: &Entity<TerminalView>,
    out: &Sender<SessionEvent>,
    bytes: &[u8],
    cx: &mut VisualTestContext,
) {
    // Append a DSR query? Or wait until shared.bytes advances and wake task drains.
    let before = cx.update(|_, app| {
        term.read(app)
            .terminal()
            .map(|t| t.shared.bytes.load(std::sync::atomic::Ordering::Relaxed))
            .unwrap_or(0)
    });
    out.send(SessionEvent::Output(Bytes::copy_from_slice(bytes)))
        .unwrap();
    let target = before + bytes.len() as u64;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        let now = cx.update(|_, app| {
            term.read(app)
                .terminal()
                .map(|t| t.shared.bytes.load(std::sync::atomic::Ordering::Relaxed))
                .unwrap_or(0)
        });
        if now >= target {
            // Give the background wake_rx + on_wake task a moment to run to completion, and
            // advance the simulated clock in case the pacer scheduled a frame-interval timer.
            std::thread::sleep(std::time::Duration::from_millis(20));
            cx.background_executor
                .advance_clock(std::time::Duration::from_millis(100));
            cx.run_until_parked();
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for parser thread"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Every `ViewEvent::ClipboardWrite` the view emits from now on. The view only reports a write;
/// the host decides whether the pane may set the clipboard (`osc52::write_allowed`).
fn clipboard_events(
    term: &Entity<TerminalView>,
    cx: &mut VisualTestContext,
) -> Arc<Mutex<Vec<String>>> {
    let got: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let rec = got.clone();
    let sub = cx.update(|_, app| {
        app.subscribe(term, move |_v, ev, _cx| {
            if let ViewEvent::ClipboardWrite(t) = ev {
                rec.lock().unwrap().push(t.clone());
            }
        })
    });
    // The subscription lives as long as the test.
    std::mem::forget(sub);
    got
}

#[gpui::test]
fn osc52_write_updates_clipboard_and_refuses_reads(cx: &mut TestAppContext) {
    let (term, out, writes, cx) = rig(cx, Osc52Mode::Write, NotifyMode::Background);
    let got = clipboard_events(&term, cx);
    cx.update(|_, app| {
        app.write_to_clipboard(ClipboardItem::new_string("local-secret".into()));
    });

    // "copied-by-osc52" -> "Y29waWVkLWJ5LW9zYzUy"
    send_and_pump(&term, &out, b"\x1b]52;c;Y29waWVkLWJ5LW9zYzUy\x07", cx);
    // The view reports the write; it does not set the clipboard itself (the host decides).
    assert_eq!(got.lock().unwrap().as_slice(), ["copied-by-osc52"]);
    let clip = cx.update(|_, app| app.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(clip.as_deref(), Some("local-secret"));

    // ClipboardLoad must ALWAYS be refused and never reply with clipboard contents.
    send_and_pump(&term, &out, b"\x1b]52;c;?\x07", cx);
    let written: Vec<u8> = writes.lock().unwrap().iter().flatten().copied().collect();
    assert!(
        !String::from_utf8_lossy(&written).contains("\x1b]52;"),
        "ClipboardLoad must never emit an OSC 52 reply"
    );

    // Oversized (> 1 MiB) write is dropped safely without changing clipboard.
    let big_b64 = "A".repeat(4 * (crate::osc52::MAX_OSC52_BYTES / 3 + 16));
    send_and_pump(
        &term,
        &out,
        format!("\x1b]52;c;{big_b64}\x07").as_bytes(),
        cx,
    );
    let clip_after = cx.update(|_, app| app.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(clip_after.as_deref(), Some("local-secret"));
    assert_eq!(
        got.lock().unwrap().len(),
        1,
        "an oversized write is no event"
    );
}

#[gpui::test]
fn osc52_off_ignores_clipboard_writes(cx: &mut TestAppContext) {
    let (term, out, _writes, cx) = rig(cx, Osc52Mode::Off, NotifyMode::Background);
    let got = clipboard_events(&term, cx);
    cx.update(|_, app| {
        app.write_to_clipboard(ClipboardItem::new_string("keep-me".into()));
    });
    // "overwrite" -> "b3ZlcndyaXRl"
    send_and_pump(&term, &out, b"\x1b]52;c;b3ZlcndyaXRl\x07", cx);
    let clip = cx.update(|_, app| app.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(clip.as_deref(), Some("keep-me"));
    assert!(got.lock().unwrap().is_empty());
}

#[gpui::test]
fn notifications_emit_when_allowed_and_respect_off_and_rate_limit(cx: &mut TestAppContext) {
    let (term, out, _writes, vcx) = rig(cx, Osc52Mode::Write, NotifyMode::Background);
    let received: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let rec = received.clone();
    let _sub = vcx.update(|_, app| {
        app.subscribe(&term, move |_v, ev, _cx| {
            if let ViewEvent::Notification { title, body } = ev {
                rec.lock().unwrap().push((title.clone(), body.clone()));
            }
        })
    });

    // First notification is emitted; second within 2s is rate-limited.
    send_and_pump(
        &term,
        &out,
        b"\x1b]777;notify;Build;Passed\x07\x1b]9;Second flood\x07",
        vcx,
    );
    let got = received.lock().unwrap().clone();
    assert_eq!(got, vec![("Build".into(), "Passed".into())]);

    // When ui.notifications == Off, ViewEvent::Notification is not emitted.
    let (term_off, out_off, _w, vcx_off) = rig(cx, Osc52Mode::Write, NotifyMode::Off);
    let off_received: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let rec_off = off_received.clone();
    let _sub_off = vcx_off.update(|_, app| {
        app.subscribe(&term_off, move |_v, ev, _cx| {
            if let ViewEvent::Notification { title, body } = ev {
                rec_off.lock().unwrap().push((title.clone(), body.clone()));
            }
        })
    });
    send_and_pump(&term_off, &out_off, b"\x1b]9;Ignored\x07", vcx_off);
    assert!(off_received.lock().unwrap().is_empty());
}

#[gpui::test]
fn flipping_osc52_and_notifications_from_off_to_on_drops_stale_queued_events(
    cx: &mut TestAppContext,
) {
    let (term, out, _writes, vcx) = rig(cx, Osc52Mode::Off, NotifyMode::Off);
    let got = clipboard_events(&term, vcx);
    vcx.update(|_, app| {
        app.write_to_clipboard(ClipboardItem::new_string("keep-me".into()));
    });
    let received: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let rec = received.clone();
    let _sub = vcx.update(|_, app| {
        app.subscribe(&term, move |_v, ev, _cx| {
            if let ViewEvent::Notification { title, body } = ev {
                rec.lock().unwrap().push((title.clone(), body.clone()));
            }
        })
    });

    // While ui.osc52 == Off, Osc52::Disabled prevents the emulator from even queuing writes.
    send_and_pump(&term, &out, b"\x1b]52;c;b3ZlcndyaXRl\x07", vcx);
    vcx.update(|_, app| {
        let shared = term.read(app).terminal().unwrap().shared.clone();
        assert!(shared.take_clipboard().is_none());
    });

    // Simulate entries queued in Shared while both settings were Off, then immediately flip to
    // Write / Always via TerminalView::apply before pumping the UI wake task.
    vcx.update(|window, app| {
        let shared = term.read(app).terminal().unwrap().shared.clone();
        shared.push_clipboard("stale-secret".into());
        shared.push_notification("Stale".into(), "Should never fire".into());

        let enabled = TermSettings {
            osc52: Osc52Mode::Write,
            notifications: NotifyMode::Always,
            ..TermSettings::default()
        };
        term.update(app, |v, cx| {
            v.apply(&enabled, Arc::new(Theme::default()), window, cx);
        });
    });
    std::thread::sleep(std::time::Duration::from_millis(20));
    vcx.background_executor
        .advance_clock(std::time::Duration::from_millis(100));
    vcx.run_until_parked();

    let clip = vcx.update(|_, app| app.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(clip.as_deref(), Some("keep-me"));
    assert!(received.lock().unwrap().is_empty());

    // Subsequent OSC 52 writes now work after flipping to Write.
    // "fresh" -> "ZnJlc2g="
    send_and_pump(&term, &out, b"\x1b]52;c;ZnJlc2g=\x07", vcx);
    assert_eq!(got.lock().unwrap().as_slice(), ["fresh"]);
}
