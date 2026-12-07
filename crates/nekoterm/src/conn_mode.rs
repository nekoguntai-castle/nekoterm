//! How an SSH tab's transport relates to other tabs' connections.
//!
//! Decided once per connect attempt ([`ConnMode::decide`]) and read everywhere else (joining the
//! cross-tab pool, lending to a split or a Files pane, whether Files opened from the tab must dial
//! their own). Before this, the same question was answered in four places from six flags
//! (`independent`, `edited`, `force_new_connection`, `private`, `temporary_profile`,
//! `degraded_secrets`, plus the forwarding decisions). Once a pane enters [`OwnReason::Fresh`]
//! ("New tab (fresh)" or "Reconnect fresh"), that independence stays sticky across subsequent
//! plain reconnects so the pane does not silently coalesce back into the pool.
//!
//! The safety rule behind [`OwnReason::Forwarding`]: a tab that forwards the agent or X11 never
//! shares its connection with a tab that did not ask for it. The pool key also separates them
//! (`SshShareKey` carries the agent and X11 grants), so a new caller of the pool cannot break the
//! rule; this is the app side of it.

/// Why a tab keeps its own connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnReason {
    /// The user asked for a fresh connection ("New tab (fresh)", "Reconnect fresh"), or the pane
    /// has not decided yet.
    Fresh,
    /// The tab was retargeted with "Edit and retry": it is no longer the bookmark's connection.
    Edited,
    /// "Share SSH connections" is off in Settings.
    SharingOff,
    /// The saved secrets this attempt used are stale (the vault changed under it).
    StaleSecrets,
    /// The connection carries X11 or agent forwarding, which is a grant of the whole connection.
    /// Only a Files pane (it uses neither) may borrow it.
    Forwarding,
}

/// What a connect attempt may do with other tabs' connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnMode {
    /// May join the cross-tab pool (for a bookmark) and lend to splits and Files panes.
    Pooled,
    /// Has its own connection, for the given reason.
    Independent(OwnReason),
    /// A private, temporary-profile or degraded-secrets session: never pooled, never lent, no
    /// share key.
    Private,
}

/// Everything [`ConnMode::decide`] reads about one connect attempt.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ModeInputs {
    pub sharing_enabled: bool,
    pub temporary_profile: bool,
    pub private_session: bool,
    pub degraded_secrets: bool,
    /// The attempt was asked to open its own connection.
    pub fresh: bool,
    /// The tab was retargeted with "Edit and retry".
    pub edited: bool,
    pub stale_secrets: bool,
    /// X11 or agent forwarding is on for this attempt (as decided, not as bookmarked).
    pub forwarding: bool,
}

impl ConnMode {
    /// The one place that decides. The order is the strength of the reason.
    pub(crate) fn decide(i: &ModeInputs) -> ConnMode {
        if i.temporary_profile || i.private_session || i.degraded_secrets {
            ConnMode::Private
        } else if i.fresh {
            // Before `SharingOff`: the fact that the user chose a separate connection must stay
            // visible (Files panes opened from this tab dial their own) even if sharing is later
            // switched on.
            ConnMode::Independent(OwnReason::Fresh)
        } else if i.edited {
            ConnMode::Independent(OwnReason::Edited)
        } else if !i.sharing_enabled {
            ConnMode::Independent(OwnReason::SharingOff)
        } else if i.stale_secrets {
            ConnMode::Independent(OwnReason::StaleSecrets)
        } else if i.forwarding {
            ConnMode::Independent(OwnReason::Forwarding)
        } else {
            ConnMode::Pooled
        }
    }

    /// May the attempt join (or coalesce into) the cross-tab pool? A pool key exists only for a
    /// tab with a bookmark, so opening a Quick Connect tab never silently reuses another tab's
    /// session or waits behind a host-key question in the background.
    pub(crate) fn pools(self, has_bookmark: bool) -> bool {
        self == ConnMode::Pooled && has_bookmark
    }

    /// May a plain split of this tab multiplex on its connection?
    pub(crate) fn lends_to_split(self) -> bool {
        self == ConnMode::Pooled
    }

    /// May a Files pane borrow this tab's connection (it opens an SFTP channel and uses no
    /// forwarding, so a forwarding tab qualifies)?
    pub(crate) fn lends_to_files(self) -> bool {
        matches!(
            self,
            ConnMode::Pooled | ConnMode::Independent(OwnReason::Forwarding)
        )
    }

