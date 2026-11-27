//! What the window does with requests that arrive from outside: a link (`ssh://`, `telnet://`),
//! `--bookmark` and `--connect`, whether from this process's own command line or handed over by
//! a later launch.
//!
//! * A **link never connects by itself.** It asks first, showing the exact destination in ASCII,
//!   with Cancel as the default; yes goes through the ordinary quick-connect path (host-key
//!   prompt, password prompt), and a saved bookmark that matches host, port and user exactly is
//!   offered as a second choice that goes through the ordinary bookmark path (unlock, binding
//!   checks).
//! * `--bookmark` and `--connect` are the user's own act at a terminal: no extra question, but
//!   every ordinary prompt still applies.
//! * Requests wait in a bounded queue and are handled in order, one question at a time. They are
//!   held until the store is open (start-up) and are never dropped without a toast.
//!
//! Every text is parsed here with the strict parsers of `deep_link`, whoever sent it.

use super::*;
use crate::deep_link::{self, NameLookup, Open, Target};
use std::collections::VecDeque;

/// How many requests may wait behind the one being asked about.
pub const MAX_WAITING: usize = 8;

/// The waiting requests and whether a question about a link is on screen (or being prepared).
#[derive(Default, Debug)]
pub struct ExternalQueue {
    waiting: VecDeque<Open>,
    asking: bool,
}

impl ExternalQueue {
    /// Add a request; false when the queue is full (the caller says so).
    pub fn push(&mut self, o: Open) -> bool {
        if self.waiting.len() >= MAX_WAITING {
            return false;
        }
        self.waiting.push_back(o);
        true
    }

    /// The next request to handle now, if any. Nothing while not `ready` (the store is not open
    /// yet) or while a link is being asked about; taking a link starts that question.
    pub fn next(&mut self, ready: bool) -> Option<Open> {
        if !ready || self.asking {
            return None;
        }
        let o = self.waiting.pop_front()?;
        if matches!(o, Open::Url(_)) {
            self.asking = true;
        }
        Some(o)
    }

    /// The question about a link is over (answered, dismissed, refused or failed to open).
    pub fn finish(&mut self) {
        self.asking = false;
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.waiting.len()
    }
}

/// The question's text. The destination is the checked ASCII form; `redirect` says where
/// ssh_config really sends the name when that is not the name itself.
pub fn question(t: &Target, redirect: Option<&str>) -> String {
    let mut m = format!(
        "Open a connection to {}? This link came from outside NekoTerm.",
        t.display()
    );
    if let Some(r) = redirect {
        m.push_str(&format!(" Your ssh_config sends this name to {r}."));
    }
    if t.scheme == deep_link::Scheme::Telnet {
        m.push_str(" Telnet is not encrypted.");
    }
    m
}

impl Root {
    /// A request from outside (the command line, or a hand-over): queue it and handle what can
    /// be handled now.
    pub(super) fn enqueue_open(&mut self, o: Open, window: &mut Window, cx: &mut Context<Self>) {
        if !o.within_bounds() {
            self.toast(
                ToastLevel::Warning,
                "A request to open a connection was too long and was dropped.".into(),
                cx,
            );
            return;
        }
        if !self.external.push(o) {
            self.toast(
                ToastLevel::Warning,
                format!(
                    "Too many requests are waiting ({MAX_WAITING}); the newest one was dropped. Answer the question on screen and send it again."
                ),
                cx,
            );
            return;
        }
        self.pump_external(window, cx);
    }

    /// Handle waiting requests in order until one needs an answer from the user.
    pub(super) fn pump_external(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(o) = self.external.next(self.services_ready()) {
            match o {
                Open::Url(text) => self.start_link(text, window, cx),
                Open::Connect(text) => self.open_connect(text, window, cx),
                Open::Bookmark(name) => self.open_named_bookmark(name, window, cx),
            }
        }
    }

