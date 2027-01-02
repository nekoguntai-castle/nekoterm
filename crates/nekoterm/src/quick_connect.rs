//! The quick-connect bar (Ctrl+Shift+G, the sidebar's "Quick connect" button, the palette).
//!
//! It is the bar the app always had, extended rather than replaced: one row to type an address
//! (host, alias, `user@host:port`, `telnet://...`, `serial:...`) and a second row with the
//! protocol, port, user, baud and the "Private" box. A bar fits the keyboard ownership rules
//! (`ui/focus.rs`: one `QuickConnect` layer whose focus handle is this view's container) and
//! the existing suggestions and "Save as bookmark" without a second kind of overlay; a dialog
//! would have needed a new modal for a few short fields. The pure parts are in `quick_form`.

use crate::app::{self, AppRequest};
use crate::quick_form::{self, Fields, PROTOCOLS, Protocol};
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{self, hsla};
use crate::ui::scale::{R_CONTROL, T_BODY, T_CAPTION, T_SMALL};
use crate::ui::text_buffer::Charset;
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, checkbox, segment, segmented_fit};
use gpui::{
    AppContext, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

pub enum QuickEvent {
    /// Connect to this address; `private`: save nothing about it.
    Connect {
        text: String,
        private: bool,
        /// Mosh or Eternal Terminal instead of plain SSH (an SSH address only).
        session: Option<crate::resilient::Kind>,
    },
    Cancel,
}

/// Turn a history entry (`[user@]host[:port]`, `telnet://...`, `serial:...`) into form fields
/// so the user can inspect or adjust them before connecting.
pub fn fields_from_suggestion(text: &str) -> Fields {
    let t = text.trim();
    if let Some(f) = quick_form::absorb(t, &Fields::default()) {
        return f;
    }
    let (user, host, port) = nekoterm_core::ssh::parse_target(t);
    Fields {
        protocol: Protocol::Ssh,
        host: if host.is_empty() { t.to_string() } else { host },
        port: port.map(|p| p.to_string()).unwrap_or_default(),
        user: user.unwrap_or_default(),
        baud: String::new(),
    }
}

/// History entries that start with (or contain) what was typed, most recent first, capped.
pub fn suggestions(history: &[String], typed: &str, max: usize) -> Vec<String> {
    let t = typed.trim().to_lowercase();
    let mut starts: Vec<String> = Vec::new();
    let mut contains: Vec<String> = Vec::new();
    for h in history {
        let l = h.to_lowercase();
        if l == t {
            continue;
        }
        if t.is_empty() || l.starts_with(&t) {
            starts.push(h.clone());
        } else if l.contains(&t) {
            contains.push(h.clone());
        }
    }
    starts.extend(contains);
    starts.truncate(max);
    starts
}

/// One autocomplete suggestion in Quick Connect: either a recent entry or an alias from
/// `~/.ssh/config`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Suggestion {
    History(String),
    SshConfig {
        /// Raw alias passed to quick-connect when selected.
        alias: String,
        /// Sanitized alias for display.
        label: String,
        /// Sanitized `user@hostname:port` hint.
        detail: String,
    },
    /// A saved bookmark, matched by title or host; picking it opens the bookmark.
    Bookmark {
        id: String,
        /// Sanitized title for display.
        label: String,
        /// Sanitized `user@host` hint.
        detail: String,
        /// The bookmark title, what typing it exactly means.
        title: String,
    },
}

/// What typed text means among the saved bookmarks (see [`exact_bookmark`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExactBookmark {
    /// No bookmark has this title.
    None,
    /// Exactly one does: Enter opens it.
    One(String),
    /// Several do: Enter asks which, instead of sending the name to the network.
    Many,
}

/// Is `typed` (trimmed, case ignored) the title of a saved bookmark?
pub fn exact_bookmark(
    bookmarks: &[nekoterm_store::model::BookmarkSummary],
    typed: &str,
) -> ExactBookmark {
    let t = typed.trim();
    if t.is_empty() {
        return ExactBookmark::None;
    }
    // The suggestions' case rule (`to_lowercase`), so a row that is listed is also what Enter means.
    let t = t.to_lowercase();
    let mut hits = bookmarks
        .iter()
        .filter(|b| b.title.trim().to_lowercase() == t);
    match (hits.next(), hits.next()) {
        (None, _) => ExactBookmark::None,
        (Some(b), None) => ExactBookmark::One(b.id.clone()),
        (Some(_), Some(_)) => ExactBookmark::Many,
    }
}

/// Where the saved-bookmark list stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BookmarksState {
    Loading,
    Ready,
    /// The store could not be read: names cannot be told from hosts.
    Failed,
}

/// What Enter does with a bare name while the bookmark list may not be known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnterGate {
    Proceed,
    /// The list is still loading: say so, do not connect yet.
    Wait,
    /// The list could not be read: say so, do not guess.
    Unreadable,
}

/// A bare word (no `@`, `.`, `:` or `/`) could be a bookmark name; until the list is known Enter
/// must not send it to the network as a host name. A typed user or port means a host was meant.
pub fn enter_gate(state: BookmarksState, typed: &str, user_or_port_typed: bool) -> EnterGate {
    let t = typed.trim();
    let bare = !t.is_empty() && !t.contains(['@', '.', ':', '/']);
    if !bare || user_or_port_typed {
        return EnterGate::Proceed;
    }
    match state {
        BookmarksState::Ready => EnterGate::Proceed,
        BookmarksState::Loading => EnterGate::Wait,
        BookmarksState::Failed => EnterGate::Unreadable,
    }
}

/// The most suggestions shown at once.
const MAX_SHOWN: usize = 6;

/// The one bookmark that goes where the address `text` goes (same protocol, host, port and user);
/// none when several do.
fn bookmark_at(places: &[Place], text: &str) -> Option<String> {
    let want = Place::of(String::new(), &quick_form::bookmark_for(text).ok()?.session)?;
    let mut hits = places
        .iter()
        .filter(|p| p.key == want.key && p.user == want.user);
    match (hits.next(), hits.next()) {
        (Some(p), None) => Some(p.id.clone()),
        _ => None,
    }
}