    /// Must a Files pane opened from this tab dial its own connection? True when the user chose
    /// the tab's connection apart ("fresh") or retargeted it.
    pub(crate) fn files_dial_own(self) -> bool {
        matches!(
            self,
            ConnMode::Independent(OwnReason::Fresh | OwnReason::Edited)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> ModeInputs {
        ModeInputs {
            sharing_enabled: true,
            ..ModeInputs::default()
        }
    }

    #[test]
    fn plain_attempt_pools_and_lends() {
        let m = ConnMode::decide(&inputs());
        assert_eq!(m, ConnMode::Pooled);
        assert!(m.pools(true));
        assert!(!m.pools(false), "a Quick Connect tab never joins the pool");
        assert!(m.lends_to_split() && m.lends_to_files());
        assert!(!m.files_dial_own());
    }

    #[test]
    fn every_reason_has_its_own_mode_and_order() {
        let d = |f: fn(&mut ModeInputs)| {
            let mut i = inputs();
            f(&mut i);
            ConnMode::decide(&i)
        };
        assert_eq!(d(|i| i.temporary_profile = true), ConnMode::Private);
        assert_eq!(d(|i| i.private_session = true), ConnMode::Private);
        assert_eq!(d(|i| i.degraded_secrets = true), ConnMode::Private);
        assert_eq!(
            d(|i| i.sharing_enabled = false),
            ConnMode::Independent(OwnReason::SharingOff)
        );
        assert_eq!(
            d(|i| i.fresh = true),
            ConnMode::Independent(OwnReason::Fresh)
        );
        assert_eq!(
            d(|i| i.edited = true),
            ConnMode::Independent(OwnReason::Edited)
        );
        assert_eq!(
            d(|i| i.stale_secrets = true),
            ConnMode::Independent(OwnReason::StaleSecrets)
        );
        assert_eq!(
            d(|i| i.forwarding = true),
            ConnMode::Independent(OwnReason::Forwarding)
        );
        // Fresh and edited stay visible with sharing off.
        assert_eq!(
            d(|i| {
                i.sharing_enabled = false;
                i.fresh = true;
            }),
            ConnMode::Independent(OwnReason::Fresh)
        );
        assert!(ConnMode::Independent(OwnReason::Fresh).files_dial_own());
        // Private beats everything; fresh beats forwarding.
        assert_eq!(
            d(|i| {
                i.private_session = true;
                i.fresh = true;
                i.forwarding = true;
            }),
            ConnMode::Private
        );
        assert_eq!(
            d(|i| {
                i.fresh = true;
                i.forwarding = true;
            }),
            ConnMode::Independent(OwnReason::Fresh)
        );
    }

    #[test]
    fn nothing_but_pooled_joins_the_pool_or_lends_to_a_split() {
        let own = [
            ConnMode::Private,
            ConnMode::Independent(OwnReason::Fresh),
            ConnMode::Independent(OwnReason::Edited),
            ConnMode::Independent(OwnReason::SharingOff),
            ConnMode::Independent(OwnReason::StaleSecrets),
            ConnMode::Independent(OwnReason::Forwarding),
        ];
        for m in own {
            assert!(!m.pools(true), "{m:?}");
            assert!(!m.lends_to_split(), "{m:?}");
        }
    }

    #[test]
    fn a_forwarding_tab_lends_only_to_files_and_never_pools() {
        let m = ConnMode::Independent(OwnReason::Forwarding);
        assert!(m.lends_to_files());
        assert!(!m.lends_to_split());
        assert!(!m.pools(true));
        assert!(!m.files_dial_own());
    }

    #[test]
    fn files_dial_their_own_only_from_fresh_or_edited_tabs() {
        for (m, expect) in [
            (ConnMode::Pooled, false),
            (ConnMode::Private, false),
            (ConnMode::Independent(OwnReason::Fresh), true),
            (ConnMode::Independent(OwnReason::Edited), true),
            (ConnMode::Independent(OwnReason::SharingOff), false),
            (ConnMode::Independent(OwnReason::StaleSecrets), false),
            (ConnMode::Independent(OwnReason::Forwarding), false),
        ] {
            assert_eq!(m.files_dial_own(), expect, "{m:?}");
        }
    }
}