    /// A link: parse again (never trust that the sender did), find a matching bookmark, ask.
    fn start_link(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let target = match deep_link::parse_url(&text) {
            Ok(t) => t,
            Err(e) => {
                self.toast(ToastLevel::Warning, format!("A link was refused: {e}."), cx);
                self.external.finish();
                return;
            }
        };
        let Some(svc) = app::services(cx) else {
            self.external.finish();
            return;
        };
        let t = target.clone();
        app::bg_in(
            window,
            cx,
            move || {
                let bookmarks = svc.store().list_bookmarks().unwrap_or_default();
                let redirect = match t.scheme {
                    deep_link::Scheme::Ssh => {
                        let (h, p, _) = crate::connect::resolved_destination(
                            &t.host,
                            t.port_or_default(),
                            t.user.as_deref().unwrap_or(""),
                        );
                        (h != t.host || p != t.port_or_default()).then(|| {
                            if h.contains(':') {
                                format!("[{h}]:{p}")
                            } else {
                                format!("{h}:{p}")
                            }
                        })
                    }
                    deep_link::Scheme::Telnet => None,
                };
                (deep_link::matching_bookmark(&bookmarks, &t), redirect)
            },
            move |root: &mut Root, (bookmark, redirect), window, cx| {
                root.ask_about_link(target, bookmark, redirect, window, cx);
            },
        );
    }

