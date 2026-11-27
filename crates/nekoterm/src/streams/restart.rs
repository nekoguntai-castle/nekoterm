//! One rule for "may this request restart the session now?", shared by every remote tab kind.
//!
//! A reconnect is asked for, may wait (an unlock dialog), and is answered later. By then the tab can
//! be live again (a second request already restarted it, the user pressed Enter). A request may
//! restart a live session only when it was made for that very attempt; a session that has ended
//! may always be restarted.

#[derive(Debug, Default)]
pub struct RestartGuard {
    /// Counts connection attempts of the tab.
    attempt: u64,
    /// The attempt a deliberate reconnect (the Reconnect action) was requested for.
    reconnect_for: Option<u64>,
}

impl RestartGuard {
    /// A connection attempt starts: every earlier request is spent.
    pub fn new_attempt(&mut self) {
        self.attempt += 1;
        self.reconnect_for = None;
    }

    /// The Reconnect action asks for a new session in place of the current one.
    pub fn request(&mut self) {
        self.reconnect_for = Some(self.attempt);
    }

    /// May a restart go ahead? `ended`: the session is over (or never came up).
    pub fn allows(&self, ended: bool) -> bool {
        ended || self.reconnect_for == Some(self.attempt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_session_restarts_only_for_a_request_made_against_this_attempt() {
        let mut g = RestartGuard::default();
        g.new_attempt();
        assert!(!g.allows(false), "no request: a late answer is dropped");
        assert!(g.allows(true), "an ended session may always restart");
        g.request();
        assert!(g.allows(false));
        // The first answer restarts it: the attempt moves on and the request is spent.
        g.new_attempt();
        assert!(
            !g.allows(false),
            "the second answer to two requests is dropped"
        );
    }
}
