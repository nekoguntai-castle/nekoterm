//! Turns at the external password managers. Many tabs or hosts may need one at once: a batch run
//! starts a lookup per host. 1Password's app may ask for a fingerprint for each request, so it is
//! asked one at a time; the others at most [`OTHERS`] at a time. First come, first served.
//!
//! Waiting takes no thread: the blocking threads of the shared runtime are few, and everything
//! else there (host names, for one) needs them too. A lookup's own time-out starts when its turn
//! came, not while it waits.

use nekoterm_core::ext_secrets::{Cancel, Manager};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const OTHERS: usize = 4;
/// A [`Cancel`] is a flag nobody signals: look at it this often.
const CANCEL_POLL: Duration = Duration::from_millis(50);

fn limit(m: Manager) -> usize {
    match m {
        Manager::OnePassword => 1,
        _ => OTHERS,
    }
}

/// The turns of one data directory; clones share them.
#[derive(Clone, Default)]
pub struct Turns(Arc<Mutex<HashMap<Manager, Arc<Semaphore>>>>);

/// A turn at a manager, given back when dropped.
pub struct Turn {
    _permit: OwnedSemaphorePermit,
}

impl Turns {
    fn line(&self, manager: Manager) -> Arc<Semaphore> {
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines
            .entry(manager)
            .or_insert_with(|| Arc::new(Semaphore::new(limit(manager))))
            .clone()
    }

    /// Wait for a turn. `queued` is called first if there is none free now. `None`: cancelled.
    /// Runs on the tokio runtime.
    pub async fn take(
        &self,
        manager: Manager,
        cancel: &Cancel,
        queued: impl FnOnce(),
    ) -> Option<Turn> {
        if cancel.is_cancelled() {
            return None;
        }
        let line = self.line(manager);
        // Nobody is overtaken: a permit is only free here while no one waits for it.
        if let Ok(permit) = line.clone().try_acquire_owned() {
            return Some(Turn { _permit: permit });
        }
        queued();
        let turn = line.acquire_owned();
        tokio::pin!(turn);
        loop {
            match tokio::time::timeout(CANCEL_POLL, &mut turn).await {
                // Cancelled at the same moment: the permit goes back.
                Ok(_) | Err(_) if cancel.is_cancelled() => return None,
                // Nobody closes the line, so this is always a permit.
                Ok(permit) => return permit.ok().map(|p| Turn { _permit: p }),
                Err(_) => {}
            }
        }
    }

    /// Turns nobody has now.
    #[cfg(test)]
    pub(crate) fn free(&self, manager: Manager) -> usize {
        self.line(manager).available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    fn on_runtime<T>(f: impl Future<Output = T>) -> T {
        nekoterm_core::ssh::runtime::handle()
            .expect("runtime")
            .block_on(f)
    }

    async fn peak(manager: Manager) -> usize {
        let turns = Turns::default();
        let (now, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let one = async || {
            let _turn = turns.take(manager, &Cancel::new(), || {}).await;
            peak.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            now.fetch_sub(1, SeqCst);
        };
        futures::future::join_all((0..12).map(|_| one())).await;
        assert_eq!(turns.free(manager), limit(manager));
        peak.load(SeqCst)
    }

    #[test]
    fn one_password_is_asked_one_at_a_time_and_the_others_four() {
        on_runtime(async {
            assert_eq!(peak(Manager::OnePassword).await, 1);
            assert_eq!(peak(Manager::Pass).await, 4);
        });
    }

    #[test]
    fn a_cancelled_wait_ends_and_holds_nobody_up() {
        on_runtime(async {
            let turns = Turns::default();
            let m = Manager::OnePassword;
            let first = turns.take(m, &Cancel::new(), || {}).await.expect("turn");
            // Another manager has its own line.
            let (gone, stays) = (Cancel::new(), Cancel::new());
            let other = turns.take(Manager::Pass, &stays, || panic!("free"));
            assert!(other.await.is_some());
            let said = AtomicUsize::new(0);
            let waits = async {
                let t = turns.take(m, &gone, || _ = said.fetch_add(1, SeqCst)).await;
                assert!(t.is_none(), "cancelled while waiting");
                drop(first);
            };
            let next = async {
                let t = turns
                    .take(m, &stays, || _ = said.fetch_add(1, SeqCst))
                    .await;
                assert!(t.is_some(), "the next one gets the turn");
            };
            let cancels = async {
                while said.load(SeqCst) < 2 {
                    tokio::task::yield_now().await;
                }
                gone.cancel();
            };
            tokio::join!(waits, next, cancels);
            assert_eq!(turns.free(m), 1);
        });
    }
}
