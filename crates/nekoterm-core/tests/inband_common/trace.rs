//! `INBAND_TRACE=1`: print every chunk that crosses a session (first 200 bytes each).
use bytes::Bytes;
use nekoterm_core::stream::{BoxFuture, ByteSession, SessionEvent, SessionKind, SessionState};
use std::any::Any;
use std::io;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Instant;

/// Seconds since the first call: one clock for the wire trace and the event trace.
pub fn stamp() -> f64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_secs_f64()
}
use tokio::sync::mpsc;

fn show(b: &[u8]) -> String {
    let mut s = String::new();
    let lim = if std::env::var("INBAND_TRACE").is_ok_and(|v| v == "full") {
        5000
    } else {
        200
    };
    for &c in b.iter().take(lim) {
        match c {
            0x20..=0x7e => s.push(c as char),
            b'\r' => s.push_str("\\r"),
            b'\n' => s.push_str("\\n"),
            _ => s.push_str(&format!("<{c:02x}>")),
        }
    }
    if b.len() > lim {
        s.push_str(&format!("...(+{})", b.len() - lim));
    }
    s
}

pub struct Trace {
    inner: Arc<dyn ByteSession>,
}

impl ByteSession for Trace {
    fn kind(&self) -> SessionKind {
        self.inner.kind()
    }
    fn state(&self) -> SessionState {
        self.inner.state()
    }
    fn try_write(&self, data: Bytes) -> bool {
        eprintln!("[{:>7.3}] -> {}", stamp(), show(&data));
        self.inner.try_write(data)
    }
    fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
        eprintln!("[{:>7.3}] -> {}", stamp(), show(&data));
        self.inner.write(data)
    }
    fn write_blocking(&self, data: Bytes) -> bool {
        self.inner.write_blocking(data)
    }
    fn resize(&self, c: u16, r: u16) -> io::Result<()> {
        self.inner.resize(c, r)
    }
    fn close(&self) {
        self.inner.close()
    }
    fn as_any(&self) -> &dyn Any {
        self.inner.as_any()
    }
}

pub fn traced(
    session: Arc<dyn ByteSession>,
    mut rx: mpsc::Receiver<SessionEvent>,
) -> (Arc<dyn ByteSession>, mpsc::Receiver<SessionEvent>) {
    if std::env::var_os("INBAND_TRACE").is_none() {
        return (session, rx);
    }
    stamp();
    let (tx, out) = mpsc::channel(8);
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if let SessionEvent::Data(b) = &ev {
                eprintln!("[{:>7.3}] <- {}", stamp(), show(b));
            }
            if tx.send(ev).await.is_err() {
                break;
            }
        }
    });
    (Arc::new(Trace { inner: session }), out)
}
