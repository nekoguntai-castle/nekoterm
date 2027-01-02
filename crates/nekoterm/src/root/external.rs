//! What the window does with requests that arrive from outside: a link (`ssh://`, `sftp://`,
//! `telnet://`, `rdp://`, `vnc://`), `--bookmark`, `--connect` and `--dir`, whether from this
//! process's own command line or handed over by a later launch.
//!
//! * A **link never connects by itself.** It asks first, showing the exact destination in ASCII,
//!   with Cancel as the default; yes goes through the ordinary quick-connect path (host-key
//!   prompt, password prompt), and a saved bookmark that matches host, port and user exactly is
//!   offered as a second choice that goes through the ordinary bookmark path (unlock, binding
//!   checks).
//! * `--bookmark`, `--connect` and `--dir` are the user's own act at a terminal (or Explorer): no
//!   extra question, but every ordinary prompt still applies.
//! * Requests wait in a bounded queue and are handled in order, one question at a time. They are
//!   held until the store is open (start-up) and are never dropped without a toast.
//!
//! Every text is parsed here with the strict parsers of `deep_link`, whoever sent it.
//!
//! **What the question shows is the value that is dialled.** The checked, typed [`Target`]
//! (scheme, host, the port only if the link gave one, user) goes from the parser to the connect
//! call without ever being turned back into text and parsed again. It is resolved ONCE, with
//! exactly the function the ordinary connect path uses (`SshStart::from_args_in`, which applies
//! ssh_config), and the text of the question is built from that resolved value, which is also
//! the value the Connect button hands to `open_ssh`. An SSH target only ever goes to SSH; only a
//! telnet target goes to the stream path. No text is sniffed for what it "looks like".

use super::*;
use crate::binding_trust::DetailLine;
use crate::deep_link::{self, NameLookup, Open, Scheme, Target};
use crate::session_restore::{DIR_PROBE_WAIT, bounded_dir_check};
use crate::ssh_view::SshArgs;
use std::collections::VecDeque;

/// The longest destination (`user@host:port`) the question shows in full. A longer one (only
/// possible through an ssh_config `HostName`) is refused instead of being cut: the destination
/// the user must read is never abbreviated.
pub const MAX_SHOWN: usize = 340;

/// How many requests may wait behind the one being asked about.
pub const MAX_WAITING: usize = 8;

/// Maximum number of `on_open_urls` batches buffered before the window drains them.
pub const MAX_OPEN_URL_BATCHES: usize = 16;

/// Result of trying to queue an OS open-URL batch into the bounded channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenUrlSendError {
    /// Channel buffer was full; contains how many URLs in the batch were dropped.
    Full(usize),
    /// Receiver was already dropped (window closed / shutting down).
    Disconnected,
}

/// Send an OS open-URL batch over the bounded channel, accumulating any overflow URL count into `dropped`.
pub fn enqueue_open_url_batch(
    tx: &mut futures::channel::mpsc::Sender<OpenUrlBatch>,
    dropped: &std::sync::atomic::AtomicUsize,
    urls: Vec<String>,
) -> Result<(), OpenUrlSendError> {
    if urls.is_empty() {
        return Ok(());
    }
    let total = urls.len();
    let batch = OpenUrlBatch::from_raw(urls);
    match tx.try_send(batch) {
        Ok(()) => Ok(()),
        Err(err) if err.is_full() => {
            dropped.fetch_add(total, std::sync::atomic::Ordering::AcqRel);
            Err(OpenUrlSendError::Full(total))
        }
        Err(err) => {
            debug_assert!(err.is_disconnected());
            Err(OpenUrlSendError::Disconnected)
        }
    }
}

/// A bounded batch of URLs received from the OS open-URL event (`Application::on_open_urls`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenUrlBatch {
    pub urls: Vec<String>,
    /// Number of trailing URLs dropped at reception when one OS batch exceeded [`MAX_WAITING`].
    pub dropped: usize,
}

impl OpenUrlBatch {
    /// Bound an incoming OS URL list at [`MAX_WAITING`] entries so bursts cannot allocate
    /// unbounded memory before `Root` handles them.
    pub fn from_raw(mut urls: Vec<String>) -> Self {
        let dropped = urls.len().saturating_sub(MAX_WAITING);
        urls.truncate(MAX_WAITING);
        Self { urls, dropped }
    }
}

/// Pure routing result for an [`OpenUrlBatch`]: separates valid `ssh://`/`telnet://` links from
/// refused/malformed/overlong URLs without echoing untrusted input or auto-connecting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenUrlPlan {
    pub accepted: Vec<Open>,
    pub refused: Vec<String>,
    pub dropped_burst: usize,
}

/// Validate and bound a batch of OS open-URL strings using `deep_link::parse_url`.
pub fn plan_open_urls(batch: OpenUrlBatch) -> OpenUrlPlan {
    let mut plan = OpenUrlPlan {
        accepted: Vec::new(),
        refused: Vec::new(),
        dropped_burst: batch.dropped,
    };
    for raw in batch.urls {
        let open = Open::Url(raw);
        if !open.within_bounds() {
            if plan.refused.len() < MAX_WAITING {
                plan.refused
                    .push("A request to open a connection was too long and was dropped.".into());
            }
            continue;
        }
        let Open::Url(ref text) = open else {
            continue;
        };
        match deep_link::parse_url(text) {
            Ok(_) => {
                if plan.accepted.len() < MAX_WAITING {
                    plan.accepted.push(open);
                } else {
                    plan.dropped_burst += 1;
                }
            }
            Err(e) => {
                if plan.refused.len() < MAX_WAITING {
                    plan.refused.push(format!("A link was refused: {e}."));
                }
            }
        }
    }
    plan
}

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

    pub fn is_idle(&self) -> bool {
        self.waiting.is_empty() && !self.asking
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.waiting.len()
    }
}

