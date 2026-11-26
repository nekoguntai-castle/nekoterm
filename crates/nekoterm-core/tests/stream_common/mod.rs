//! Helpers shared by the telnet and serial integration tests.
#![allow(dead_code)]

use nekoterm_core::stream::{Notice, SessionEnd, SessionEvent, StateChange};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Collects a session's events and lets a test wait for output.
pub struct Collector {
    pub rx: mpsc::Receiver<SessionEvent>,
    pub data: Vec<u8>,
    pub echo: Vec<u8>,
    pub notices: Vec<Notice>,
    pub states: Vec<StateChange>,
    pub end: Option<SessionEnd>,
    /// Events seen after the End event (must stay 0).
    pub after_end: usize,
    pub frames: Vec<usize>,
}

impl Collector {
    pub fn new(rx: mpsc::Receiver<SessionEvent>) -> Collector {
        Collector {
            rx,
            data: Vec::new(),
            echo: Vec::new(),
            notices: Vec::new(),
            states: Vec::new(),
            end: None,
            after_end: 0,
            frames: Vec::new(),
        }
    }

    /// Drain what is ready without waiting.
    pub fn pump(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            self.take(ev);
        }
    }

    fn take(&mut self, ev: SessionEvent) {
        if self.end.is_some() {
            self.after_end += 1;
            return;
        }
        match ev {
            SessionEvent::Data(b) => {
                self.frames.push(b.len());
                self.data.extend_from_slice(&b);
            }
            SessionEvent::Echo(b) => self.echo.extend_from_slice(&b),
            SessionEvent::Notice(n) => self.notices.push(n),
            SessionEvent::StateChanged(c) => self.states.push(c),
            SessionEvent::End(e) => self.end = Some(e),
            _ => {}
        }
    }

    /// Wait until `pred(data)` holds, the session ends, or the timeout passes.
    pub fn wait_for(&mut self, timeout: Duration, mut pred: impl FnMut(&[u8]) -> bool) -> bool {
        let t0 = Instant::now();
        loop {
            self.pump();
            if pred(&self.data) {
                return true;
            }
            if self.end.is_some() || t0.elapsed() > timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn wait_contains(&mut self, needle: &[u8], timeout: Duration) -> bool {
        self.wait_for(timeout, |d| find(d, needle).is_some())
    }

    /// Wait for the End event; after it, check that nothing else arrives.
    pub fn wait_end(&mut self, timeout: Duration) -> Option<SessionEnd> {
        let t0 = Instant::now();
        while self.end.is_none() && t0.elapsed() < timeout {
            self.pump();
            std::thread::sleep(Duration::from_millis(5));
        }
        // The sender is gone after the final event: the channel must report disconnection, not more events.
        std::thread::sleep(Duration::from_millis(50));
        self.pump();
        self.end.clone()
    }

    /// Wait until a state change satisfying `pred` has been seen.
    pub fn wait_state(&mut self, timeout: Duration, pred: impl Fn(&StateChange) -> bool) -> bool {
        let t0 = Instant::now();
        loop {
            self.pump();
            if self.states.iter().any(&pred) {
                return true;
            }
            if self.end.is_some() || t0.elapsed() > timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn wait_connected(&mut self, timeout: Duration) -> bool {
        self.wait_state(timeout, |s| *s == StateChange::Connected)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.data).into_owned()
    }

    pub fn clear(&mut self) {
        self.pump();
        self.data.clear();
    }
}

pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}