/// Where a bookmark goes.
#[derive(Clone, Debug)]
struct Place {
    /// `Session::destination_key`, which ignores the case of the user name.
    key: String,
    /// The user name as written: `Admin` and `admin` can be two accounts.
    user: String,
    id: String,
}

impl Place {
    fn of(id: String, s: &nekoterm_store::Session) -> Option<Place> {
        Some(Place {
            key: s.destination_key()?,
            user: s.username().to_string(),
            id,
        })
    }
}

fn bookmark_row(b: &nekoterm_store::model::BookmarkSummary) -> Suggestion {
    Suggestion::Bookmark {
        id: b.id.clone(),
        label: crate::ui::display::title_text(&b.title, "(unnamed)"),
        detail: crate::ssh_import::format_endpoint(
            &b.host,
            Some(b.username.as_str()).filter(|u| !u.is_empty()),
            0,
        ),
        title: b.title.clone(),
    }
}

/// Saved bookmarks whose title or host matches `typed`, title prefix matches first. Nothing typed:
/// none (the recent list is what an empty bar shows).
fn bookmark_matches(
    bookmarks: &[nekoterm_store::model::BookmarkSummary],
    typed: &str,
) -> Vec<Suggestion> {
    let t = typed.trim().to_lowercase();
    if t.is_empty() {
        return Vec::new();
    }
    let mut starts = Vec::new();
    let mut contains = Vec::new();
    for b in bookmarks {
        let title = b.title.to_lowercase();
        let host = b.host.to_lowercase();
        let item = bookmark_row(b);
        if title.starts_with(&t) {
            starts.push(item);
        } else if title.contains(&t) || host.contains(&t) {
            contains.push(item);
        }
    }
    starts.extend(contains);
    starts
}

impl Suggestion {
    pub fn connect_text(&self) -> &str {
        match self {
            Suggestion::History(s) => s,
            Suggestion::SshConfig { alias, .. } => alias,
            Suggestion::Bookmark { title, .. } => title,
        }
    }
}

fn history_matches_alias(entry: &str, alias: &str) -> bool {
    let trimmed = entry.trim();
    if trimmed.eq_ignore_ascii_case(alias) {
        return true;
    }
    let stripped = trimmed
        .strip_prefix("ssh://")
        .or_else(|| trimmed.strip_prefix("SSH://"))
        .unwrap_or(trimmed);
    let (_, host, _) = nekoterm_core::ssh::parse_target(stripped);
    !host.is_empty() && host.eq_ignore_ascii_case(alias)
}

/// Merge recent history suggestions with discovered `~/.ssh/config` hosts, capped at `max`.
///
/// - Recent history items appear first (exact behavior of [`suggestions`]).
/// - `~/.ssh/config` hosts whose alias already appears in `history` are skipped.
/// - Query filtering matches `alias`, `hostname`, or `user` (case-insensitive), ranking alias
///   prefix matches before substring matches.
/// - Selecting an SSH config item connects using its alias.
pub fn merge_suggestions(
    history: &[String],
    bookmarks: &[nekoterm_store::model::BookmarkSummary],
    ssh_hosts: &[nekoterm_core::ssh::HostSummary],
    typed: &str,
    max: usize,
) -> Vec<Suggestion> {
    let mut out = bookmark_matches(bookmarks, typed);
    out.truncate(max);
    out.extend(
        suggestions(history, typed, max)
            .into_iter()
            .map(Suggestion::History),
    );
    out.truncate(max);
    if out.len() >= max || ssh_hosts.is_empty() {
        return out;
    }
    let t = typed.trim().to_lowercase();
    let mut seen_aliases: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut starts: Vec<Suggestion> = Vec::new();
    let mut contains: Vec<Suggestion> = Vec::new();

    for h in ssh_hosts {
        let alias_lower = h.alias.to_lowercase();
        if alias_lower.is_empty() || !seen_aliases.insert(alias_lower.clone()) {
            continue;
        }
        if history.iter().any(|e| history_matches_alias(e, &h.alias)) {
            continue;
        }
        if alias_lower == t {
            continue;
        }
        let host_lower = h.hostname.to_lowercase();
        let user_lower = h.user.as_deref().unwrap_or("").to_lowercase();
        let item = Suggestion::SshConfig {
            alias: h.alias.clone(),
            label: crate::ui::display::title_text(&h.alias, "(unnamed)"),
            detail: crate::ssh_import::format_endpoint(&h.hostname, h.user.as_deref(), h.port),
        };
        if t.is_empty() || alias_lower.starts_with(&t) {
            starts.push(item);
        } else if alias_lower.contains(&t) || host_lower.contains(&t) || user_lower.contains(&t) {
            contains.push(item);
        }
    }
    for s in starts.into_iter().chain(contains) {
        if out.len() >= max {
            break;
        }
        out.push(s);
    }
    out
}