/// Pure result of checking a `--dir` request at open time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DirTarget {
    Open(std::path::PathBuf),
    Invalid(&'static str),
    NotFound(String),
    /// The folder is on a path that did not answer in time (a share that is gone or slow).
    DidNotAnswer(String),
}

/// Re-check a `--dir` path from CLI or hand-over and verify it points to an existing directory.
pub(crate) fn resolve_dir_target(raw: &str) -> DirTarget {
    resolve_dir_target_with(raw, DIR_PROBE_WAIT, |p| p.is_dir())
}

/// [`resolve_dir_target`] with the directory probe and the time it is given supplied.
pub(crate) fn resolve_dir_target_with(
    raw: &str,
    wait: std::time::Duration,
    probe: impl FnOnce(std::path::PathBuf) -> bool + Send + 'static,
) -> DirTarget {
    let dir = match deep_link::check_dir_path(raw) {
        Ok(d) => d,
        Err(e) => return DirTarget::Invalid(e),
    };
    let path = std::path::PathBuf::from(&dir);
    let check = bounded_dir_check(&path, wait, probe);
    if check.keep() {
        return DirTarget::Open(path);
    }
    let shown = crate::ui::display::display_text(&dir, 200);
    let shown = if shown.is_empty() {
        "that folder".into()
    } else {
        shown
    };
    match check {
        nekoterm_core::DirCheck::Hung | nekoterm_core::DirCheck::Unknown => {
            DirTarget::DidNotAnswer(shown)
        }
        _ => DirTarget::NotFound(shown),
    }
}

/// Where a request really connects: the resolved value, not what the link said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dialled {
    /// SSH only: the user ssh_config and the link settle on.
    pub user: Option<String>,
    pub host: String,
    pub port: u16,
}

impl Dialled {
    /// `[user@]host:port`, an IPv6 host in brackets.
    pub fn text(&self) -> String {
        let user = self
            .user
            .as_ref()
            .map(|u| format!("{u}@"))
            .unwrap_or_default();
        if self.host.contains(':') {
            format!("{user}[{}]:{}", self.host, self.port)
        } else {
            format!("{user}{}:{}", self.host, self.port)
        }
    }
}

/// A checked target, resolved once. What is shown ([`Resolved::dialled`]) and what is connected
/// (the contents) are the same value.
#[derive(Clone)]
pub enum Resolved {
    Ssh(Box<crate::ssh_view::SshStart>),
    Sftp(Box<crate::ssh_view::SshStart>),
    Telnet {
        host: String,
        port: u16,
    },
    Rdp {
        user: Option<String>,
        host: String,
        port: u16,
    },
    Vnc {
        host: String,
        port: u16,
    },
}

impl Resolved {
    pub fn dialled(&self) -> Dialled {
        match self {
            Resolved::Ssh(s) | Resolved::Sftp(s) => Dialled {
                user: Some(s.opts.target.user.clone()),
                host: s.opts.target.host.clone(),
                port: s.opts.target.port,
            },
            Resolved::Telnet { host, port } | Resolved::Vnc { host, port } => Dialled {
                user: None,
                host: host.clone(),
                port: *port,
            },
            Resolved::Rdp { user, host, port } => Dialled {
                user: user.clone(),
                host: host.clone(),
                port: *port,
            },
        }
    }
}

/// The arguments the ordinary SSH connect path takes for a checked target. The port is passed
/// only when the link gave one: an explicit port (even 22) overrides ssh_config's `Port`, an
/// absent one does not, exactly as for a typed `ssh host` and `ssh host -p 22`.
pub fn ssh_args(t: &Target) -> SshArgs {
    SshArgs {
        target: t.host_for_display(),
        port: t.port,
        user: t.user.clone(),
        identity_files: Vec::new(),
        transport: Default::default(),
    }
}

/// Resolve a checked target once: SSH through ssh_config (`load` supplies it), others as they are.
#[cfg_attr(not(test), allow(dead_code))]
pub fn resolve_target(
    t: &Target,
    load: impl FnOnce() -> Result<std::sync::Arc<nekoterm_core::ssh::SshConfig>, String>,
) -> Result<Resolved, String> {
    resolve_target_with(t, None, load)
}

