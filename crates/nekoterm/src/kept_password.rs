//! Scrub 3 B1-5 (owner decision D12): the SSH password question has a check box, "Keep for this
//! tab until I close it", off by default. When it is ticked the password is held here, in memory
//! only, and a Reconnect of that tab (and of its panes on the same connection) answers the
//! password question with it instead of asking again.
//!
//! One owner: the tab's `SshView` holds one [`KeptPassword`]; nothing else keeps a copy. It is a
//! [`Secret`] (zeroised on drop, redacted in `Debug`), never written to disk, never in a log or
//! a crash report. It is bound to the exact destination (host, port, user) it was typed for, so
//! "Edit and retry" to another host can never send it there. A server that refuses it, a vault
//! lock, a question answered with the box unticked, and closing the tab all forget it.

use crate::connect::prompter::SavedSecrets;
use nekoterm_core::ssh::{KbdIntRequest, Secret};
use nekoterm_store::binding::Destination;

/// The label of the check box.
pub const LABEL: &str = "Keep for this tab until I close it";

/// What the tab holds: the password and the destination it was typed for.
#[derive(Default)]
pub struct KeptPassword {
    held: Option<(Destination, Secret)>,
}

impl std::fmt::Debug for KeptPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the value, not even its length.
        f.write_str(if self.held.is_some() {
            "KeptPassword(held)"
        } else {
            "KeptPassword(none)"
        })
    }
}

impl KeptPassword {
    /// The question was answered with the box ticked: hold `secret` for `dest`.
    pub fn keep(&mut self, dest: Destination, secret: Secret) {
        self.held = (!secret.is_empty()).then_some((dest, secret));
    }

    /// Forget it now (zeroised as it drops).
    pub fn forget(&mut self) {
        self.held = None;
    }

    #[cfg(test)]
    fn is_kept(&self) -> bool {
        self.held.is_some()
    }

    /// An offered question was answered: ticked keeps the typed text for `dest`, unticked forgets
    /// what an earlier answer kept (a wrong password that was kept must not outlive its
    /// correction).
    pub fn answered(&mut self, dest: Destination, typed: Option<Secret>) {
        match typed {
            Some(secret) => self.keep(dest, secret),
            None => self.forget(),
        }
    }

    /// The server refused the kept password (the prompter says so): forget it.
    pub fn forget_if_refused(&mut self, refused: bool) {
        if refused {
            self.forget();
        }
    }

    /// Hand the password to a connect attempt to `dest`, whose target is hop `target_hop` of the
    /// chain. Only to exactly the destination it was typed for: for any other the password is
    /// forgotten. The attempt's connection-sharing identity is not changed by it.
    pub fn apply(&mut self, dest: &Destination, target_hop: usize, saved: &mut SavedSecrets) {
        match &self.held {
            Some((d, secret)) if d == dest => {
                saved
                    .typed_mut()
                    .passwords
                    .insert(target_hop, secret.clone());
            }
            Some(_) => self.forget(),
            None => {}
        }
    }
}

/// Is this server question one the check box is offered on: the password question of the target
/// host, or its keyboard-interactive round that asks for the account password and nothing else?
pub fn offered_for_password(hop_index: usize, hop_total: usize) -> bool {
    hop_index + 1 == hop_total
}