    fn ask_about_link(
        &mut self,
        target: Target,
        bookmark: Option<(String, String)>,
        redirect: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let text = target.quick_text();
        let alt = bookmark.map(|(id, title)| {
            let this = cx.entity();
            app::ConfirmAlt {
                label: format!(
                    "Use bookmark \"{}\"",
                    crate::ui::display::title_text(&title, "this bookmark")
                ),
                then: Rc::new(move |window, cx| {
                    let id = id.clone();
                    this.update(cx, |r, cx| r.connect_bookmark(id, Dest::NewTab, window, cx))
                }),
            }
        });
        let spec = app::ConfirmSpec {
            title: "Open a link?".into(),
            message: question(&target, redirect.as_deref()),
            confirm_label: "Connect".into(),
            // Danger: focus starts on Cancel, Enter alone never confirms, and keys typed in the
            // first moments are ignored (the window may have been busy with something else).
            danger: true,
            unattended: true,
            alt,
            details: Vec::new(),
            then: Rc::new(move |window, cx| {
                let text = text.clone();
                this.update(cx, |r, cx| r.open_connect(text, window, cx))
            }),
        };
        self.link_modal = Some(self.next_modal);
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    /// The dialog about a link closed (any way): the next request may be handled.
    pub(super) fn link_modal_closed(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.link_modal != Some(id) {
            return;
        }
        self.link_modal = None;
        self.external.finish();
        // After the answer's own action (deferred by the dialog) has run.
        let this = cx.entity();
        window.defer(cx, move |window, cx| {
            this.update(cx, |r, cx| r.pump_external(window, cx))
        });
    }

    /// `user@host[:port]` or `telnet://host:port`: the ordinary quick-connect path (history,
    /// ssh_config, host-key and password prompts). Re-checked with the strict parsers first.
    fn open_connect(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let is_telnet = text.starts_with("telnet://");
        let checked = if is_telnet {
            deep_link::parse_url(&text)
        } else {
            deep_link::parse_connect(&text)
        };
        if let Err(e) = checked {
            self.toast(
                ToastLevel::Warning,
                format!("A connection request was refused: {e}."),
                cx,
            );
            return;
        }
        let t = text.clone();
        app::with_store(
            cx,
            move |s| {
                let _ = s.store().record_quick_connect(&t);
            },
            |_, _, _| {},
        );
        if let Some(r) = crate::streams::quick::parse(&text) {
            match r {
                Ok(plan) => self.open_stream(plan, window, cx),
                Err(e) => self.toast(ToastLevel::Warning, e, cx),
            }
            return;
        }
        let args = SshArgs {
            target: text,
            ..SshArgs::default()
        };
        match SshStart::from_args(&args) {
            Ok(start) => self.open_ssh(
                start,
                SavedSecrets::default(),
                TerminalOverrides::default(),
                None,
                window,
                cx,
            ),
            Err(e) => self.toast(ToastLevel::Warning, e, cx),
        }
    }

    /// `--bookmark <name-or-id>`: an exact id or a unique exact title; the ordinary bookmark path.
    fn open_named_bookmark(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = deep_link::check_bookmark_name(&name) {
            self.toast(ToastLevel::Warning, format!("Not opened: {e}."), cx);
            return;
        }
        let Some(svc) = app::services(cx) else {
            return;
        };
        let n = name.clone();
        app::bg_in(
            window,
            cx,
            move || {
                svc.store()
                    .list_bookmarks()
                    .map(|b| deep_link::find_bookmark_by_name(&b, &n))
            },
            move |root: &mut Root, r, window, cx| {
                let shown = crate::ui::display::title_text(&name, "that name");
                match r {
                    Ok(NameLookup::One(id, _)) => {
                        root.connect_bookmark(id, Dest::NewTab, window, cx)
                    }
                    Ok(NameLookup::NotFound) => root.toast(
                        ToastLevel::Warning,
                        format!("No bookmark is named \"{shown}\"."),
                        cx,
                    ),
                    Ok(NameLookup::Ambiguous) => root.toast(
                        ToastLevel::Warning,
                        format!(
                            "More than one bookmark is named \"{shown}\"; open it from the sidebar or give its id."
                        ),
                        cx,
                    ),
                    Err(e) => root.toast(
                        ToastLevel::Error,
                        format!("Bookmarks could not be read: {e}"),
                        cx,
                    ),
                }
                root.sync_focus(window, cx);
            },
        );
    }

    /// Requests from a later launch (`single_instance`).
    pub(super) fn queue_handoff_opens(
        &mut self,
        opens: Vec<Open>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for o in opens {
            self.enqueue_open(o, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Open {
        Open::Url(s.into())
    }

    #[test]
    fn nothing_is_handled_before_the_store_is_open_and_nothing_is_lost() {
        let mut q = ExternalQueue::default();
        assert!(q.push(url("ssh://a")));
        assert!(q.push(Open::Connect("b".into())));
        assert_eq!(q.next(false), None);
        assert_eq!(q.len(), 2);
        assert_eq!(q.next(true), Some(url("ssh://a")));
        // A question is on screen: the next one waits, even though it is not a link.
        assert_eq!(q.next(true), None);
        q.finish();
        assert_eq!(q.next(true), Some(Open::Connect("b".into())));
        assert_eq!(q.next(true), None);
    }

    #[test]
    fn requests_that_need_no_question_do_not_block_each_other() {
        let mut q = ExternalQueue::default();
        for i in 0..3 {
            assert!(q.push(Open::Bookmark(format!("b{i}"))));
        }
        for i in 0..3 {
            assert_eq!(q.next(true), Some(Open::Bookmark(format!("b{i}"))));
        }
    }

    #[test]
    fn two_links_in_quick_succession_are_asked_one_after_the_other_in_order() {
        let mut q = ExternalQueue::default();
        q.push(url("ssh://one"));
        q.push(url("ssh://two"));
        assert_eq!(q.next(true), Some(url("ssh://one")));
        assert_eq!(q.next(true), None);
        q.finish();
        assert_eq!(q.next(true), Some(url("ssh://two")));
    }

    #[test]
    fn the_queue_is_bounded_and_says_so() {
        let mut q = ExternalQueue::default();
        for i in 0..MAX_WAITING {
            assert!(q.push(url(&format!("ssh://h{i}"))));
        }
        assert!(
            !q.push(url("ssh://over")),
            "the caller shows a toast for this"
        );
        assert_eq!(q.len(), MAX_WAITING);
    }

    #[test]
    fn the_question_shows_the_exact_destination_and_where_it_came_from() {
        let t = deep_link::parse_url("ssh://alice@Host.Example:2222").expect("link");
        let q = question(&t, None);
        assert_eq!(
            q,
            "Open a connection to alice@host.example:2222? This link came from outside NekoTerm."
        );
        let q = question(&t, Some("10.0.0.5:22"));
        assert!(q.contains("Your ssh_config sends this name to 10.0.0.5:22."));
        let t = deep_link::parse_url("telnet://[::1]").expect("link");
        assert!(question(&t, None).contains("[::1]:23? This link came from outside NekoTerm."));
        assert!(question(&t, None).contains("not encrypted"));
    }
}