/// [`resolve_target`] applying global UI SSH defaults from `settings` when `ssh_config` does not override them.
pub fn resolve_target_with(
    t: &Target,
    settings: Option<&nekoterm_store::settings::AppSettings>,
    load: impl FnOnce() -> Result<std::sync::Arc<nekoterm_core::ssh::SshConfig>, String>,
) -> Result<Resolved, String> {
    let r = match t.scheme {
        Scheme::Ssh => Resolved::Ssh(Box::new(crate::ssh_view::SshStart::from_args_in_with(
            &ssh_args(t),
            settings,
            load,
        )?)),
        Scheme::Sftp => {
            let mut start =
                crate::ssh_view::SshStart::from_args_in_with(&ssh_args(t), settings, load)?;
            start.files = true;
            start.post_login = None;
            start.x11 = crate::x11::Plan::QUICK;
            start.agent_forwarding = crate::agent_fwd::Plan::QUICK;
            Resolved::Sftp(Box::new(start))
        }
        Scheme::Telnet => Resolved::Telnet {
            host: t.host.clone(),
            port: t.port_or_default(),
        },
        Scheme::Rdp => Resolved::Rdp {
            user: t.user.clone(),
            host: t.host.clone(),
            port: t.port_or_default(),
        },
        Scheme::Vnc => Resolved::Vnc {
            host: t.host.clone(),
            port: t.port_or_default(),
        },
    };
    if r.dialled().text().len() > MAX_SHOWN {
        return Err("the destination is too long to show in full".into());
    }
    Ok(r)
}

/// The question's text and its extra lines. The first sentence names what is dialled; when the
/// name in the link is sent elsewhere by ssh_config, a line of its own says so (it is not part
/// of the sentence, so the 500-character limit of the message cannot cut it).
pub fn question(t: &Target, d: &Dialled) -> (String, Vec<DetailLine>) {
    let mut m = match t.scheme {
        Scheme::Sftp => format!(
            "Open SFTP files on {}? This link came from outside NekoTerm.",
            d.text()
        ),
        _ => format!(
            "Open a connection to {}? This link came from outside NekoTerm.",
            d.text()
        ),
    };
    match t.scheme {
        Scheme::Telnet => m.push_str(" Telnet is not encrypted."),
        Scheme::Vnc => m.push_str(" Standard VNC sessions are not encrypted."),
        Scheme::Rdp => m.push_str(" Remote Desktop (RDP)."),
        Scheme::Ssh | Scheme::Sftp => {}
    }
    let mut lines = Vec::new();
    if d.host != t.host || d.port != t.port_or_default() {
        lines.push(DetailLine {
            label: "Your ssh_config sends the name in the link elsewhere".into(),
            text: format!("{} is dialled as {}", t.display(), d.text()),
            danger: false,
        });
    }
    (m, lines)
}