/// [`offered_for_password`] for a keyboard-interactive round.
pub fn offered_for_round(req: &KbdIntRequest) -> bool {
    req.hop.index + 1 == req.hop.total && crate::connect::prompter::is_single_password_prompt(req)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::prompter::{SavedSecretsPrompter, SharedCapture, TypedCapture};
    use futures::executor::block_on;
    use futures::future::BoxFuture;
    use nekoterm_core::ssh::{
        ChangedHostKey, Hop, PassphraseRequest, PasswordRequest, Prompter, UnknownHost,
    };
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn dest(host: &str) -> Destination {
        Destination::new(host, 22, "tester")
    }

    /// The question box: counts how often the user is asked, answers with a fixed text.
    struct Asked {
        n: AtomicUsize,
        answer: &'static str,
    }
    impl Prompter for Asked {
        fn password(&self, _: PasswordRequest) -> BoxFuture<'_, Option<Secret>> {
            self.n.fetch_add(1, Ordering::SeqCst);
            let a = Secret::new(self.answer);
            Box::pin(async move { Some(a) })
        }
        fn key_passphrase(&self, _: PassphraseRequest) -> BoxFuture<'_, Option<Secret>> {
            Box::pin(async { None })
        }
        fn keyboard_interactive(
            &self,
            _: nekoterm_core::ssh::KbdIntRequest,
        ) -> BoxFuture<'_, Option<Vec<Secret>>> {
            Box::pin(async { None })
        }
        fn user_name(&self, _: nekoterm_core::ssh::UserRequest) -> BoxFuture<'_, Option<String>> {
            Box::pin(async { None })
        }
        fn confirm_unknown_host(&self, _: UnknownHost) -> BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
        fn confirm_changed_host_key(&self, _: ChangedHostKey) -> BoxFuture<'_, bool> {
            Box::pin(async { false })
        }
    }

    fn req(attempt: u32) -> PasswordRequest {
        PasswordRequest {
            hop: Hop {
                host: "h".into(),
                port: 22,
                user: "tester".into(),
                index: 0,
                total: 1,
            },
            attempt,
            refused_before: None,
        }
    }

    fn attempt_with(
        kept: &mut KeptPassword,
        to: &Destination,
        asked: Arc<Asked>,
    ) -> (SavedSecretsPrompter, SharedCapture) {
        let mut saved = SavedSecrets::none();
        kept.apply(to, 0, &mut saved);
        let capture: SharedCapture = Arc::new(Mutex::new(TypedCapture::default()));
        let p = SavedSecretsPrompter::new(asked, saved, capture.clone(), HashSet::from([0usize]));
        (p, capture)
    }

    #[test]
    fn a_kept_password_answers_the_reconnect_without_asking() {
        let mut kept = KeptPassword::default();
        kept.keep(dest("h"), Secret::new("hunter2"));
        let asked = Arc::new(Asked {
            n: AtomicUsize::new(0),
            answer: "typed",
        });
        let (p, _) = attempt_with(&mut kept, &dest("h"), asked.clone());
        let got = block_on(p.password(req(1))).expect("an answer");
        assert_eq!(got.expose(), "hunter2");
        assert_eq!(asked.n.load(Ordering::SeqCst), 0, "the user was asked");
    }

    #[test]
    fn without_the_box_the_reconnect_asks() {
        let mut kept = KeptPassword::default();
        // Answered with the box unticked: nothing is held.
        kept.answered(dest("h"), None);
        assert!(!kept.is_kept());
        let asked = Arc::new(Asked {
            n: AtomicUsize::new(0),
            answer: "typed",
        });
        let (p, _) = attempt_with(&mut kept, &dest("h"), asked.clone());
        let got = block_on(p.password(req(1))).expect("an answer");
        assert_eq!(got.expose(), "typed");
        assert_eq!(asked.n.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_refused_kept_password_is_forgotten_and_the_user_is_asked() {
        let mut kept = KeptPassword::default();
        kept.keep(dest("h"), Secret::new("old"));
        let asked = Arc::new(Asked {
            n: AtomicUsize::new(0),
            answer: "new",
        });
        let (p, capture) = attempt_with(&mut kept, &dest("h"), asked.clone());
        assert_eq!(block_on(p.password(req(1))).unwrap().expose(), "old");
        // The server asks again: the prompter marks the saved password as refused, and the user
        // is asked.
        assert_eq!(block_on(p.password(req(2))).unwrap().expose(), "new");
        assert_eq!(asked.n.load(Ordering::SeqCst), 1);
        let refused = capture.lock().unwrap().saved_password_refused;
        assert!(refused);
        kept.forget_if_refused(refused);
        assert!(!kept.is_kept());
        // Not refused: it stays.
        kept.keep(dest("h"), Secret::new("ok"));
        kept.forget_if_refused(false);
        assert!(kept.is_kept());
    }

    #[test]
    fn a_kept_password_goes_only_to_the_destination_it_was_typed_for() {
        let mut kept = KeptPassword::default();
        kept.keep(dest("h"), Secret::new("hunter2"));
        let mut saved = SavedSecrets::none();
        kept.apply(&dest("other"), 0, &mut saved);
        assert!(saved.password(0).is_none(), "sent to another host");
        assert!(!kept.is_kept(), "kept for a host it no longer belongs to");
    }

    #[test]
    fn an_unticked_answer_forgets_an_earlier_kept_one() {
        let mut kept = KeptPassword::default();
        kept.answered(dest("h"), Some(Secret::new("wrong")));
        assert!(kept.is_kept());
        kept.answered(dest("h"), None);
        assert!(!kept.is_kept());
    }

    #[test]
    fn it_never_shows_in_debug_output() {
        let mut kept = KeptPassword::default();
        kept.keep(dest("h"), Secret::new("hunter2"));
        let shown = format!("{kept:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(!shown.contains('7'), "length leaked: {shown}");
    }

    #[test]
    fn the_box_is_offered_on_the_target_hosts_password_only() {
        assert!(offered_for_password(0, 1));
        assert!(
            offered_for_password(2, 3),
            "the target after two jump hosts"
        );
        assert!(!offered_for_password(0, 2), "a jump host's password");
    }
}
