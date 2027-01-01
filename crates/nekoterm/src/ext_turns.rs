//! Turns at the external password managers. Many tabs or hosts may need one at once: a batch run
//! starts a lookup per host. 1Password's app may ask for a fingerprint for each request, so it is
//! asked one at a time; the others at most [`OTHERS`] at a time. First come, first served.
//!
//! A lookup's own time-out starts when its turn came, not while it waits.

use nekoterm_core::ext_secrets::{Cancel, Manager};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

const OTHERS: usize = 4;
/// A [`Cancel`] is a flag nobody signals: look at it this often.
const CANCEL_POLL: Duration = Duration::from_millis(50);

fn limit(m: Manager) -> usize {
    match m {
        Manager::OnePassword => 1,
        _ => OTHERS,
    }
}

#[derive(Default)]
struct Line {
    running: usize,
    next_ticket: u64,
    waiting: VecDeque<u64>,
}

#[derive(Default)]
struct Shared {
    lines: Mutex<HashMap<Manager, Line>>,
    changed: Condvar,
}

impl Shared {
    fn lines(&self) -> MutexGuard<'_, HashMap<Manager, Line>> {
        self.lines.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The turns of one data directory; clones share them.
#[derive(Clone, Default)]
pub struct Turns(Arc<Shared>);

/// A turn at `manager`, given back when dropped.
pub struct Turn {
    shared: Arc<Shared>,
    manager: Manager,
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(l) = self.shared.lines().get_mut(&self.manager) {
            l.running = l.running.saturating_sub(1);
        }
        self.shared.changed.notify_all();
    }
}

impl Turns {
    /// Wait for a turn. `queued` is called once if there is none free now. `None`: cancelled.
    /// BLOCKING.
    pub fn take(&self, manager: Manager, cancel: &Cancel, queued: impl FnOnce()) -> Option<Turn> {
        let mut queued = Some(queued);
        let mut lines = self.0.lines();
        let line = lines.entry(manager).or_default();
        let ticket = line.next_ticket;
        line.next_ticket += 1;
        line.waiting.push_back(ticket);
        loop {
            let line = lines.entry(manager).or_default();
            if cancel.is_cancelled() {
                line.waiting.retain(|t| *t != ticket);
                drop(lines);
                self.0.changed.notify_all();
                return None;
            }
            if line.running < limit(manager) && line.waiting.front() == Some(&ticket) {
                line.waiting.pop_front();
                line.running += 1;
                drop(lines);
                // The next one may have room too.
                self.0.changed.notify_all();
                return Some(Turn {
                    shared: self.0.clone(),
                    manager,
                });
            }
            if let Some(f) = queued.take() {
                // Not under the lock: it is the caller's code.
                drop(lines);
                f();
                lines = self.0.lines();
                continue;
            }
            lines = self
                .0
                .changed
                .wait_timeout(lines, CANCEL_POLL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    fn peak(manager: Manager) -> usize {
        let turns = Turns::default();
        let (now, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|s| {
            for _ in 0..12 {
                s.spawn(|| {
                    let _turn = turns.take(manager, &Cancel::new(), || {}).expect("turn");
                    peak.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    now.fetch_sub(1, SeqCst);
                });
            }
        });
        peak.load(SeqCst)
    }

    #[test]
    fn one_password_is_asked_one_at_a_time_and_the_others_four() {
        assert_eq!(peak(Manager::OnePassword), 1);
        assert_eq!(peak(Manager::Pass), 4);
    }

    #[test]
    fn a_cancelled_wait_ends_and_holds_nobody_up() {
        let turns = Turns::default();
        let m = Manager::OnePassword;
        let first = turns.take(m, &Cancel::new(), || {}).expect("turn");
        // Another manager has its own line.
        assert!(
            turns
                .take(Manager::Pass, &Cancel::new(), || panic!("free"))
                .is_some()
        );
        let gone = Cancel::new();
        std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            let waits = {
                let (turns, gone) = (&turns, &gone);
                s.spawn(move || turns.take(m, gone, || tx.send(()).expect("send")).is_none())
            };
            rx.recv().expect("queued");
            let (tx, rx) = std::sync::mpsc::channel();
            let next = {
                let turns = &turns;
                s.spawn(move || {
                    turns
                        .take(m, &Cancel::new(), || tx.send(()).expect("send"))
                        .is_some()
                })
            };
            rx.recv().expect("queued");
            gone.cancel();
            assert!(waits.join().expect("join"), "cancelled while waiting");
            drop(first);
            assert!(next.join().expect("join"), "the next one gets the turn");
        });
    }
}