pub struct QuickConnect {
    /// The layer's focus handle (`focus_handle`): focus anywhere inside the bar is "inside". When
    /// it is given focus itself it passes it to the address field.
    focus: FocusHandle,
    host: Entity<TextField>,
    port: Entity<TextField>,
    user: Entity<TextField>,
    baud: Entity<TextField>,
    protocol: Protocol,
    /// The "Session" choice of an SSH address.
    session: Option<crate::resilient::Kind>,
    private: bool,
    history: Vec<String>,
    ssh_hosts: Vec<nekoterm_core::ssh::HostSummary>,
    bookmarks: Vec<nekoterm_store::model::BookmarkSummary>,
    bookmarks_state: BookmarksState,
    places: Vec<Place>,
    shown: Vec<Suggestion>,
    selected: Option<usize>,
    error: Option<String>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<QuickEvent> for QuickConnect {}
impl EventEmitter<AppRequest> for QuickConnect {}

impl Focusable for QuickConnect {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl QuickConnect {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> QuickConnect {
        let host = cx.new(|cx| {
            TextField::new("quick-connect-field", cx).placeholder(Protocol::Ssh.host_hint())
        });
        let port = cx.new(|cx| {
            TextField::new("quick-connect-port", cx)
                .placeholder("22")
                .with_charset(Charset::Digits)
                .with_max_chars(5)
        });
        let user = cx.new(|cx| TextField::new("quick-connect-user", cx).placeholder("user"));
        let baud = cx.new(|cx| {
            TextField::new("quick-connect-baud", cx)
                .placeholder("9600")
                .with_charset(Charset::Digits)
                .with_max_chars(9)
        });
        let focus = cx.focus_handle();
        let mut subs = vec![cx.on_focus(&focus, window, |this, window, cx| {
            this.host.update(cx, |f, _| f.focus(window));
        })];
        for (ix, f) in [&host, &port, &user, &baud].into_iter().enumerate() {
            subs.push(
                cx.subscribe_in(
                    f,
                    window,
                    move |this, f, ev: &FieldEvent, _window, cx| match ev {
                        FieldEvent::Changed => {
                            this.error = None;
                            this.selected = None;
                            if ix == 0 {
                                let typed = f.read(cx).text().to_string();
                                this.typed_in_host(&typed, cx);
                            } else {
                                this.refresh_suggestions(cx);
                            }
                            cx.notify();
                        }
                        FieldEvent::Submit => this.submit(cx),
                        FieldEvent::Cancel => cx.emit(QuickEvent::Cancel),
                    },
                ),
            );
        }
        host.update(cx, |f, _| f.focus(window));
        let mut q = QuickConnect {
            focus,
            host,
            port,
            user,
            baud,
            protocol: Protocol::Ssh,
            private: false,
            session: None,
            history: Vec::new(),
            ssh_hosts: Vec::new(),
            bookmarks: Vec::new(),
            bookmarks_state: BookmarksState::Loading,
            places: Vec::new(),
            shown: Vec::new(),
            selected: None,
            error: None,
            _subs: subs,
        };
        q.load_history(cx);
        q.load_bookmarks(cx);
        q.load_ssh_hosts(cx);
        q
    }

    fn refresh_suggestions(&mut self, cx: &mut gpui::App) {
        let prev = self.selected.and_then(|i| self.shown.get(i).cloned());
        let typed = self.host.read(cx).text().to_string();
        let hosts = if self.protocol == Protocol::Ssh {
            &self.ssh_hosts[..]
        } else {
            &[]
        };
        // A private connection never goes through a bookmark: none is offered.
        let books = if self.private {
            &[]
        } else {
            &self.bookmarks[..]
        };
        self.shown = merge_suggestions(&self.history, books, hosts, &typed, MAX_SHOWN);
        self.selected = prev.and_then(|p| self.shown.iter().position(|s| *s == p));
        self.mark_place(cx);
    }

    /// What was typed in the address field: suggestions, and the protocol follows a typed
    /// `telnet://` or `serial:` address.
    fn typed_in_host(&mut self, typed: &str, cx: &mut Context<Self>) {
        if let Some(f) = quick_form::absorb(typed, &self.fields(cx)) {
            self.apply(&f, cx);
        }
        self.selected = None;
        self.refresh_suggestions(cx);
        // A title typed in full is what Enter opens: show that row as chosen before Enter.
        if self.protocol == Protocol::Ssh
            && !self.user_or_port_typed(cx)
            && let ExactBookmark::One(id) = exact_bookmark(&self.bookmarks, typed)
        {
            self.selected = self
                .shown
                .iter()
                .position(|s| matches!(s, Suggestion::Bookmark { id: i, .. } if *i == id));
        }
    }

    /// An address typed in full that is one bookmark's place is that bookmark, with its saved login
    /// and settings: its row is shown as chosen, as for a title typed in full. Enter opens what is
    /// chosen; with nothing chosen (Up lets go of the row) it connects to the address alone.
    fn mark_place(&mut self, cx: &mut gpui::App) {
        if self.selected.is_some() || self.private {
            return;
        }
        let Some(id) = self.typed_place(cx) else {
            return;
        };
        let is_it = |s: &Suggestion| matches!(s, Suggestion::Bookmark { id: i, .. } if *i == id);
        let at = match self.shown.iter().position(is_it) {
            Some(at) => at,
            None => {
                let Some(b) = self.bookmarks.iter().find(|b| b.id == id) else {
                    return;
                };
                self.shown.insert(0, bookmark_row(b));
                self.shown.truncate(MAX_SHOWN);
                0
            }
        };
        self.selected = Some(at);
    }

    /// The bookmark that goes to the address in the form.
    fn typed_place(&self, cx: &gpui::App) -> Option<String> {
        let text = quick_form::compose(&self.fields(cx)).ok()?;
        bookmark_at(&self.places, &text)
    }

    /// The "Private" box: the bookmark rows go with it, a chosen one too.
    fn toggle_private(&mut self, cx: &mut Context<Self>) {
        self.private = !self.private;
        self.refresh_suggestions(cx);
        cx.notify();
    }

    /// The form as the pure model sees it.
    fn fields(&self, cx: &gpui::App) -> Fields {
        Fields {
            protocol: self.protocol,
            host: self.host.read(cx).text().to_string(),
            port: self.port.read(cx).text().to_string(),
            user: self.user.read(cx).text().to_string(),
            baud: self.baud.read(cx).text().to_string(),
        }
    }

    /// Show `f` in the form (no field event is emitted by this).
    fn apply(&mut self, f: &Fields, cx: &mut Context<Self>) {
        self.set_protocol(f.protocol, cx);
        self.host.update(cx, |t, cx| t.set_text(&f.host, cx));
        self.port.update(cx, |t, cx| t.set_text(&f.port, cx));
        self.user.update(cx, |t, cx| t.set_text(&f.user, cx));
        self.baud.update(cx, |t, cx| t.set_text(&f.baud, cx));
        cx.notify();
    }

