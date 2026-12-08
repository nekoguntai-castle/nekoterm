//! The bookmark a pane was opened from, kept so that only the edited-aware reading can see it.
//!
//! A pane retargeted by "Edit and retry" is no longer its bookmark: a reconnect, a tint, a
//! profile change, a saved layout or a duplicate must not use the bookmark for it. The id is a
//! private field of this module, so the rest of `root` cannot read it raw; the one reading is
//! [`OpenedFrom::live`], which needs the pane's edited state (`PaneState::live_bookmark_id` passes
//! the view's own flag).

/// The bookmark this session was opened from (`None`: not from a bookmark). Not `Clone`: it
/// moves with its pane (into a dock, say), and a copy for another pane is made from the live id.
#[derive(Debug, Default)]
pub(crate) struct OpenedFrom {
    id: Option<String>,
}

impl OpenedFrom {
    pub(crate) fn new(id: Option<String>) -> Self {
        OpenedFrom { id }
    }

    /// The bookmark id, unless the pane was edited (`edited`: the view's own "Edit and retry" flag).
    pub(crate) fn live(&self, edited: bool) -> Option<&str> {
        super::live_bookmark(self.id.as_deref(), edited)
    }

    /// A quick connect was saved as this bookmark: the pane belongs to it from now on, unless
    /// the pane was edited (`edited`: the view's own flag; it is connected somewhere else than the
    /// address that was saved). Says whether it was adopted: only then may the caller take
    /// anything else (layers, fingerprint) from the bookmark.
    #[must_use]
    pub(crate) fn adopt(&mut self, id: String, edited: bool) -> bool {
        if edited {
            return false;
        }
        self.id = Some(id);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::OpenedFrom;

    #[test]
    fn an_edited_pane_does_not_adopt_a_bookmark() {
        let mut o = OpenedFrom::new(None);
        assert!(!o.adopt("bm".into(), true));
        assert_eq!(o.live(false), None);
        assert!(o.adopt("bm".into(), false));
        assert_eq!(o.live(false), Some("bm"));
        assert_eq!(o.live(true), None);
    }
}