/// Extra warning lines for `ssh_config` actions that a link confirmation must disclose
/// (`ProxyCommand` executes a local program; `ProxyJump` and port forwards change routing).
pub fn ssh_config_details(resolved: &Resolved) -> Vec<DetailLine> {
    let (Resolved::Ssh(start) | Resolved::Sftp(start)) = resolved else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    if let Some(nekoterm_core::ssh::Proxy::Command { command, .. }) = &start.opts.proxy {
        lines.push(DetailLine {
            label: "Your ssh_config runs a ProxyCommand on this machine".into(),
            text: crate::ui::display::display_text(command, 240),
            danger: true,
        });
    }
    if !start.opts.jumps.is_empty() {
        let hops: Vec<String> = start
            .opts
            .jumps
            .iter()
            .map(|j| format!("{}@{}:{}", j.user, j.host, j.port))
            .collect();
        lines.push(DetailLine {
            label: "Your ssh_config connects through jump host(s)".into(),
            text: crate::ui::display::display_text(&hops.join(" -> "), 240),
            danger: false,
        });
    }
    if !start.opts.forwards.is_empty() {
        let fwds: Vec<String> = start
            .opts
            .forwards
            .iter()
            .map(crate::connect::mapping::describe_spec)
            .collect();
        lines.push(DetailLine {
            label: "Your ssh_config opens port forward(s)".into(),
            text: crate::ui::display::display_text(&fwds.join("; "), 240),
            danger: false,
        });
    }
    lines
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
        if !matches!(o, Open::Dir(_)) {
            self.only_dir_initial = false;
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
        if matches!(self.phase, Phase::Failed(_)) {
            self.toast(
                ToastLevel::Warning,
                "This request waits for NekoTerm's data, which could not be opened; it is held until the store is open. See the message on screen.".into(),
                cx,
            );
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
                Open::Dir(path) => self.open_dir(path, window, cx),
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
        let settings = app::settings(cx);
        app::bg_in(
            window,
            cx,
            move || {
                let bookmarks = svc.store().list_bookmarks().unwrap_or_default();
                let resolved = resolve_target_with(&t, Some(&settings), || {
                    nekoterm_core::ssh::SshConfig::load_default_cached().map_err(|e| e.to_string())
                });
                (deep_link::matching_bookmark(&bookmarks, &t), resolved)
            },
            move |root: &mut Root, (bookmark, resolved), window, cx| match resolved {
                Ok(resolved) => root.ask_about_link(target, resolved, bookmark, window, cx),
                Err(e) => {
                    root.toast(ToastLevel::Warning, format!("A link was refused: {e}."), cx);
                    root.external.finish();
                    root.pump_external(window, cx);
                }
            },
        );
    }

    fn ask_about_link(
        &mut self,
        target: Target,
        resolved: Resolved,
        bookmark: Option<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let is_sftp = matches!(resolved, Resolved::Sftp(_));
        let alt = bookmark.map(|(id, title)| {
            let this = cx.entity();
            app::ConfirmAlt {
                label: format!(
                    "Use bookmark \"{}\"",
                    crate::ui::display::title_text(&title, "this bookmark")
                ),
                then: Rc::new(move |window, cx| {
                    let id = id.clone();
                    let bookmark_dest = if is_sftp {
                        Dest::Files(Placement::NewTab)
                    } else {
                        Dest::NewTab
                    };
                    this.update(cx, |r, cx| {
                        r.connect_bookmark(id, bookmark_dest, window, cx)
                    })
                }),
            }
        });
        let (message, mut details) = question(&target, &resolved.dialled());
        details.extend(ssh_config_details(&resolved));
        let shown = target.clone();
        let spec = app::ConfirmSpec {
            title: "Open a link?".into(),
            message,
            confirm_label: if is_sftp { "Open files" } else { "Connect" }.into(),
            cancel_label: None,
            // Danger: focus starts on Cancel, Enter alone never confirms, and keys typed in the
            // first moments are ignored (the window may have been busy with something else).
            danger: true,
            starts_on_confirm: false,
            unattended: true,
            // Raised by external input: Connect and the bookmark choice also wait for a quiet
            // period without key presses, so typing under the dialog cannot reach them.
            quiet_period: true,
            alt,
            details,
            require_phrase: None,
            then: Rc::new(move |window, cx| {
                let (t, r) = (shown.clone(), resolved.clone());
                this.update(cx, |r_, cx| r_.open_resolved(&t, r, window, cx))
            }),
        };
        // From a view window the open is deferred and has no result yet: the whole question moves
        // to this root's window (a `None` below would read as a refusal and end the request).
        if self.foreign(window) {
            self.in_own_window(true, cx, move |r, window, cx| {
                if r.open_dialog_with_role(DialogKind::Confirm(spec), ModalRole::Link, window, cx)
                    .is_none()
                {
                    r.link_modal_closed(window, cx);
                }
            });
            return;
        }
        if self
            .open_dialog_with_role(DialogKind::Confirm(spec), ModalRole::Link, window, cx)
            .is_none()
        {
            self.link_modal_closed(window, cx);
        }
    }

    /// The dialog about a link closed (any way): the next request may be handled.
    pub(super) fn link_modal_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.external.finish();
        // After the answer's own action (deferred by the dialog) has run.
        let this = cx.entity();
        window.defer(cx, move |window, cx| {
            this.update(cx, |r, cx| r.pump_external(window, cx))
        });
    }

    /// `--connect user@host[:port]`: the user's own command; SSH only, through the ordinary
    /// quick-connect path (ssh_config, host-key and password prompts). Re-checked with the strict
    /// parser first; the checked target is resolved once and that value is dialled.
    fn open_connect(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let target = match deep_link::parse_connect(&text) {
            Ok(t) => t,
            Err(e) => {
                self.toast(
                    ToastLevel::Warning,
                    format!("A connection request was refused: {e}."),
                    cx,
                );
                return;
            }
        };
        let t = target.clone();
        let settings = app::settings(cx);
        app::bg_in(
            window,
            cx,
            move || {
                resolve_target_with(&t, Some(&settings), || {
                    nekoterm_core::ssh::SshConfig::load_default_cached().map_err(|e| e.to_string())
                })
            },
            move |root: &mut Root, resolved, window, cx| match resolved {
                Ok(r) => root.open_resolved(&target, r, window, cx),
                Err(e) => root.toast(ToastLevel::Warning, e, cx),
            },
        );
    }

    /// Connect to a target that was resolved once: SSH goes to SSH, telnet to the stream path.
    fn open_resolved(
        &mut self,
        t: &Target,
        r: Resolved,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // `quick_form` does not parse `sftp://` entries; skip recording SFTP deep links in
        // quick-connect history rather than leaving broken Recent entries.
        if !matches!(r, Resolved::Sftp(_)) {
            let history = t.quick_text();
            app::with_store(
                cx,
                move |s| {
                    let _ = s.store().record_quick_connect(&history);
                },
                // The Recent connections list shows it now across all open windows.
                |root: &mut Root, _, cx| {
                    root.sidebar.update(cx, |s, cx| s.reload(cx));
                    crate::window_hub::broadcast_recent_changed(Some(root.window_id_hint(cx)), cx);
                },
            );
        }
        match r {
            Resolved::Ssh(start) => self.open_ssh(
                *start,
                SavedSecrets::default(),
                Layers::default(),
                None,
                window,
                cx,
            ),
            Resolved::Sftp(start) => {
                let _ = self.open_ssh_at(
                    *start,
                    SavedSecrets::default(),
                    Layers::default(),
                    None,
                    Placement::NewTab,
                    window,
                    cx,
                );
            }
            Resolved::Telnet { host, port } => {
                match crate::streams::quick::telnet_plan(host, port) {
                    Ok(plan) => self.open_stream(plan, window, cx),
                    Err(e) => self.toast(ToastLevel::Warning, e, cx),
                }
            }
            Resolved::Rdp { user, host, port } => {
                let s = nekoterm_store::model::RdpSession {
                    host: host.clone(),
                    port,
                    username: user.unwrap_or_default(),
                    ..Default::default()
                };
                let plan =
                    crate::remote_desktop_view::RemoteDesktopPlan::from_rdp(host, None, &s, None);
                self.open_remote_desktop(plan, window, cx);
            }
            Resolved::Vnc { host, port } => {
                let s = nekoterm_store::model::VncSession {
                    host: host.clone(),
                    port,
                    ..Default::default()
                };
                let plan =
                    crate::remote_desktop_view::RemoteDesktopPlan::from_vnc(host, None, &s, None);
                self.open_remote_desktop(plan, window, cx);
            }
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

    /// `--dir <path>`: open a local shell in the given folder (no confirmation dialog).
    fn open_dir(&mut self, raw: String, window: &mut Window, cx: &mut Context<Self>) {
        match resolve_dir_target(&raw) {
            DirTarget::Open(path) => {
                self.new_local_with(
                    None,
                    None,
                    Layers::default(),
                    None,
                    None,
                    Some(path),
                    window,
                    cx,
                );
                self.sync_focus(window, cx);
            }
            DirTarget::Invalid(e) => {
                self.toast(
                    ToastLevel::Warning,
                    format!("A folder request was refused: {e}."),
                    cx,
                );
            }
            DirTarget::DidNotAnswer(shown) => {
                self.toast(
                    ToastLevel::Warning,
                    format!("Folder \"{shown}\" did not answer in time."),
                    cx,
                );
            }
            DirTarget::NotFound(shown) => {
                self.toast(
                    ToastLevel::Warning,
                    format!("Folder not found: \"{shown}\"."),
                    cx,
                );
            }
        }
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

    /// URLs delivered by the OS (`Application::on_open_urls`, e.g. macOS Apple Events): route
    /// them through `deep_link::parse_url` and the same bounded `ExternalQueue` + confirmation
    /// dialog as CLI and single-instance hand-overs.
    pub fn on_open_urls(
        &mut self,
        mut batch: OpenUrlBatch,
        channel_dropped: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        batch.dropped = batch.dropped.saturating_add(channel_dropped);
        if batch.urls.is_empty() && batch.dropped == 0 {
            return;
        }
        cx.activate(true);
        window.activate_window();
        let plan = plan_open_urls(batch);
        for msg in plan.refused {
            self.toast(ToastLevel::Warning, msg, cx);
        }
        let mut queue_dropped = plan.dropped_burst;
        let mut queued = 0usize;
        for open in plan.accepted {
            if self.external.push(open) {
                queued += 1;
            } else {
                queue_dropped += 1;
            }
        }
        if queued > 0 {
            self.only_dir_initial = false;
        }
        if queue_dropped > 0 {
            self.toast(
                ToastLevel::Warning,
                format!(
                    "Too many requests are waiting ({MAX_WAITING}); {queue_dropped} link(s) were dropped. Answer the question on screen and send it again."
                ),
                cx,
            );
        }
        if queued > 0 && !self.services_ready() && matches!(self.phase, Phase::Failed(_)) {
            self.toast(
                ToastLevel::Warning,
                "This request waits for NekoTerm's data, which could not be opened; it is held until the store is open. See the message on screen.".into(),
                cx,
            );
        }
        self.pump_external(window, cx);
        self.sync_focus(window, cx);
        cx.notify();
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
        assert!(q.push(Open::Dir("/tmp/a".into())));
        assert!(q.push(Open::Dir("/tmp/b".into())));
        for i in 0..3 {
            assert_eq!(q.next(true), Some(Open::Bookmark(format!("b{i}"))));
        }
        assert_eq!(q.next(true), Some(Open::Dir("/tmp/a".into())));
        assert_eq!(q.next(true), Some(Open::Dir("/tmp/b".into())));
        assert_eq!(q.next(true), None);
    }

    #[test]
    fn a_dir_request_on_a_dead_mount_does_not_freeze_the_caller() {
        #[cfg(windows)]
        if crate::session_restore::q_drive_is_fixed() {
            eprintln!("skipped: Q: is a fixed drive here");
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        // A fixed Windows drive gets a longer wait than a share, so on Windows the stand-in for a
        // dead mount is a drive that is not a fixed one.
        let raw = if cfg!(windows) {
            r"Q:\nekoterm-dead-mount\x".to_string()
        } else {
            tmp.path().to_string_lossy().to_string()
        };
        let t = std::time::Instant::now();
        let got = resolve_dir_target_with(&raw, std::time::Duration::from_millis(100), |_| {
            std::thread::sleep(std::time::Duration::from_secs(2));
            true
        });
        assert!(matches!(got, DirTarget::DidNotAnswer(_)), "{got:?}");
        assert!(
            t.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn resolve_dir_target_checks_existence_and_sanitizes_warnings() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let raw_dir = tmp.path().to_string_lossy().to_string();
        assert_eq!(
            resolve_dir_target(&raw_dir),
            DirTarget::Open(tmp.path().to_path_buf())
        );

        let with_dot = format!("{raw_dir}{sep}.", sep = std::path::MAIN_SEPARATOR);
        assert_eq!(
            resolve_dir_target(&with_dot),
            DirTarget::Open(tmp.path().to_path_buf())
        );

        let file = tmp.path().join("plain-file");
        std::fs::write(&file, b"hi").expect("file");
        assert!(matches!(
            resolve_dir_target(&file.to_string_lossy()),
            DirTarget::NotFound(_)
        ));

        let missing = tmp.path().join("does-not-exist-\u{202E}evil");
        match resolve_dir_target(&missing.to_string_lossy()) {
            DirTarget::NotFound(shown) => {
                assert!(!shown.contains('\u{202E}'), "{shown:?}");
                assert!(shown.contains("does-not-exist-"), "{shown:?}");
            }
            other => panic!("expected NotFound, got {other:?}"),
        }

        assert!(matches!(
            resolve_dir_target("bad\0dir"),
            DirTarget::Invalid(_)
        ));
        assert!(matches!(resolve_dir_target("   "), DirTarget::Invalid(_)));
        assert_eq!(
            resolve_dir_target("\u{202E}\u{200B}"),
            DirTarget::NotFound("that folder".into())
        );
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

    use nekoterm_core::ssh::SshConfig;
    use std::sync::Arc;

    fn config(text: &str) -> Arc<SshConfig> {
        Arc::new(SshConfig::parse(
            text,
            std::path::Path::new("config"),
            std::path::Path::new("."),
        ))
    }

    const PROD: &str = "Host prod\n  HostName 10.0.0.5\n  Port 2200\n  User deploy\n";

    fn resolved(link: &str, cfg: &str) -> (Target, Resolved) {
        let t = deep_link::parse_url(link).expect("link");
        let cfg = config(cfg);
        let r = resolve_target(&t, || Ok(cfg)).expect("resolve");
        (t, r)
    }

    #[test]
    fn what_the_question_shows_is_what_is_dialled_with_an_ssh_config_redirect() {
        // The link names no port: ssh_config's Port applies, and that is what is shown and dialled.
        let (t, r) = resolved("ssh://prod", PROD);
        let d = r.dialled();
        assert_eq!(d.text(), "deploy@10.0.0.5:2200");
        let Resolved::Ssh(start) = &r else {
            panic!("ssh")
        };
        let o = &start.opts.target;
        assert_eq!(
            (o.host.as_str(), o.port, o.user.as_str()),
            ("10.0.0.5", 2200, "deploy")
        );
        let (m, lines) = question(&t, &d);
        assert!(m.contains("deploy@10.0.0.5:2200"), "{m}");
        assert_eq!(lines.len(), 1, "the redirect is on a line of its own");
        assert!(
            lines[0]
                .text
                .contains("prod:22 is dialled as deploy@10.0.0.5:2200")
        );

        // An explicit :22 overrides the config's Port, and the question says 22.
        let (t, r) = resolved("ssh://prod:22", PROD);
        let d = r.dialled();
        assert_eq!(d.text(), "deploy@10.0.0.5:22");
        let Resolved::Ssh(start) = &r else {
            panic!("ssh")
        };
        assert_eq!(start.opts.target.port, 22);
        assert!(question(&t, &d).0.contains("deploy@10.0.0.5:22?"));

        // An explicit user wins over the config's User.
        let (_, r) = resolved("ssh://alice@prod", PROD);
        assert_eq!(r.dialled().text(), "alice@10.0.0.5:2200");

        // No redirect, no extra line.
        let (t, r) = resolved("ssh://alice@other.example:2222", PROD);
        let d = r.dialled();
        assert_eq!(d.text(), "alice@other.example:2222");
        assert!(question(&t, &d).1.is_empty());
    }

    #[test]
    fn an_ssh_target_only_ever_goes_to_ssh() {
        let cfg = || Ok(config(""));
        for (link, host, port) in [
            ("ssh://serial", "serial", 22),
            ("ssh://SERIAL:9600", "serial", 9600),
            ("ssh://telnet", "telnet", 22),
            ("ssh://u@serial:22", "serial", 22),
        ] {
            let t = deep_link::parse_url(link).expect("link");
            let r = resolve_target(&t, cfg).expect("resolve");
            assert!(
                matches!(r, Resolved::Ssh(_)),
                "{link} must be an SSH target"
            );
            let d = r.dialled();
            assert_eq!((d.host.as_str(), d.port), (host, port), "{link}");
        }
        // `--connect serial:9600` is host "serial", port 9600, over SSH.
        let t = deep_link::parse_connect("serial:9600").expect("connect");
        let r = resolve_target(&t, cfg).expect("resolve");
        assert!(matches!(r, Resolved::Ssh(_)));
        assert_eq!(
            (r.dialled().host.as_str(), r.dialled().port),
            ("serial", 9600)
        );
        // Only a telnet target is a telnet connection.
        let t = deep_link::parse_url("telnet://router.lan:2323").expect("link");
        let r = resolve_target(&t, cfg).expect("resolve");
        assert!(
            matches!(&r, Resolved::Telnet { host, port } if host == "router.lan" && *port == 2323)
        );
    }

    #[test]
    fn the_question_shows_the_exact_destination_and_where_it_came_from() {
        let (t, r) = resolved("ssh://alice@Host.Example:2222", "");
        let (m, lines) = question(&t, &r.dialled());
        assert_eq!(
            m,
            "Open a connection to alice@host.example:2222? This link came from outside NekoTerm."
        );
        assert!(lines.is_empty());
        let (t, r) = resolved("telnet://[::1]", "");
        let (m, _) = question(&t, &r.dialled());
        assert!(m.contains("[::1]:23? This link came from outside NekoTerm."));
        assert!(m.contains("not encrypted"));
    }

    #[test]
    fn sftp_link_resolves_files_mode_clears_shell_features_and_discloses_ssh_config() {
        let cfg = "\
Host cmdvault\n\
  HostName 10.0.0.9\n\
  Port 2222\n\
  User files\n\
  ProxyCommand nc -X 5 -x 127.0.0.1:1080 %h %p\n\
\n\
Host jumpvault\n\
  HostName 10.0.0.10\n\
  Port 2223\n\
  User sync\n\
  ProxyJump jump@bastion.example:2200\n\
  LocalForward 8080 127.0.0.1:80\n";
        let (t, r) = resolved("sftp://cmdvault", cfg);
        let d = r.dialled();
        assert_eq!(d.text(), "files@10.0.0.9:2222");
        let Resolved::Sftp(start) = &r else {
            panic!("expected Resolved::Sftp");
        };
        assert!(start.files, "sftp:// must open in SFTP files mode");
        assert!(start.post_login.is_none());
        assert_eq!(start.x11, crate::x11::Plan::QUICK);
        assert_eq!(start.agent_forwarding, crate::agent_fwd::Plan::QUICK);

        let (m, lines) = question(&t, &d);
        assert!(
            m.starts_with("Open SFTP files on files@10.0.0.9:2222?"),
            "{m}"
        );
        assert_eq!(lines.len(), 1, "ssh_config redirect must be disclosed");

        let cmd_details = ssh_config_details(&r);
        assert!(
            cmd_details
                .iter()
                .any(|l| l.danger && l.label.contains("ProxyCommand")),
            "ProxyCommand must be disclosed for sftp:// links: {cmd_details:?}"
        );

        let (_, r_jump) = resolved("sftp://jumpvault", cfg);
        let jump_details = ssh_config_details(&r_jump);
        assert!(
            jump_details.iter().any(|l| l.label.contains("jump host")),
            "ProxyJump must be disclosed for sftp:// links: {jump_details:?}"
        );
        assert!(
            jump_details
                .iter()
                .any(|l| l.label.contains("port forward")),
            "forwards must be disclosed for sftp:// links: {jump_details:?}"
        );
    }

    #[test]
    fn the_longest_accepted_link_is_shown_in_full_and_a_longer_destination_is_refused() {
        let host = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "b".repeat(61));
        assert_eq!(host.len(), 253);
        let user = "u".repeat(64);
        let t = deep_link::parse_url(&format!("ssh://{user}@{host}:65535")).expect("link");
        let r = resolve_target(&t, || Ok(config(""))).expect("resolve");
        let (m, _) = question(&t, &r.dialled());
        assert!(m.len() < 500, "{} characters", m.len());
        assert!(
            m.contains(&format!("{user}@{host}:65535?")),
            "shown in full"
        );
        // A HostName from ssh_config that would not fit is refused, not cut.
        let t = deep_link::parse_url("ssh://prod").expect("link");
        let cfg = config(&format!(
            "Host prod\n  HostName {}\n",
            "h".repeat(60) + &".example".repeat(40)
        ));
        assert!(resolve_target(&t, || Ok(cfg)).is_err());
    }

    #[test]
    fn a_multi_argument_break_out_stays_an_error() {
        for text in [
            "ssh://x\" --bookmark \"prod",
            "ssh://x --bookmark prod",
            "ssh://x\"--bookmark\"prod",
        ] {
            assert!(deep_link::parse_url(text).is_err(), "{text}");
            assert!(deep_link::parse_connect(text).is_err(), "{text}");
        }
    }

    #[test]
    fn open_url_batch_accepts_valid_links_refuses_bad_ones_and_bounds_bursts() {
        let huge = format!("ssh://{}", "a".repeat(crate::deep_link::MAX_LINK_LEN + 20));
        let batch = OpenUrlBatch::from_raw(vec![
            "ssh://alice@host.example:2222".into(),
            "sftp://evil.example/file".into(),
            "telnet://router.lan".into(),
            "ssh://user:secret@host.example".into(),
            huge,
        ]);
        assert_eq!(batch.dropped, 0);
        let plan = plan_open_urls(batch);
        assert_eq!(
            plan.accepted,
            vec![
                Open::Url("ssh://alice@host.example:2222".into()),
                Open::Url("telnet://router.lan".into()),
            ]
        );
        assert_eq!(plan.refused.len(), 3, "{:?}", plan.refused);
        assert!(
            plan.refused
                .iter()
                .all(|m| !m.contains("secret") && !m.contains("evil.example")),
            "refusal messages must never repeat untrusted input: {:?}",
            plan.refused
        );
        assert_eq!(plan.dropped_burst, 0);

        // Bursts larger than MAX_WAITING are capped at reception and recorded.
        let flood: Vec<String> = (0..(MAX_WAITING + 5))
            .map(|i| format!("ssh://host{i}.example"))
            .collect();
        let batch = OpenUrlBatch::from_raw(flood);
        assert_eq!(batch.urls.len(), MAX_WAITING);
        assert_eq!(batch.dropped, 5);
        let plan = plan_open_urls(batch);
        assert_eq!(plan.accepted.len(), MAX_WAITING);
        assert_eq!(plan.dropped_burst, 5);
    }

    #[test]
    fn open_url_batch_queues_on_cold_launch_before_store_ready_and_runs_when_live() {
        let batch = OpenUrlBatch::from_raw(vec![
            "ssh://cold1.example".into(),
            "telnet://cold2.example".into(),
        ]);
        let plan = plan_open_urls(batch);
        let mut q = ExternalQueue::default();
        for o in plan.accepted {
            assert!(q.push(o));
        }
        // Cold launch before store is ready: nothing pops, nothing is lost.
        assert_eq!(q.next(false), None);
        assert_eq!(q.len(), 2);

        // Store becomes ready (or Root is already live): pops one link confirmation at a time.
        assert_eq!(q.next(true), Some(url("ssh://cold1.example")));
        assert_eq!(q.next(true), None, "second waits behind active link dialog");
        q.finish();
        assert_eq!(q.next(true), Some(url("telnet://cold2.example")));
        q.finish();
        assert_eq!(q.next(true), None);
    }

    #[test]
    fn open_url_channel_overflow_tracks_dropped_urls_and_distinguishes_disconnected() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (mut tx, mut rx) =
            futures::channel::mpsc::channel::<OpenUrlBatch>(MAX_OPEN_URL_BATCHES);
        let dropped = AtomicUsize::new(0);

        // `futures::channel::mpsc::channel(N)` buffers `N + num_senders` items (`16 + 1 = 17`).
        let capacity = MAX_OPEN_URL_BATCHES + 1;
        for i in 0..capacity {
            assert_eq!(
                enqueue_open_url_batch(&mut tx, &dropped, vec![format!("ssh://h{i}.example")]),
                Ok(())
            );
        }
        assert_eq!(dropped.load(Ordering::Acquire), 0);

        // Overflowing batches increment `dropped` with all URLs in each dropped batch and return `Full`.
        assert_eq!(
            enqueue_open_url_batch(
                &mut tx,
                &dropped,
                vec!["ssh://over1.example".into(), "ssh://over2.example".into()],
            ),
            Err(OpenUrlSendError::Full(2))
        );
        assert_eq!(
            enqueue_open_url_batch(&mut tx, &dropped, vec!["telnet://over3.example".into()],),
            Err(OpenUrlSendError::Full(1))
        );
        assert_eq!(dropped.load(Ordering::Acquire), 3);

        // Draining the first batch yields the accumulated overflow count once.
        let _first = rx.try_recv().expect("queued batch");
        assert_eq!(dropped.swap(0, Ordering::AcqRel), 3);
        assert_eq!(dropped.load(Ordering::Acquire), 0);

        // Dropping the receiver reports `Disconnected` without counting it as queue-full drops.
        drop(rx);
        assert_eq!(
            enqueue_open_url_batch(&mut tx, &dropped, vec!["ssh://gone.example".into()]),
            Err(OpenUrlSendError::Disconnected)
        );
        assert_eq!(dropped.load(Ordering::Acquire), 0);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn on_open_urls_surfaces_channel_overflow_and_skips_waiting_toast_when_nothing_queued(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{TestAppContext, VisualTestContext, size};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _ = cx as &mut TestAppContext;
        let (root, cx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        cx.simulate_resize(gpui::size(gpui::px(800.0), gpui::px(600.0)));
        cx.run_until_parked();

        // Finding #6: Phase::Failed with ONLY refused URLs must NOT show "waits for NekoTerm's data".
        cx.update(|window, cx| {
            root.update(cx, |r, cx| {
                r.phase = Phase::Failed(OpenFailure {
                    path: "test.db".into(),
                    message: "locked".into(),
                    newer_version: false,
                });
                r.on_open_urls(
                    OpenUrlBatch::from_raw(vec![
                        "https://evil.example".into(),
                        "sftp://bad.example/x".into(),
                    ]),
                    0,
                    window,
                    cx,
                );
                let toasts: Vec<String> = r
                    .toasts
                    .read(cx)
                    .items()
                    .iter()
                    .map(|t| t.text.clone())
                    .collect();
                assert!(
                    toasts.iter().any(|t| t.contains("A link was refused")),
                    "expected refusal toast: {toasts:?}"
                );
                assert!(
                    !toasts
                        .iter()
                        .any(|t| t.contains("waits for NekoTerm's data")),
                    "must not show store-waiting toast when 0 URLs were queued: {toasts:?}"
                );
            });
        });

        // Finding #4 + #6: Channel overflow count drained into on_open_urls is surfaced in the toast,
        // and when an accepted URL IS queued in Phase::Failed, the store-waiting toast DOES appear.
        let (mut tx, mut rx) =
            futures::channel::mpsc::channel::<OpenUrlBatch>(MAX_OPEN_URL_BATCHES);
        let dropped = AtomicUsize::new(0);
        for i in 0..(MAX_OPEN_URL_BATCHES + 1) {
            enqueue_open_url_batch(&mut tx, &dropped, vec![format!("ssh://batch{i}.example")])
                .expect("within channel capacity");
        }
        assert_eq!(
            enqueue_open_url_batch(
                &mut tx,
                &dropped,
                vec!["ssh://drop1.example".into(), "ssh://drop2.example".into()],
            ),
            Err(OpenUrlSendError::Full(2))
        );
        let batch = rx.try_recv().expect("batch");
        let overflow = dropped.swap(0, Ordering::AcqRel);
        assert_eq!(overflow, 2);

        cx.update(|window, cx| {
            root.update(cx, |r, cx| {
                r.on_open_urls(batch, overflow, window, cx);
                let toasts: Vec<String> = r
                    .toasts
                    .read(cx)
                    .items()
                    .iter()
                    .map(|t| t.text.clone())
                    .collect();
                assert!(
                    toasts
                        .iter()
                        .any(|t| t.contains("2 link(s) were dropped")),
                    "expected channel overflow drop count in warning toast: {toasts:?}"
                );
                assert!(
                    toasts.iter().any(|t| t.contains("waits for NekoTerm's data")),
                    "expected store-waiting toast when accepted URL was queued in Phase::Failed: {toasts:?}"
                );
            });
        });
        let _ = size(gpui::px(1.0), gpui::px(1.0));
    }
}