    fn set_protocol(&mut self, p: Protocol, cx: &mut Context<Self>) {
        self.selected = None;
        let old = self.protocol;
        self.protocol = p;
        self.selected = None;
        self.error = None;
        // A port that still holds the old protocol's default goes back to "default"; one the user
        // typed stays.
        if old != p {
            let cur = self.port.read(cx).text().to_string();
            let next = quick_form::port_after_protocol_change(old, &cur);
            if next != cur {
                self.port.update(cx, |t, cx| t.set_text(&next, cx));
            }
        }
        let hint = p.host_hint();
        self.host.update(cx, |t, cx| t.set_placeholder(hint, cx));
        let dp = p.default_port().map(|p| p.to_string()).unwrap_or_default();
        self.port.update(cx, |t, cx| t.set_placeholder(dp, cx));
        self.refresh_suggestions(cx);
        cx.notify();
    }

    fn load_history(&mut self, cx: &mut Context<Self>) {
        app::with_store(
            cx,
            |s| {
                // With history off there are no suggestions.
                if !s
                    .store()
                    .settings()
                    .map(|c| c.history_enabled)
                    .unwrap_or(true)
                {
                    return Vec::new();
                }
                s.store()
                    .recent_quick_connects(50)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|e| e.text)
                    .collect::<Vec<String>>()
            },
            |this, h, cx| {
                this.history = h.unwrap_or_default();
                this.refresh_suggestions(cx);
                cx.notify();
            },
        );
    }

