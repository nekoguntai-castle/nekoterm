//! A one-shot guard for an action that runs in the background: a second request (a repeated
//! Enter, a double click) while the first has not finished is ignored, so it cannot start the
//! same action twice.

#[derive(Debug, Default)]
pub struct InFlight(bool);

impl InFlight {
    /// `true` when the action may start now (and is then marked as running); `false` when one
    /// is already running.
    pub fn begin(&mut self) -> bool {
        !std::mem::replace(&mut self.0, true)
    }

    /// The action finished (done or failed): the next request may start.
    pub fn finish(&mut self) {
        self.0 = false;
    }

    pub fn is_running(&self) -> bool {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeat_request_while_one_runs_is_ignored_until_it_finishes() {
        let mut g = InFlight::default();
        assert!(g.begin(), "the first request starts");
        assert!(!g.begin(), "a repeated Enter while it runs does nothing");
        assert!(g.is_running());
        g.finish();
        assert!(g.begin(), "after it finished, a new request starts");
    }
}