    fn load_bookmarks(&mut self, cx: &mut Context<Self>) {
        app::with_store(
            cx,
            |s| {
                let list = s
                    .store()
                    .list_summaries()
                    .map_err(|e| app::describe_store_error(&e))?;
                let ids: Vec<String> = list.iter().map(|b| b.id.clone()).collect();
                // Not readable: addresses are then only addresses, titles still work.
                let places = s
                    .store()
                    .get_bookmarks(&ids)
                    .map(|all| {
                        all.into_iter()
                            .filter_map(|(id, b)| Place::of(id, &b.session))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Ok::<_, String>((list, places))
            },
            |this, b, cx| {
                match b {
                    Some(Ok((list, places))) => {
                        this.bookmarks = list;
                        this.places = places;
                        this.bookmarks_state = BookmarksState::Ready;
                    }
                    Some(Err(why)) => {
                        eprintln!("nekoterm: quick connect could not read the bookmarks: {why}");
                        this.bookmarks_state = BookmarksState::Failed;
                    }
                    None => this.bookmarks_state = BookmarksState::Failed,
                }
                this.refresh_suggestions(cx);
                cx.notify();
            },
        );
    }

    fn load_ssh_hosts(&mut self, cx: &mut Context<Self>) {
        app::bg(
            cx,
            || {
                nekoterm_core::ssh::SshConfig::load_default_cached()
                    .map(|c| c.list_hosts())
                    .unwrap_or_default()
            },
            |this, hosts, cx| {
                this.ssh_hosts = hosts;
                this.refresh_suggestions(cx);
                cx.notify();
            },
        );
    }

    pub fn set_error(&mut self, e: Option<String>, cx: &mut Context<Self>) {
        self.error = e;
        cx.notify();
    }

    /// Put an address in the form (the protocol follows it).
    pub fn set_text(&mut self, t: &str, cx: &mut Context<Self>) {
        self.selected = None;
        self.error = None;
        match quick_form::absorb(t, &self.fields(cx)) {
            Some(f) => self.apply(&f, cx),
            None => self.host.update(cx, |f, cx| f.set_text(t, cx)),
        }
        self.selected = None;
        self.refresh_suggestions(cx);
        cx.notify();
    }

    /// Populate all form fields from a history suggestion without connecting.
    fn fill_suggestion(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let f = fields_from_suggestion(text);
        self.apply(&f, cx);
        self.error = None;
        self.selected = None;
        self.refresh_suggestions(cx);
        self.host.update(cx, |t, _| t.focus(window));
        cx.notify();
    }

    /// Enter: connect to the highlighted suggestion, else to what the form says.
    fn submit(&mut self, cx: &mut Context<Self>) {
        if let Some(s) = self.selected.and_then(|i| self.shown.get(i)).cloned() {
            self.connect_suggestion(&s, cx);
            return;
        }
        // A bookmark name typed in full is the bookmark, never a host name for the network. A typed
        // User or Port means a host was meant: that stays the host path.
        if self.protocol == Protocol::Ssh && !self.user_or_port_typed(cx) {
            let typed = self.host.read(cx).text().to_string();
            match enter_gate(self.bookmarks_state, &typed, false) {
                EnterGate::Proceed => {}
                EnterGate::Wait => {
                    self.set_error(
                        Some("Still loading your bookmarks. Press Enter again in a moment.".into()),
                        cx,
                    );
                    return;
                }
                EnterGate::Unreadable => {
                    self.set_error(
                        Some(
                            "Your bookmarks could not be read, so a name cannot be told from a host. Type user@host to connect."
                                .into(),
                        ),
                        cx,
                    );
                    return;
                }
            }
            match exact_bookmark(&self.bookmarks, &typed) {
                // Private: the address when the title is one, else no guess (the name of a bookmark
                // is not sent to the network).
                ExactBookmark::One(_) | ExactBookmark::Many if self.private => {
                    if !self.title_is_address(&typed) {
                        self.set_error(
                            Some("A Private tab needs an address, not a bookmark's name.".into()),
                            cx,
                        );
                        return;
                    }
                }
                ExactBookmark::One(id) => {
                    cx.emit(AppRequest::Connect {
                        bookmark_id: id,
                        new_tab: true,
                    });
                    return;
                }
                ExactBookmark::Many => {
                    self.set_error(
                        Some("Several bookmarks have this name. Pick one from the list.".into()),
                        cx,
                    );
                    return;
                }
                ExactBookmark::None => {}
            }
        }
        let f = self.fields(cx);
        if f.host.trim().is_empty() {
            cx.emit(QuickEvent::Cancel);
            return;
        }
        match quick_form::compose(&f) {
            Ok(text) => {
                let private = self.private;
                let session = self.chosen_session();
                cx.emit(QuickEvent::Connect {
                    text,
                    private,
                    session,
                })
            }
            Err(e) => self.compose_failed(e, cx),
        }
    }

    /// Is this bookmark title also a place to connect to: a whole address (`user@host`, `host:port`), or the
    /// host of a bookmark that has it?
    fn title_is_address(&self, typed: &str) -> bool {
        let t = typed.trim();
        let (user, host, port) = nekoterm_core::ssh::parse_target(t);
        user.is_some()
            || port.is_some()
            || host.contains('.')
            || self
                .bookmarks
                .iter()
                .any(|b| b.title.trim().eq_ignore_ascii_case(t) && b.host.eq_ignore_ascii_case(t))
    }

    fn user_or_port_typed(&self, cx: &gpui::App) -> bool {
        !self.user.read(cx).text().trim().is_empty() || !self.port.read(cx).text().trim().is_empty()
    }

    /// The session choice counts only while it is on screen.
    fn chosen_session(&self) -> Option<crate::resilient::Kind> {
        self.session.filter(|_| self.protocol == Protocol::Ssh)
    }

    /// Connect to a picked suggestion: a bookmark opens as a bookmark, the rest as an address.
    fn connect_suggestion(&mut self, s: &Suggestion, cx: &mut Context<Self>) {
        match s {
            Suggestion::Bookmark { id, .. } => cx.emit(AppRequest::Connect {
                bookmark_id: id.clone(),
                new_tab: true,
            }),
            _ => cx.emit(QuickEvent::Connect {
                text: s.connect_text().to_string(),
                private: self.private,
                session: self.chosen_session(),
            }),
        }
    }

    /// The form could not be turned into an address. A password typed in the User field is
    /// cleared, so it does not stay on screen.
    fn compose_failed(&mut self, e: String, cx: &mut Context<Self>) {
        if crate::ssh_view::user_has_password(self.user.read(cx).text()) {
            self.user.update(cx, |t, cx| t.clear(cx));
        }
        self.set_error(Some(e), cx);
    }

    fn on_key(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.key == "tab" {
            // Tab and Shift+Tab move between the bar's controls and stay inside it.
            crate::ui::focus::move_focus(w, cx, !ev.keystroke.modifiers.shift);
            cx.stop_propagation();
            return;
        }
        let n = self.shown.len();
        match ev.keystroke.key.as_str() {
            "down" if n > 0 => {
                self.selected = Some(self.selected.map_or(0, |i| (i + 1).min(n - 1)));
                cx.stop_propagation();
                cx.notify();
            }
            "up" if n > 0 => {
                self.selected = match self.selected {
                    Some(0) | None => None,
                    Some(i) => Some(i - 1),
                };
                cx.stop_propagation();
                cx.notify();
            }
            "escape" => {
                cx.stop_propagation();
                cx.emit(QuickEvent::Cancel);
            }
            _ => {}
        }
    }
}

fn dim_text(p: &nekoterm_ui::ui::palette::Palette, text: &'static str) -> gpui::Div {
    div().flex_none().text_color(hsla(p.text_dim)).child(text)
}

impl Render for QuickConnect {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        for f in [&self.host, &self.port, &self.user, &self.baud] {
            f.update(cx, |f, _| f.set_palette(p));
        }
        let proto = self.protocol;
        let mut segs = Vec::new();
        for pr in PROTOCOLS {
            segs.push(segment(
                ("qc-proto", pr as usize),
                pr.label(),
                pr == proto,
                &p,
                cx.listener(move |this, _e, _w, cx| this.set_protocol(pr, cx)),
            ));
        }
        let field_box = |f: &Entity<TextField>, w: f32| div().w(px(w)).flex_none().child(f.clone());
        let dim = |t: &'static str| div().flex_none().text_color(hsla(p.text_dim)).child(t);
        let mut options =
            div()
                .hbox_center()
                .gap(px(8.0))
                .child(segmented_fit("qc-protocol", &p, segs));
        if proto == Protocol::Ssh {
            let choices = [
                None,
                Some(crate::resilient::Kind::Mosh),
                Some(crate::resilient::Kind::Et),
            ];
            let segs = choices
                .into_iter()
                .enumerate()
                .map(|(i, kind)| {
                    segment(
                        ("qc-session", i),
                        kind.map_or("SSH", crate::resilient::name),
                        kind == self.session,
                        &p,
                        cx.listener(move |this, _e, _w, cx| {
                            this.session = kind;
                            cx.notify();
                        }),
                    )
                })
                .collect();
            options =
                options
                    .child(dim_text(&p, "Session"))
                    .child(segmented_fit("qc-session", &p, segs));
        }
        if proto.uses_user() {
            options = options
                .child(dim("User name"))
                .child(field_box(&self.user, 130.0));
        }
        if proto.uses_port() {
            options = options
                .child(dim("Port"))
                .child(field_box(&self.port, 70.0));
        }
        if proto.uses_baud() {
            options = options
                .child(dim("Baud rate"))
                .child(field_box(&self.baud, 90.0));
        }
        options = options
            .child(div().flex_1())
            .child(
                checkbox(
                    "qc-private",
                    crate::bar_text::PRIVATE_LABEL,
                    self.private,
                    true,
                    &p,
                    cx.listener(|this, _e, _w, cx| this.toggle_private(cx)),
                )
                .tooltip(crate::ui::tooltip::tooltip(crate::bar_text::PRIVATE_TIP, p)),
            )
            .child(
                Btn::primary("qc-connect", "Connect", &p)
                    .on(cx.listener(|this, _e, _w, cx| this.submit(cx))),
            );
        let mut col = div()
            .id("quick-connect")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .vbox()
            .w_full()
            .px(px(10.0))
            .py(px(6.0))
            .gap(px(4.0))
            .flex_none()
            .bg(hsla(p.raised))
            .border_b_1()
            .border_color(hsla(p.border))
            .text_size(px(T_BODY))
            .text_color(hsla(p.text))
            .child(
                div()
                    .hbox_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_none()
                            .text_color(hsla(p.text_dim))
                            .child("Quick connect"),
                    )
                    .child(div().flex_1().child(self.host.clone()))
                    .child(
                        Btn::secondary("qc-save", "Save as bookmark", &p)
                            .on(cx.listener(|this, _e, _w, cx| {
                                let f = this.fields(cx);
                                if f.host.trim().is_empty() {
                                    return;
                                }
                                match quick_form::compose(&f) {
                                    Ok(t) => cx.emit(AppRequest::SaveQuickAsBookmark(t)),
                                    Err(e) => this.compose_failed(e, cx),
                                }
                            }))
                            .debug_selector(|| "qc-save".to_string()),
                    )
                    .child(
                        div()
                            .id("qc-close")
                            .debug_selector(|| "qc-close".to_string())
                            .flex_none()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(R_CONTROL))
                            .cursor_pointer()
                            .text_color(hsla(p.text_dim))
                            .hover({
                                let (hover, text) = (p.hover, p.text);
                                move |s| s.bg(hsla(hover)).text_color(hsla(text))
                            })
                            .tooltip(crate::ui::tooltip::tooltip("Close (Esc)", p))
                            .child("\u{00d7}")
                            .on_click(cx.listener(|_this, _e, _w, cx| cx.emit(QuickEvent::Cancel))),
                    ),
            )
            .child(options);
        if let Some(hint) = proto.protocol_hint() {
            col = col.child(
                div()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .child(hint),
            );
        }
        for (i, s) in self.shown.iter().enumerate() {
            let sel = self.selected == Some(i);
            let picked = s.clone();
            let connect_text = match s {
                // Fill puts the bookmark host in the form; it connects only by its id.
                Suggestion::Bookmark { detail, .. } => detail.clone(),
                _ => s.connect_text().to_string(),
            };
            let fill_text = connect_text.clone();
            let tag = match s {
                Suggestion::Bookmark { .. } => "bookmark",
                _ => "ssh_config",
            };
            let fill_hover = p.hover;
            let fill_text_color = p.text;
            let mut row = div()
                .id(("qc-suggest", i))
                .px(px(8.0))
                .py(px(2.0))
                .rounded(px(R_CONTROL))
                .cursor_pointer()
                .hbox_center()
                .justify_between()
                .gap(px(8.0))
                .bg(hsla(if sel { p.selected } else { p.raised }))
                .text_color(hsla(if sel { p.selected_text } else { p.text_dim }));
            match s {
                Suggestion::History(text) => {
                    row = row.child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .child(crate::ui::display::display_text(text, 80)),
                    );
                }
                Suggestion::Bookmark { label, detail, .. }
                | Suggestion::SshConfig { label, detail, .. } => {
                    row = row
                        .child(
                            div()
                                .text_color(hsla(if sel { p.selected_text } else { p.text }))
                                .child(label.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .px(px(4.0))
                                .rounded(px(R_CONTROL))
                                .border_1()
                                .border_color(hsla(p.border))
                                .text_size(px(T_CAPTION))
                                .text_color(hsla(if sel { p.selected_text } else { p.text_dim }))
                                .child(tag),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(T_SMALL))
                                .child(detail.clone()),
                        );
                }
            }
            row = row.child(
                div()
                    .id(("qc-suggest-fill", i))
                    .flex_none()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(R_CONTROL))
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(if sel { p.selected_text } else { p.text_dim }))
                    .hover(move |st| st.bg(hsla(fill_hover)).text_color(hsla(fill_text_color)))
                    .tooltip(crate::ui::tooltip::tooltip(
                        "Populate fields without connecting (or Shift+click)",
                        p,
                    ))
                    .child("Fill")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _e: &ClickEvent, w, cx| {
                        cx.stop_propagation();
                        this.fill_suggestion(&fill_text, w, cx);
                    })),
            );
            col = col.child(
                row.on_click(cx.listener(move |this, ev: &ClickEvent, w, cx| {
                    if ev.modifiers().shift {
                        this.fill_suggestion(&connect_text, w, cx);
                    } else {
                        this.connect_suggestion(&picked, cx);
                    }
                })),
            );
        }
        if let Some(e) = &self.error {
            col = col.child(div().text_color(hsla(p.danger)).child(e.clone()));
        }
        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h() -> Vec<String> {
        [
            "alice@web.example.com",
            "bob@db.example.com:2222",
            "web-staging",
            "root@10.0.0.5",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    #[test]
    fn empty_input_shows_the_most_recent_first_capped() {
        assert_eq!(
            suggestions(&h(), "", 2),
            vec!["alice@web.example.com", "bob@db.example.com:2222"]
        );
    }

    #[test]
    fn prefix_matches_come_before_substring_matches() {
        let s = suggestions(&h(), "web", 6);
        assert_eq!(s, vec!["web-staging", "alice@web.example.com"]);
    }

    #[test]
    fn an_exact_match_is_not_suggested_and_case_is_ignored() {
        assert!(suggestions(&h(), "WEB-STAGING", 6).is_empty());
        assert_eq!(suggestions(&h(), "ROOT", 6), vec!["root@10.0.0.5"]);
        assert!(suggestions(&h(), "zzz", 6).is_empty());
    }

    #[test]
    fn fields_from_suggestion_parses_ssh_telnet_and_serial_targets() {
        assert_eq!(
            fields_from_suggestion("deploy@app.example.com:2222"),
            Fields {
                protocol: Protocol::Ssh,
                host: "app.example.com".into(),
                port: "2222".into(),
                user: "deploy".into(),
                baud: String::new(),
            }
        );
        assert_eq!(
            fields_from_suggestion("web-staging"),
            Fields {
                protocol: Protocol::Ssh,
                host: "web-staging".into(),
                port: String::new(),
                user: String::new(),
                baud: String::new(),
            }
        );
        assert_eq!(
            fields_from_suggestion("telnet://switch.local:2323"),
            Fields {
                protocol: Protocol::Telnet,
                host: "switch.local".into(),
                port: "2323".into(),
                user: String::new(),
                baud: String::new(),
            }
        );
        assert_eq!(
            fields_from_suggestion("serial:/dev/ttyUSB0?baud=115200"),
            Fields {
                protocol: Protocol::Serial,
                host: "/dev/ttyUSB0".into(),
                port: String::new(),
                user: String::new(),
                baud: "115200".into(),
            }
        );
    }

    fn ssh_host(
        alias: &str,
        hostname: &str,
        user: Option<&str>,
        port: u16,
    ) -> nekoterm_core::ssh::HostSummary {
        nekoterm_core::ssh::HostSummary {
            alias: alias.into(),
            hostname: hostname.into(),
            user: user.map(str::to_string),
            port,
            identity_files: Vec::new(),
            proxy_jump: None,
            proxy_command: None,
            jumps: Vec::new(),
            forward_x11: false,
            forward_x11_trusted: false,
            source: std::path::PathBuf::from("config"),
            line: 1,
        }
    }

    #[test]
    fn ssh_config_suggestions_merge_dedup_and_match_alias_host_and_user() {
        let hist = vec!["alice@web-prod".to_string(), "db-staging".to_string()];
        let hosts = vec![
            ssh_host("web-prod", "10.0.0.10", Some("alice"), 22),
            ssh_host("db-staging", "10.0.0.20", Some("pg"), 5432),
            ssh_host("bastion", "gw.example.com", Some("ops"), 2222),
            ssh_host("analytics", "10.0.9.8", Some("dataeng"), 22),
        ];

        // Deduplicates web-prod and db-staging already in history.
        let all = merge_suggestions(&hist, &[], &hosts, "", 6);
        let texts: Vec<&str> = all.iter().map(Suggestion::connect_text).collect();
        assert_eq!(
            texts,
            vec!["alice@web-prod", "db-staging", "bastion", "analytics"]
        );
        assert!(matches!(
            &all[2],
            Suggestion::SshConfig { alias, detail, .. }
                if alias == "bastion" && detail == "ops@gw.example.com:2222"
        ));

        // Matches by hostname ("gw.example") and connects with the alias ("bastion").
        let by_host = merge_suggestions(&hist, &[], &hosts, "gw.example", 6);
        assert_eq!(by_host.len(), 1);
        assert_eq!(by_host[0].connect_text(), "bastion");

        // Matches by user ("dataeng") and connects with the alias ("analytics").
        let by_user = merge_suggestions(&hist, &[], &hosts, "DATAENG", 6);
        assert_eq!(by_user.len(), 1);
        assert_eq!(by_user[0].connect_text(), "analytics");
    }

    pub(super) fn bm(id: &str, title: &str, host: &str) -> nekoterm_store::model::BookmarkSummary {
        nekoterm_store::model::BookmarkSummary {
            id: id.into(),
            title: title.into(),
            group_id: None,
            kind: "ssh".into(),
            host: host.into(),
            username: "ops".into(),
            tags: vec![],
            color: None,
            env_label: None,
            profile_id: None,
            sort_order: 0,
            last_used_at: None,
            use_count: 0,
        }
    }

    // scrub 3 B1-3: a bookmark name is offered as a bookmark and never sent out as a host name.
    #[test]
    fn saved_bookmarks_are_suggested_first_by_title_or_host() {
        let books = vec![
            bm("1", "prod-db", "10.0.0.5"),
            bm("2", "staging", "db.example.com"),
        ];
        let hist = vec!["prod-cache".to_string()];
        let s = merge_suggestions(&hist, &books, &[], "prod", 6);
        assert!(
            matches!(&s[0], Suggestion::Bookmark { id, .. } if id == "1"),
            "{s:?}"
        );
        assert_eq!(s[1].connect_text(), "prod-cache");
        let by_host = merge_suggestions(&[], &books, &[], "db.example", 6);
        assert!(matches!(&by_host[0], Suggestion::Bookmark { id, .. } if id == "2"));
        // Nothing typed: the recent list stays what it was, no wall of bookmarks.
        assert!(merge_suggestions(&[], &books, &[], "", 6).is_empty());
    }

    #[test]
    fn enter_on_a_bare_name_waits_for_the_bookmarks_and_never_guesses() {
        use BookmarksState::*;
        assert_eq!(enter_gate(Loading, "prod-db", false), EnterGate::Wait);
        assert_eq!(enter_gate(Failed, "prod-db", false), EnterGate::Unreadable);
        assert_eq!(enter_gate(Ready, "prod-db", false), EnterGate::Proceed);
        // Not a bare name, or a user/port typed: a host was meant.
        assert_eq!(
            enter_gate(Loading, "ops@prod-db", false),
            EnterGate::Proceed
        );
        assert_eq!(
            enter_gate(Loading, "db.example.com", false),
            EnterGate::Proceed
        );
        assert_eq!(enter_gate(Failed, "prod-db", true), EnterGate::Proceed);
    }

    #[test]
    fn the_title_rule_is_the_suggestions_case_rule() {
        let books = vec![bm("1", "Prod\u{c9}", "h")];
        // Unicode case folds the same way in the list and in Enter.
        assert!(!merge_suggestions(&[], &books, &[], "prod\u{e9}", 6).is_empty());
        assert_eq!(
            exact_bookmark(&books, "prod\u{e9}"),
            ExactBookmark::One("1".into())
        );
    }

    #[test]
    fn a_typed_exact_bookmark_title_opens_the_bookmark() {
        let books = vec![bm("1", "prod-db", "h1"), bm("2", "Staging", "h2")];
        assert_eq!(
            exact_bookmark(&books, " PROD-db "),
            ExactBookmark::One("1".into())
        );
        assert_eq!(exact_bookmark(&books, "prod"), ExactBookmark::None);
        assert_eq!(exact_bookmark(&books, ""), ExactBookmark::None);
        let twice = vec![bm("1", "web", "h1"), bm("2", "web", "h2")];
        assert_eq!(exact_bookmark(&twice, "web"), ExactBookmark::Many);
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext, size};

    fn host(alias: &str, hostname: &str) -> nekoterm_core::ssh::HostSummary {
        nekoterm_core::ssh::HostSummary {
            alias: alias.into(),
            hostname: hostname.into(),
            user: Some("ops".into()),
            port: 22,
            identity_files: vec![],
            proxy_jump: None,
            proxy_command: None,
            jumps: vec![],
            forward_x11: false,
            forward_x11_trusted: false,
            source: std::path::PathBuf::from("config"),
            line: 1,
        }
    }

    /// An address typed in full opens the one bookmark that goes there (its saved login), its row
    /// chosen before Enter; never for a private connection, and not when several go there.
    #[gpui::test]
    fn an_address_typed_in_full_is_its_bookmark(cx: &mut TestAppContext) {
        use std::{cell::RefCell, rc::Rc};
        let (qc, vcx): (_, &mut VisualTestContext) = cx.add_window_view(QuickConnect::new);
        vcx.run_until_parked();
        let got: Rc<RefCell<Vec<String>>> = Rc::default();
        let (a, b) = (got.clone(), got.clone());
        let _subs = vcx.update(|_, cx| {
            [
                cx.subscribe(&qc, move |_, r: &AppRequest, _| {
                    if let AppRequest::Connect { bookmark_id, .. } = r {
                        a.borrow_mut().push(format!("bookmark {bookmark_id}"));
                    }
                }),
                cx.subscribe(&qc, move |_, e: &QuickEvent, _| {
                    if let QuickEvent::Connect { text, private, .. } = e {
                        b.borrow_mut().push(format!("address {text} {private}"));
                    }
                }),
            ]
        });
        let place = |id: &str, user: &str, port: u16| {
            let mut b = nekoterm_store::Bookmark::ssh("t", "web.example", user);
            if let nekoterm_store::Session::Ssh(s) = &mut b.session {
                s.port = port;
            }
            Place::of(id.into(), &b.session).expect("a place")
        };
        // What Enter does for `text` typed in a bar where bookmark "w" has the title `title`.
        let mut enter = |title: &str, text: &str, private: Option<bool>, places: &[Place]| {
            got.borrow_mut().clear();
            qc.update(vcx, |q, cx| {
                q.bookmarks = vec![super::tests::bm("w", title, "web.example")];
                q.bookmarks_state = BookmarksState::Ready;
                q.places = places.to_vec();
                q.private = false;
                // Private ticked before typing, after it, or not at all.
                if private == Some(true) {
                    q.toggle_private(cx);
                }
                q.set_text(text, cx);
                q.typed_in_host(text, cx);
                if private == Some(false) {
                    q.toggle_private(cx);
                }
                if private.is_some() {
                    assert_eq!(q.selected, None, "{text}");
                    assert!(
                        !q.shown
                            .iter()
                            .any(|s| matches!(s, Suggestion::Bookmark { .. }))
                    );
                }
                q.submit(cx);
            });
            vcx.run_until_parked();
            got.borrow().join(",")
        };
        let one = [place("w", "ops", 2222)];
        let full = "ops@web.example:2222";
        assert_eq!(enter("Web server", full, None, &one), "bookmark w");
        for private in [Some(true), Some(false)] {
            let plain = |t: &str| format!("address {t} true");
            assert_eq!(enter("Web server", full, private, &one), plain(full));
            // A title that is the host or the whole address is the address, too.
            assert_eq!(
                enter("web.example", "web.example", private, &one),
                plain("web.example")
            );
            assert_eq!(enter(full, full, private, &one), plain(full));
            // Any other name goes nowhere.
            assert_eq!(enter("web", "web", private, &one), "");
        }
        // Another user (also in another case), port, or no user: another place.
        for text in [
            "root@web.example:2222",
            "OPS@web.example:2222",
            "ops@web.example",
            "web.example:2222",
        ] {
            assert_eq!(
                enter("Web server", text, None, &one),
                format!("address {text} false")
            );
        }
        // Two bookmarks go there: no guess.
        let two = [place("w", "ops", 2222), place("x", "ops", 2222)];
        assert_eq!(
            enter("Web server", full, None, &two),
            format!("address {full} false")
        );
        // Up lets go of the row: the address alone. The row survives lists that load later, and a
        // user typed in its own field counts.
        got.borrow_mut().clear();
        qc.update(vcx, |q, cx| {
            q.places = one.to_vec();
            q.set_text(full, cx);
            assert_eq!(q.selected, Some(0));
            q.history = vec!["a@b.example".into()];
            q.refresh_suggestions(cx);
            assert_eq!(q.selected, Some(0));
            q.set_text("web.example:2222", cx);
            assert_eq!(q.selected, None);
            q.user.update(cx, |t, cx| t.set_text("ops", cx));
            q.refresh_suggestions(cx);
            assert_eq!(q.selected, Some(0));
            q.selected = None;
            q.submit(cx);
        });
        vcx.run_until_parked();
        assert_eq!(*got.borrow(), [format!("address {full} false")]);
    }

    #[gpui::test]
    fn selection_preserved_across_async_history_arrival_and_cleared_on_protocol_change(
        cx: &mut TestAppContext,
    ) {
        let (qc, vcx): (_, &mut VisualTestContext) = cx.add_window_view(QuickConnect::new);
        vcx.simulate_resize(size(gpui::px(700.0), gpui::px(300.0)));
        vcx.run_until_parked();

        // Simulate SSH hosts arriving before history, and user selecting item 0 ("bastion").
        qc.update(vcx, |q, cx| {
            q.history.clear();
            q.ssh_hosts = vec![host("bastion", "10.0.0.1"), host("db", "10.0.0.2")];
            q.refresh_suggestions(cx);
            q.selected = Some(0);
            assert_eq!(q.shown[0].connect_text(), "bastion");
            cx.notify();
        });
        vcx.run_until_parked();

        // Simulate async load_history arriving afterward: "bastion" moves from index 0 to index 1,
        // so selection must follow "bastion" rather than staying at stale index 0.
        qc.update(vcx, |q, cx| {
            q.history = vec!["alice@web.example".into()];
            q.refresh_suggestions(cx);
            assert_eq!(q.selected, Some(1));
            assert_eq!(q.shown[1].connect_text(), "bastion");
        });

        // If 6 history entries push "bastion" out of the capped list, selection clears to None.
        qc.update(vcx, |q, cx| {
            q.history = (1..=6).map(|i| format!("h{i}@example.com")).collect();
            q.refresh_suggestions(cx);
            assert_eq!(q.selected, None);
        });

        // Re-select a history item, then switch protocol: selection must clear to None.
        qc.update(vcx, |q, cx| {
            q.selected = Some(0);
            q.set_protocol(Protocol::Telnet, cx);
            assert_eq!(q.selected, None);
        });
    }
}
