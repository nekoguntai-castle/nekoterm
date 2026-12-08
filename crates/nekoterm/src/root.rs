//! The window's root view: tab bar, sidebar, the active terminal, modal dialogs, the
//! command palette, quick connect, toasts, and the store lifecycle.
//!
//! State rules:
//! * Who owns the keyboard is derived from state (`ui::focus::FocusState::owner`) and
//!   applied by [`Root::sync_focus`]; there are no independent "has focus" flags.
//! * Nothing here touches the store on the UI thread: everything goes through `app::bg*`.
//! * Settings, themes and the keymap live in gpui globals (`app::SettingsGlobal` ...) which
//!   [`Root::apply_settings`] replaces as a unit.
#![allow(clippy::type_complexity, clippy::too_many_arguments)]

mod external;
pub use external::{MAX_OPEN_URL_BATCHES, OpenUrlBatch, OpenUrlSendError, enqueue_open_url_batch};

use crate::actions::{Action, Chord, Keymap, TabDirection, TabMove};
use crate::app::{
    self, AppRequest, ContentArea, DialogKind, EditTarget, Services, SettingsSection,
};
use crate::appearance::{self, Layers};
use crate::binding_trust;
use crate::connect::PlanDefaults;
use crate::connect::SavedSecrets;
use crate::connect::flow::{self, Prepared};
use crate::files::board;
use crate::files_toggle;
use crate::notice_view::{NoticeEvent, NoticeKind, NoticeView, WelcomeAction};
use crate::palette_view::CommandPalette;
use crate::pane_origin::{self, LocalOrigin, OriginRecord};
use crate::quick_connect::{QuickConnect, QuickEvent};
use crate::quick_form;
use crate::quick_save;
use crate::remote_desktop_view::{RemoteDesktopPlan, RemoteDesktopView, RemoteDesktopViewEvent};
use crate::session::Connected;
use crate::sidebar::Sidebar;
use crate::ssh_view::{OfferResult, SshArgs, SshEvent, SshStart, SshView};
use crate::streams::{StreamEvent, StreamPlan, StreamView, logging::LogMeta};
use crate::theme::Theme;
use crate::ui::broadcast::{self, Broadcast};
use crate::ui::floating::{FloatRect, ResizeEdge, SnapZone};
use crate::ui::focus::{
    FocusState, Home, Intent, KeyboardGate, Layer, PaneMark, Place, Region, border_has_focus,
    home_after_pointer, home_when_shown, needs_move, pane_mark,
};
use crate::ui::palette::{Palette, hsla, hsla_a};
use crate::ui::panes::{self, Axis, PaneEntry, PaneId, TabFate, Workspace};
use crate::ui::split::splitter_handle;
use crate::ui::tab_drag::{FloatDragGhost, FloatMoveDrag, FloatResizeDrag, PaneDrag, PaneGhost};
use crate::ui::tabs::{TAB_BAR_HEIGHT, TabSpec, next_tab, tab_strip};
use crate::ui::tiles::{self, Rect, SplitDirection};
use crate::ui::toast::{ToastHost, ToastLevel};
use crate::view::{LocalLaunch, TermSettings, TerminalView, ViewEvent, estimate_grid_for};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyView, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, Render, StatefulInteractiveElement, Styled, Subscription, Task,
    Window, div, px,
};
use nekoterm_store::profiles::Profile;
use nekoterm_store::settings::AppSettings;
use nekoterm_store::{Store, Theme as StoreTheme};
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod ctx_menu;
mod layouts;
mod left;
mod look;
pub use look::WindowStatus;
mod quick;
mod strip;
mod tab_menu;
mod tmux;
mod toolbar;

const DEFAULT_SIDEBAR_WIDTH: f32 = 260.0;

/// A side's drop bands as last drawn and the layout they were drawn for (`Root::zone_bands`).
type ZoneBands = (
    Option<crate::left_panel::PanelMode>,
    Vec<crate::left_panel::BandColumn>,
);

/// Frames `reveal_active_tab` may wait for the tab strip to be laid out for the current tabs.
const TAB_REVEAL_FRAMES: u8 = 4;

#[derive(Clone)]
pub(crate) enum Pane {
    Local(Entity<TerminalView>),
    Ssh(Entity<SshView>),
    /// A telnet or serial tab.
    Stream(Entity<StreamView>),
    /// A VNC or RDP graphical desktop tab.
    RemoteDesktop(Entity<RemoteDesktopView>),
    /// A tab with no session: "What's new", or a Reconnect tab after an update (`notice_view`).
    Notice(Entity<NoticeView>),
}

/// The "needs you" mark of a pane asking `q` (`Pane::needs_you`): the rule of
/// `pane_question::needs_you`, so a security-key touch marks its pane even when it fits.
fn pane_needs_you(q: Option<crate::pane_question::Question>) -> bool {
    q.is_some_and(|q| crate::pane_question::needs_you(&q))
}

impl Pane {
    fn title(&self, cx: &gpui::App) -> String {
        match self {
            Pane::Local(v) => v.read(cx).title.clone(),
            Pane::Ssh(v) => v.read(cx).title(cx),
            Pane::Stream(v) => v.read(cx).title(cx),
            Pane::RemoteDesktop(v) => v.read(cx).title(),
            Pane::Notice(v) => v.read(cx).title(),
        }
    }
    /// The pane's own sanitised title, as the program or server set it (OSC 0 and 2). Untrusted:
    /// never a tab's label, only secondary text in its tooltip.
    fn osc_title(&self, cx: &gpui::App) -> String {
        match self {
            Pane::Notice(_) => String::new(),
            Pane::Ssh(v) if v.read(cx).is_files_pane() => String::new(),
            _ => crate::ui::display::tab_title_text(&self.title(cx), ""),
        }
    }
    /// A pane's title as its own view reports it, sanitised: a file browser's or a notice tab's,
    /// which carry no label of their own.
    fn view_label(&self, cx: &gpui::App) -> String {
        crate::ui::display::tab_title_text(&self.title(cx), "tab")
    }
    fn focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        match self {
            Pane::Local(v) => v.focus_handle(cx),
            Pane::Ssh(v) => v.focus_handle(cx),
            Pane::Stream(v) => v.focus_handle(cx),
            Pane::RemoteDesktop(v) => v.focus_handle(cx),
            Pane::Notice(v) => v.focus_handle(cx),
        }
    }
    fn element(&self) -> gpui::AnyElement {
        match self {
            Pane::Local(v) => v.clone().into_any_element(),
            Pane::Ssh(v) => v.clone().into_any_element(),
            Pane::Stream(v) => v.clone().into_any_element(),
            Pane::RemoteDesktop(v) => v.clone().into_any_element(),
            Pane::Notice(v) => v.clone().into_any_element(),
        }
    }
    /// Every focus handle this pane can hold (terminal, prompt fields, the connecting screen).
    fn handles(&self, cx: &gpui::App) -> Vec<FocusHandle> {
        match self {
            Pane::Local(v) => v.read(cx).handles(cx),
            Pane::Ssh(v) => v.read(cx).handles(cx),
            Pane::Stream(v) => v.read(cx).handles(cx),
            Pane::RemoteDesktop(v) => v.read(cx).handles(cx),
            Pane::Notice(v) => v.read(cx).handles(),
        }
    }
    fn has_prompt(&self, cx: &gpui::App) -> bool {
        match self {
            Pane::Ssh(v) => v.read(cx).has_prompt(),
            Pane::Stream(v) => v.read(cx).has_prompt(),
            Pane::RemoteDesktop(v) => v.read(cx).has_prompt(),
            Pane::Local(_) | Pane::Notice(_) => false,
        }
    }
    /// Closing this pane needs the "still has a running session" question: a remote session that
    /// is live, or a local shell with a program running in it (`close_ask`).
    fn needs_close_question(&self, cx: &gpui::App) -> bool {
        match self {
            Pane::Local(v) => v.read(cx).needs_close_question(),
            Pane::Ssh(_) | Pane::Stream(_) | Pane::RemoteDesktop(_) => {
                crate::close_ask::needs_question(
                    self.is_live(cx),
                    crate::close_ask::Session::Remote,
                )
            }
            Pane::Notice(_) => false,
        }
    }
    fn is_live(&self, cx: &gpui::App) -> bool {
        match self {
            Pane::Local(v) => v.read(cx).is_running(),
            Pane::Ssh(v) => v
                .read(cx)
                .terminal_view()
                .is_some_and(|t| t.read(cx).is_running()),
            Pane::Stream(v) => v
                .read(cx)
                .terminal_view()
                .is_some_and(|t| t.read(cx).is_running()),
            Pane::RemoteDesktop(v) => v.read(cx).is_live(),
            Pane::Notice(_) => false,
        }
    }
    /// The pane's session is live and the keyboard reaches its program: not ended, not
    /// connecting, not showing an in-band transfer/offer/picker banner, and no prompt of the app
    /// (password, passphrase, host key, keyboard-interactive, telnet login automation) is showing.
    /// Only such a pane can receive broadcast typing or quick commands.
    fn at_terminal(&self, cx: &gpui::App) -> bool {
        match self {
            Pane::Local(v) => {
                let tv = v.read(cx);
                tv.session_live()
                    && !tv.inband_blocks_batch()
                    && !tv.tmux_blocks_input()
                    && !tv.is_observe()
            }
            Pane::Ssh(v) => {
                let s = v.read(cx);
                !s.has_prompt()
                    && !s.is_observe()
                    && s.terminal_view().is_some_and(|t| {
                        let tv = t.read(cx);
                        tv.session_live()
                            && !tv.inband_blocks_batch()
                            && !tv.tmux_blocks_input()
                            && !tv.is_observe()
                    })
            }
            Pane::Stream(v) => {
                let s = v.read(cx);
                s.at_terminal(cx)
                    && !s.is_observe()
                    && s.terminal_view().is_some_and(|t| {
                        let tv = t.read(cx);
                        tv.session_live()
                            && !tv.inband_blocks_batch()
                            && !tv.tmux_blocks_input()
                            && !tv.is_observe()
                    })
            }
            Pane::RemoteDesktop(_) | Pane::Notice(_) => false,
        }
    }
    /// Whether this pane supports Observe mode and per-pane broadcast opt-out (terminal/stream
    /// panes only; Remote Desktop and static Notice panes do not participate in terminal input or
    /// broadcast typing).
    fn supports_observe(&self) -> bool {
        matches!(self, Pane::Local(_) | Pane::Ssh(_) | Pane::Stream(_))
    }
    /// Whether Observe mode (read-only pane lock) is active on this pane.
    fn is_observe(&self, cx: &gpui::App) -> bool {
        match self {
            Pane::Local(v) => v.read(cx).is_observe(),
            Pane::Ssh(v) => v.read(cx).is_observe(),
            Pane::Stream(v) => v.read(cx).is_observe(),
            Pane::RemoteDesktop(_) | Pane::Notice(_) => false,
        }
    }
    /// Set Observe mode (read-only pane lock) on this pane (persists across auto-reconnects).
    fn set_observe(&self, on: bool, cx: &mut gpui::App) {
        match self {
            Pane::Local(v) => v.update(cx, |v, cx| v.set_observe(on, cx)),
            Pane::Ssh(v) => v.update(cx, |v, cx| v.set_observe(on, cx)),
            Pane::Stream(v) => v.update(cx, |v, cx| v.set_observe(on, cx)),
            Pane::RemoteDesktop(_) | Pane::Notice(_) => {}
        }
    }
    /// Update the Prod Shield pre-Enter command firewall state on this pane.
    fn set_prod_firewall(&self, active: bool, custom_rules: Arc<Vec<String>>, cx: &mut gpui::App) {
        match self {
            Pane::Local(v) => v.update(cx, |v, _| v.set_prod_firewall(active, custom_rules)),
            Pane::Ssh(v) => v.update(cx, |v, cx| v.set_prod_firewall(active, custom_rules, cx)),
            Pane::Stream(v) => v.update(cx, |v, cx| v.set_prod_firewall(active, custom_rules, cx)),
            Pane::RemoteDesktop(_) | Pane::Notice(_) => {}
        }
    }
    /// The logging settings the next session of this pane starts with (the running log is untouched).
    fn set_log_spec(&self, spec: Option<crate::streams::logging::LogSpec>, cx: &mut gpui::App) {
        match self {
            Pane::Local(v) => v.update(cx, |v, _| v.set_log_spec(spec)),
            Pane::Ssh(v) => v.update(cx, |v, _| v.set_log_spec(spec)),
            Pane::Stream(v) => v.update(cx, |v, _| v.set_log_spec(spec)),
            Pane::RemoteDesktop(_) | Pane::Notice(_) => {}
        }
    }
    /// The file browser, when this pane is one and it is up.
    fn files(&self, cx: &gpui::App) -> Option<Entity<crate::files::FilesView>> {
        match self {
            Pane::Ssh(v) => v.read(cx).files_view(),
            _ => None,
        }
    }
    /// A file browser with a transfer that failed and nobody has looked at yet.
    fn files_attention(&self, cx: &gpui::App) -> bool {
        self.files(cx).is_some_and(|f| f.read(cx).has_attention())
    }
    /// The question this pane asks (host key, password, banner, ...) and whether it fits the pane
    /// (`pane_question`, rc.5 #2).
    fn question(&self, cx: &gpui::App) -> Option<crate::pane_question::Question> {
        match self {
            Pane::Ssh(v) => v.read(cx).question(cx),
            Pane::Stream(v) => v.read(cx).question(cx),
            Pane::RemoteDesktop(v) => v.read(cx).question(cx),
            Pane::Local(_) | Pane::Notice(_) => None,
        }
    }
    /// The pane's "needs you" mark (and its tab's attention mark): a question too small for this
    /// pane, or a security-key touch it waits for (`pane_question::needs_you`).
    fn needs_you(&self, cx: &gpui::App) -> bool {
        pane_needs_you(self.question(cx))
    }
    /// The handle the window's dialog for this pane's question tracks.
    fn dialog_focus(&self, cx: &gpui::App) -> Option<FocusHandle> {
        match self {
            Pane::Ssh(v) => Some(v.read(cx).dialog_focus()),
            Pane::Stream(v) => Some(v.read(cx).dialog_focus()),
            Pane::RemoteDesktop(v) => Some(v.read(cx).dialog_focus()),
            Pane::Local(_) | Pane::Notice(_) => None,
        }
    }
    /// Where the keyboard goes while this pane's question is in the window.
    fn question_focus(&self, cx: &gpui::App) -> Option<FocusHandle> {
        match self {
            Pane::Ssh(v) => Some(v.read(cx).question_focus(cx)),
            Pane::Stream(v) => Some(v.read(cx).question_focus(cx)),
            Pane::RemoteDesktop(v) => Some(v.read(cx).question_focus(cx)),
            Pane::Local(_) | Pane::Notice(_) => None,
        }
    }
    /// The handles of this pane's question in the window (its fields, the dialog).
    fn question_handles(&self, cx: &gpui::App) -> Vec<FocusHandle> {
        match self {
            Pane::Ssh(v) => v.read(cx).question_handles(cx),
            Pane::Stream(v) => v.read(cx).question_handles(cx),
            Pane::RemoteDesktop(v) => v.read(cx).question_handles(cx),
            Pane::Local(_) | Pane::Notice(_) => Vec::new(),
        }
    }
    /// What this pane records as answered (`pane_question::Answered`).
    fn answered(&self, cx: &gpui::App) -> crate::pane_question::Answered {
        use crate::pane_question::Answered;
        match self {
            Pane::Ssh(v) => v.read(cx).answered(),
            Pane::Stream(v) => Answered::of_question(v.read(cx).answered()),
            Pane::RemoteDesktop(v) => Answered::of_question(v.read(cx).answered()),
            Pane::Local(_) | Pane::Notice(_) => Answered::default(),
        }
    }
    /// The body of the window's dialog for question `id` of this pane (None: not open any more).
    fn window_body(
        &self,
        id: crate::pane_question::QuestionId,
        cx: &mut gpui::App,
    ) -> Option<gpui::AnyElement> {
        match self {
            Pane::Ssh(v) => v.update(cx, |v, cx| v.window_body(id, cx)),
            Pane::Stream(v) => v.update(cx, |v, cx| v.window_body(id, cx)),
            Pane::RemoteDesktop(v) => v.update(cx, |v, cx| v.window_body(id, cx)),
            Pane::Local(_) | Pane::Notice(_) => None,
        }
    }
    /// A key pressed in the window's dialog for question `id` of this pane.
    fn window_key(
        &self,
        id: crate::pane_question::QuestionId,
        ev: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        match self {
            Pane::Ssh(v) => v.update(cx, |v, cx| v.window_key(id, ev, window, cx)),
            Pane::Stream(v) => v.update(cx, |v, cx| v.window_key(id, ev, window, cx)),
            Pane::RemoteDesktop(v) => v.update(cx, |v, cx| v.window_key(id, ev, window, cx)),
            Pane::Local(_) | Pane::Notice(_) => {}
        }
    }
    /// The terminal inside, once there is one.
    fn terminal(&self, cx: &gpui::App) -> Option<Entity<TerminalView>> {
        match self {
            Pane::Local(v) => Some(v.clone()),
            Pane::Ssh(v) => v.read(cx).terminal_view(),
            Pane::Stream(v) => v.read(cx).terminal_view(),
            Pane::RemoteDesktop(_) | Pane::Notice(_) => None,
        }
    }
}

/// The decision behind `PaneState::live_bookmark_id`.
fn live_bookmark(stored: Option<&str>, edited: bool) -> Option<&str> {
    if edited { None } else { stored }
}

/// Everything that belongs to one session, keyed by its [`PaneId`] in `Root::ws`. A tab owns
/// only its layout, its active pane id and the title shown on the strip.
pub(crate) struct PaneState {
    pub(crate) view: Pane,
    /// This pane's stable label (`PaneState::stable_label`); the tab's strip title is its name, else
    /// the origin pane's label. Never what a program set.
    title: String,
    /// The title the program or server set (OSC 0 and 2), sanitised: secondary text in the tab's tooltip.
    osc: String,
    /// The bookmark this session was opened from (reconnect reloads it).
    bookmark_id: Option<String>,
    /// The fingerprint of the resolved bookmark this tab was opened (or last connected) with; a
    /// reconnect whose bookmark now differs asks first. `None` for tabs without a bookmark.
    fingerprint: Option<String>,
    layers: Layers,
    /// Where this session's logging settings come from (`streams::logging`), including the
    /// "stop logging" choice. A reconnect keeps it.
    log: LogMeta,
    /// A private quick connect: the tab says so, and nothing about it was saved (`SshStart::private`).
    private: bool,
    /// The text a (non-private) quick connect was opened from; what a Reconnect tab after an update
    /// uses to open it again. Never holds a password (an address with one is refused before a tab exists).
    quick_text: Option<String>,
    /// What the tab was called when it opened: the bookmark's title or the quick connect's host.
    /// Fixed; a program's later terminal title never replaces it. What an update restart writes down.
    open_label: String,
    /// Output or a bell since the pane's tab was last on screen (`tab_activity`); the tab's mark is
    /// the strongest of its panes'. Cleared while the tab is shown (`Root::settle_activity`).
    activity: crate::tab_activity::Activity,
    /// Connection history metadata `(label, target, kind)` for SSH/stream panes so re-subscribing
    /// on cross-window tab transfer keeps Recent connection recording self-contained.
    history_target: Option<(String, String, &'static str)>,
    /// Per-pane broadcast opt-out: excluded from `eligible_panes`; turning on ejects immediately,
    /// turning off never auto-rejoins an in-flight broadcast.
    broadcast_opt_out: bool,
    /// What opened this pane when it is a local PTY pane (`pane_origin`): the one thing session
    /// restore, the update restart and layout capture read to say what the pane was.
    origin: LocalOrigin,
    /// The subscription to the view's events. Its closure captures the pane id, never a tab.
    _sub: Option<Subscription>,
}

impl PaneState {
    /// The pane's stable label (`tab_label::pane_label`): what it was opened as, never what the
    /// program in it later calls itself. A file browser and a notice tab have no open label and
    /// use their own view's title.
    fn stable_label(&self, cx: &gpui::App) -> String {
        use crate::tab_label::pane_label;
        match &self.view {
            Pane::Local(_) => pane_label(&self.open_label),
            Pane::Ssh(v) if v.read(cx).is_files_pane() => self.view.view_label(cx),
            // A tab retargeted by "Edit and retry" is called what it is connected to now.
            // So is one whose user name was typed in it: "user@host" once the user is known.
            Pane::Ssh(v) if v.read(cx).is_edited() || v.read(cx).has_typed_user() => {
                pane_label(&v.read(cx).current_label())
            }
            Pane::Stream(v) if v.read(cx).is_edited() => pane_label(&v.read(cx).current_label()),
            Pane::RemoteDesktop(v) if v.read(cx).is_edited() => {
                pane_label(&v.read(cx).current_label())
            }
            Pane::Ssh(_) | Pane::Stream(_) | Pane::RemoteDesktop(_) => pane_label(&self.open_label),
            Pane::Notice(_) => self.view.view_label(cx),
        }
    }

    /// The pane was retargeted by "Edit and retry".
    fn is_edited(&self, cx: &gpui::App) -> bool {
        match &self.view {
            Pane::Ssh(v) => v.read(cx).is_edited(),
            Pane::Stream(v) => v.read(cx).is_edited(),
            Pane::RemoteDesktop(v) => v.read(cx).is_edited(),
            Pane::Local(_) | Pane::Notice(_) => false,
        }
    }

    /// The bookmark a reconnect, a tint or a saved layout may use for this pane: the one it was
    /// opened from, unless "Edit and retry" retargeted it (an edited tab no longer is that host).
    /// The view owns the edited flag, so ask it rather than trusting the copy in `bookmark_id`.
    fn live_bookmark_id(&self, cx: &gpui::App) -> Option<&str> {
        live_bookmark(self.bookmark_id.as_deref(), self.is_edited(cx))
    }

    /// What a local pane was, for every way a pane is written down (session restore, the update
    /// restart, saved layouts). `None` for panes that are not local PTY panes.
    fn local_origin_record(&self, label: &str, cx: &gpui::App) -> Option<OriginRecord> {
        let Pane::Local(v) = &self.view else {
            return None;
        };
        let cwd = v
            .read(cx)
            .start_dir()
            .map(|d| d.into_path().to_string_lossy().into_owned());
        Some(pane_origin::origin_record(
            &self.origin,
            self.live_bookmark_id(cx),
            label,
            cwd,
        ))
    }

    /// The quick-connect text this pane was opened from, unless "Edit and retry" retargeted it.
    fn live_quick_text(&self, cx: &gpui::App) -> Option<&str> {
        live_bookmark(self.quick_text.as_deref(), self.is_edited(cx))
    }

    /// What `crate::tab_label::split_target` needs to know about this pane.
    fn split_source(&self, cx: &gpui::App) -> crate::tab_label::SplitSource<'_> {
        use crate::tab_label::{PaneKind, SplitSource};
        let (kind, files) = match &self.view {
            Pane::Local(_) => (PaneKind::Local, false),
            Pane::Ssh(v) => (PaneKind::Remote, v.read(cx).is_files_pane()),
            Pane::Stream(_) | Pane::RemoteDesktop(_) => (PaneKind::Remote, false),
            Pane::Notice(_) => (PaneKind::Other, false),
        };
        SplitSource {
            kind,
            files,
            private: self.private,
            edited: self.is_edited(cx),
            bookmark_id: self.bookmark_id.as_deref(),
            quick_text: self.quick_text.as_deref(),
        }
    }
}

impl PaneEntry for PaneState {
    fn pane_title(&self) -> &str {
        &self.title
    }
    fn set_pane_title(&mut self, title: String) {
        self.title = title;
    }
}

/// What to open when the window starts.
pub enum Initial {
    Ssh(SshArgs),
    /// A link, `--bookmark` or `--connect` (`root/external.rs`): links ask before they connect.
    Open(crate::deep_link::Open),
    /// A telnet or serial tab (`nekoterm telnet ...`, `nekoterm serial ...`).
    Stream(Box<StreamPlan>),
    /// One window of the last session (`session-restore.json`) opened by the first window.
    RestoredWindow(Box<crate::session_restore::SessionWindow>),
}

/// Why the store could not be opened.
#[derive(Clone, Debug)]
pub struct OpenFailure {
    pub path: std::path::PathBuf,
    pub message: String,
    pub newer_version: bool,
}

enum Phase {
    Opening,
    Ready,
    Failed(OpenFailure),
}

pub(crate) struct Opened {
    pub(crate) store: Store,
    pub(crate) settings: AppSettings,
    pub(crate) themes: Vec<StoreTheme>,
    pub(crate) profiles: Vec<Profile>,
    pub(crate) layouts: Vec<nekoterm_store::layouts::SavedLayout>,
    pub(crate) trust_key: Arc<binding_trust::TrustKey>,
    /// Durable per-profile SFTP resume key (`profile_meta['sftp_resume_key']`); `None` in temporary profiles.
    pub(crate) sftp_resume_key: Option<[u8; 16]>,
    /// The profile had settings or bookmarks before this start (not a fresh install).
    pub(crate) profile_existed: bool,
    /// Tabs saved before an in-app update restart, peeked on the background store thread.
    pub(crate) restore: (Option<std::path::PathBuf>, crate::update::restore::Taken),
}

/// What role a modal plays on the root's stack, replacing parallel sidecar `Option<u64>` fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModalRole {
    General,
    Settings,
    Sync,
    Link,
    X11Trust,
    AgentFwdTrust,
    PortForwards,
    UnlockQueue(Entity<crate::secrets_ui::UnlockDialog>),
    ShortcutTrust(String),
}

struct ModalEntry {
    id: u64,
    role: ModalRole,
    view: AnyView,
    focus: FocusHandle,
    /// Called when the vault was locked (dialogs that show secrets drop them).
    on_lock: Option<std::rc::Rc<dyn Fn(&mut gpui::App)>>,
    /// Called when the vault was unlocked (dialogs that list secrets reload).
    on_unlock: Option<std::rc::Rc<dyn Fn(&mut Window, &mut gpui::App)>>,
    /// Called when the dimmed backdrop outside this modal is clicked (only set for non-destructive modals).
    dismiss: Option<std::rc::Rc<dyn Fn(&mut Window, &mut gpui::App)>>,
    _sub: Option<Subscription>,
}

/// Whether a shortcut trust check or its confirmation dialog is already in flight for `key`.
fn shortcut_is_pending<'a>(
    lookups: &std::collections::HashSet<String>,
    mut roles: impl Iterator<Item = &'a ModalRole>,
    key: &str,
) -> bool {
    lookups.contains(key)
        || roles.any(|role| matches!(role, ModalRole::ShortcutTrust(k) if k == key))
}

/// Whether closing a modal with `closed_role` should clear a live theme preview given the
/// remaining modal roles on the stack.
fn should_drop_preview<'a>(
    closed_role: &ModalRole,
    mut remaining: impl Iterator<Item = &'a ModalRole>,
) -> bool {
    let mut any_left = false;
    let mut any_settings_left = false;
    for role in &mut remaining {
        any_left = true;
        if matches!(role, ModalRole::Settings) {
            any_settings_left = true;
        }
    }
    !any_left || (matches!(closed_role, ModalRole::Settings) && !any_settings_left)
}

/// Where a bookmark connection goes.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Dest {
    NewTab,
    /// Open in a new tab with its own independent SSH connection (bypasses the shared pool).
    NewTabFresh,
    /// The active tab when it is a dead connection to the same bookmark, else a new tab.
    ActiveIfDead,
    /// A new tab that takes the place of a Reconnect tab: the placeholder is closed only after the
    /// new tab was really opened (the connect may wait for an unlock or a question, fail, or be
    /// cancelled, and the placeholder must stay until then).
    Replace(PaneId),
    /// Replace a Reconnect placeholder pane in place inside its existing tab and split tree.
    ReplaceInPlace(PaneId),
    /// Reconnect this pane (by id; it may have been closed meanwhile). `fresh` forces a brand-new
    /// independent SSH connection instead of reusing the pool, applied only once confirmed.
    Pane {
        id: PaneId,
        fresh: bool,
    },
    /// Not a connection: the "Save password" offer of this pane waits for the unlock (its own purpose
    /// in the same queue; the bookmark id is the offer's bookmark).
    SaveOffer(PaneId),
    /// A new pane next to `target` (a split). The target may be closed while the connect waits
    /// (a trust prompt, an unlock): the connect then goes nowhere and says so.
    Split {
        target: PaneId,
        axis: Axis,
    },
    /// A Files pane (the SFTP browser) of the bookmark, placed like a connect. It makes its own
    /// connection through the same flow (trust, unlock, password prompts).
    Files(Placement),
}

/// Where a new pane goes in the workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    NewTab,
    Split {
        target: PaneId,
        axis: Axis,
    },
    /// Replace an existing placeholder pane in place inside its split tree.
    ReplaceInPlace(PaneId),
    /// Not in a tab: the remote browser docked in the left panel (`root/left.rs`).
    Dock,
}

/// What a split opens (`Root::split_active`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SplitMode {
    /// The pane's own kind: another session to the same host for a remote pane.
    Plain,
    /// A local shell, whatever the pane is.
    Local,
}

/// Why a split of a pane is refused, and the words for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SplitRefusal {
    /// Side by side would leave a half narrower than the least pane width, but a split down fits.
    TooNarrow,
    /// A split down would leave a half shorter than the least pane height, but side by side fits.
    TooShort,
    /// Neither direction fits.
    NoRoom,
}

impl SplitRefusal {
    fn message(self) -> &'static str {
        match self {
            SplitRefusal::TooNarrow => {
                "This pane is too narrow to split side by side. Split it down instead."
            }
            SplitRefusal::TooShort => {
                "This pane is too short to split downwards. Split it side by side instead."
            }
            SplitRefusal::NoRoom => "There is not enough room to split this pane.",
        }
    }
}

/// The reason a split of the pane at `rect` along `axis` is refused, None when it fits. A pane
/// that looks big can still be too narrow for side by side (two panes need 2 x the least width):
/// then the other direction is named.
fn split_refusal(rect: tiles::Rect, axis: Axis) -> Option<SplitRefusal> {
    if tiles::can_split(rect, axis) {
        return None;
    }
    let other = match axis {
        Axis::Horizontal => Axis::Vertical,
        Axis::Vertical => Axis::Horizontal,
    };
    Some(match (tiles::can_split(rect, other), axis) {
        (true, Axis::Horizontal) => SplitRefusal::TooNarrow,
        (true, Axis::Vertical) => SplitRefusal::TooShort,
        (false, _) => SplitRefusal::NoRoom,
    })
}

/// The pane a split goes next to, for either kind of split.
fn split_target(dest: &Dest) -> Option<PaneId> {
    match dest {
        Dest::Split { target, .. } | Dest::Files(Placement::Split { target, .. }) => Some(*target),
        _ => None,
    }
}

/// The Reconnect tab to close once a connect for `dest` produced `placed` (the new pane, None when it
/// could not be opened). Closing it any earlier, or when nothing opened, would lose the record (and
/// closing the last tab empties the window, which quits the app).
fn placeholder_to_close(dest: &Dest, placed: Option<PaneId>) -> Option<PaneId> {
    match (dest, placed) {
        (Dest::Replace(old), Some(new)) if *old != new => Some(*old),
        _ => None,
    }
}

/// Does Reconnect ask first? Always for a session that is still live (reconnecting ends it, and a
/// shortcut can do it by a slip); a session that is down reconnects at once. Not tied to the
/// "confirm on close" setting.
fn reconnect_asks(live: bool) -> bool {
    live
}

/// A connect for a Reconnect tab whose placeholder is gone (closed while the prepare ran, or
/// already replaced by an earlier press): it opens nothing.
fn stale_replace(dest: &Dest, placeholder_exists: bool) -> bool {
    matches!(dest, Dest::Replace(_) | Dest::ReplaceInPlace(_)) && !placeholder_exists
}

/// Whether a `Dest` targets a Files (SFTP) pane (either opening a new Files pane or
/// reconnecting an existing Files pane).
fn dest_is_files(dest: &Dest, existing_is_files: bool) -> bool {
    matches!(dest, Dest::Files(_)) || existing_is_files
}

impl Dest {
    fn placement(&self) -> Placement {
        match self {
            Dest::Split { target, axis } => Placement::Split {
                target: *target,
                axis: *axis,
            },
            Dest::ReplaceInPlace(id) => Placement::ReplaceInPlace(*id),
            Dest::Files(p) => *p,
            _ => Placement::NewTab,
        }
    }
}

/// A connect that is waiting for the vault to be unlocked. Several can wait at once (one per
/// pane); one Unlock dialog serves them all, and cancelling it drops them.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingConnect {
    bookmark_id: String,
    dest: Dest,
    /// The bookmark's title, for the Unlock dialog's "why".
    label: String,
    /// The fingerprint the user confirmed, which the connection must still match when it starts.
    expect: Option<String>,
}

/// Queue of connects waiting for an unlock (pure logic, unit tested).
#[derive(Default, Debug)]
struct PendingQueue {
    items: Vec<PendingConnect>,
}

impl PendingQueue {
    /// Add a request unless an identical one waits already. Returns whether it was added.
    fn push(&mut self, p: PendingConnect) -> bool {
        if self.items.contains(&p) {
            return false;
        }
        // A newer request for the same pane replaces the older one.
        if let Dest::Pane { id, .. } = p.dest {
            self.items
                .retain(|q| !matches!(q.dest, Dest::Pane { id: qid, .. } if qid == id));
        }
        self.items.push(p);
        true
    }
    fn take_all(&mut self) -> Vec<PendingConnect> {
        std::mem::take(&mut self.items)
    }
    #[cfg(test)]
    fn clear(&mut self) {
        self.items.clear();
    }
    fn drop_pane(&mut self, id: PaneId) {
        self.items.retain(|q| {
            !matches!(q.dest, Dest::Pane { id: qid, .. } if qid == id)
                && q.dest != Dest::Replace(id)
                && q.dest != Dest::ReplaceInPlace(id)
                && q.dest != Dest::SaveOffer(id)
                && !matches!(q.dest, Dest::Split { target, .. } if target == id)
                && !matches!(q.dest, Dest::Files(Placement::Split { target, .. }) if target == id)
        });
    }
    /// The pane's save offer is gone: its wait has no purpose any more.
    fn drop_offer(&mut self, id: PaneId) {
        self.items.retain(|q| q.dest != Dest::SaveOffer(id));
    }
    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    /// What the Unlock dialog should say it is for.
    fn purposes(&self) -> Vec<crate::secrets_ui::UnlockPurpose> {
        use crate::secrets_ui::UnlockPurpose as P;
        let t = |s: &str| crate::ui::display::title_text(s, "this bookmark");
        self.items
            .iter()
            .map(|q| {
                if matches!(q.dest, Dest::SaveOffer(_)) {
                    P::Save(t(&q.label))
                } else {
                    P::Use(t(&q.label))
                }
            })
            .collect()
    }
    #[cfg(test)]
    fn len(&self) -> usize {
        self.items.len()
    }
}

/// What kind of floating-pane drag is currently in flight.
#[derive(Clone, Copy, Debug)]
enum FloatDragKind {
    Move,
    Resize(ResizeEdge),
}

/// Captured start geometry for an active `FloatMoveDrag` or `FloatResizeDrag`.
#[derive(Clone, Copy, Debug)]
struct FloatDragSession {
    pane_id: PaneId,
    kind: FloatDragKind,
    start_rect: FloatRect,
    start_x: f32,
    start_y: f32,
}

/// Tracks which window originated GPUI's App-global `active_drag` so a background window
/// (opening a modal, closing a tab, or handling deactivation) never aborts another window's drag.
#[derive(Default)]
struct ActiveDragOwner {
    /// Window explicitly known to own the currently active GPUI drag.
    owner: Option<gpui::WindowId>,
    /// Window that received the most recent left mouse-down while no drag was active.
    /// Serves as fallback when a child view starts a GPUI drag via `.on_drag(...)` directly.
    pending_mouse_down: Option<gpui::WindowId>,
}

impl gpui::Global for ActiveDragOwner {}

fn note_drag_mouse_down(window_id: gpui::WindowId, cx: &mut gpui::App) {
    if !cx.has_active_drag() {
        cx.set_global(ActiveDragOwner {
            owner: None,
            pending_mouse_down: Some(window_id),
        });
    }
}

fn note_drag_mouse_move(window_id: gpui::WindowId, cx: &mut gpui::App) {
    if !cx.has_active_drag() {
        if cx.has_global::<ActiveDragOwner>() {
            cx.global_mut::<ActiveDragOwner>().owner = None;
        }
        return;
    }
    let owner = cx.try_global::<ActiveDragOwner>().and_then(|t| t.owner);
    if owner.is_none() {
        let pending = if cx.has_global::<ActiveDragOwner>() {
            cx.global_mut::<ActiveDragOwner>().pending_mouse_down.take()
        } else {
            None
        };
        cx.set_global(ActiveDragOwner {
            owner: Some(pending.unwrap_or(window_id)),
            pending_mouse_down: None,
        });
    }
}

fn note_drag_owner(window_id: gpui::WindowId, cx: &mut gpui::App) {
    cx.set_global(ActiveDragOwner {
        owner: Some(window_id),
        pending_mouse_down: None,
    });
}

fn clear_drag_owner_if_owned(window_id: gpui::WindowId, cx: &mut gpui::App) {
    if cx.has_global::<ActiveDragOwner>() {
        let tracker = cx.global_mut::<ActiveDragOwner>();
        if tracker.owner == Some(window_id) {
            tracker.owner = None;
        }
        if tracker.pending_mouse_down == Some(window_id) {
            tracker.pending_mouse_down = None;
        }
    }
}

fn clear_drag_owner_if_idle(window_id: gpui::WindowId, cx: &mut gpui::App) {
    if !cx.has_active_drag() && cx.has_global::<ActiveDragOwner>() {
        let tracker = cx.global_mut::<ActiveDragOwner>();
        tracker.owner = None;
        if tracker.pending_mouse_down == Some(window_id) {
            tracker.pending_mouse_down = None;
        }
    }
}

/// The one root-owned context menu open at a time (mutually exclusive by construction).
enum ActiveMenu {
    Term(Box<ctx_menu::TermMenu>),
    Tab(tab_menu::TabMenu),
    Shell(tab_menu::ShellMenu),
    Files {
        menu: Entity<crate::ui::menu::ContextMenu>,
        _sub: Subscription,
    },
    Toolbar {
        menu: Entity<crate::ui::menu::ContextMenu>,
        _sub: Subscription,
    },
    Snap {
        pane: PaneId,
        menu: Entity<crate::ui::menu::ContextMenu>,
        _sub: Subscription,
    },
    /// The `⋮` overflow menu on a tiled or floating pane header (Observe Mode, Broadcast opt-out).
    PaneHeader {
        pane: PaneId,
        menu: Entity<crate::ui::menu::ContextMenu>,
        _sub: Subscription,
    },
    /// The right-click menu of an icon of the left panel's rail.
    Rail {
        menu: Entity<crate::ui::menu::ContextMenu>,
        _sub: Subscription,
    },
}

impl ActiveMenu {
    fn element(&self) -> gpui::AnyElement {
        match self {
            ActiveMenu::Term(m) => m.element().into_any_element(),
            ActiveMenu::Tab(m) => m.element().into_any_element(),
            ActiveMenu::Shell(m) => m.element().into_any_element(),
            ActiveMenu::Files { menu, .. }
            | ActiveMenu::Toolbar { menu, .. }
            | ActiveMenu::Rail { menu, .. }
            | ActiveMenu::Snap { menu, .. }
            | ActiveMenu::PaneHeader { menu, .. } => menu.clone().into_any_element(),
        }
    }
}

#[derive(Clone, Debug)]
struct PendingLedgerResume {
    entry: nekoterm_store::TransferLedgerEntry,
    expected_dest: nekoterm_store::Destination,
    /// The road the pane's browser last used (jump chain, proxy, host key): a resume the user
    /// asked for on that road is not run on another. `None` when no pane was there to ask.
    expected_route: Option<crate::route_identity::RouteIdentity>,
}

/// Queue of persisted SFTP transfer ledger entries waiting for a host's `FilesView` to connect
/// or reconnect before enqueuing. Deduplicated by ledger entry id (including across async bookmark
/// lookups) and bound to the expected SSH destination so bookmark retargeting cannot divert a
/// resume onto a different server.
#[derive(Default)]
struct PendingLedgerResumes {
    by_host: HashMap<String, Vec<PendingLedgerResume>>,
    in_flight: std::collections::HashSet<String>,
}

impl PendingLedgerResumes {
    fn contains_entry_id(&self, entry_id: &str) -> bool {
        self.in_flight.contains(entry_id)
            || self
                .by_host
                .values()
                .any(|v| v.iter().any(|p| p.entry.id == entry_id))
    }

    fn mark_in_flight(&mut self, entry_id: &str) -> bool {
        if self.contains_entry_id(entry_id) {
            return false;
        }
        self.in_flight.insert(entry_id.to_string());
        true
    }

    /// Every ledger id waiting to be resumed in this window.
    fn ids(&self) -> Vec<String> {
        let mut out: Vec<String> = self.in_flight.iter().cloned().collect();
        out.extend(
            self.by_host
                .values()
                .flat_map(|v| v.iter().map(|p| p.entry.id.clone())),
        );
        out
    }

    fn clear_in_flight(&mut self, entry_id: &str) {
        self.in_flight.remove(entry_id);
    }

    fn queue(
        &mut self,
        host_key: String,
        entry: nekoterm_store::TransferLedgerEntry,
        expected_dest: nekoterm_store::Destination,
    ) -> bool {
        self.queue_routed(host_key, entry, expected_dest, None)
    }

    fn queue_routed(
        &mut self,
        host_key: String,
        entry: nekoterm_store::TransferLedgerEntry,
        expected_dest: nekoterm_store::Destination,
        expected_route: Option<crate::route_identity::RouteIdentity>,
    ) -> bool {
        self.in_flight.remove(&entry.id);
        if self
            .by_host
            .values()
            .any(|v| v.iter().any(|p| p.entry.id == entry.id))
        {
            return false;
        }
        self.by_host
            .entry(host_key)
            .or_default()
            .push(PendingLedgerResume {
                entry,
                expected_dest,
                expected_route,
            });
        true
    }

    fn clear_bookmark(&mut self, bookmark_id: &str) {
        let key = nekoterm_store::pinned_paths::host_key_for_bookmark(bookmark_id);
        self.by_host.remove(&key);
    }

    fn clear_all_bookmarks(&mut self) {
        self.by_host
            .retain(|k, _| nekoterm_store::pinned_paths::bookmark_id_from_host_key(k).is_none());
    }

    fn clear_host(&mut self, host_key: &str) {
        self.by_host.remove(host_key);
    }

    /// Drain pending resumes for `host_key`, splitting them into entries whose expected destination
    /// (and, when one was recorded, road) matches what the pane connected to; retargeted entries
    /// and entries whose road changed (another jump chain, proxy or host key) must be dropped
    /// with a warning.
    fn drain_verified(
        &mut self,
        host_key: &str,
        actual_dest: Option<&nekoterm_store::Destination>,
        actual_route: Option<&crate::route_identity::RouteIdentity>,
    ) -> Drained {
        let mut out = Drained::default();
        let Some(entries) = self.by_host.remove(host_key) else {
            return out;
        };
        for p in entries {
            if !actual_dest.is_some_and(|d| d == &p.expected_dest) {
                out.retargeted.push(p.entry);
            } else if let Some(was) = &p.expected_route
                && actual_route
                    .is_none_or(|now| crate::route_identity::route_change(was, now).any())
            {
                out.rerouted.push(p.entry);
            } else {
                out.matched.push(p.entry);
            }
        }
        out
    }
}

/// What `PendingLedgerResumes::drain_verified` sorted out.
#[derive(Default)]
struct Drained {
    matched: Vec<nekoterm_store::TransferLedgerEntry>,
    retargeted: Vec<nekoterm_store::TransferLedgerEntry>,
    rerouted: Vec<nekoterm_store::TransferLedgerEntry>,
}

enum FoundFiles {
    Connected(Entity<crate::files::FilesView>),
    Connecting(
        nekoterm_store::Destination,
        Option<crate::route_identity::RouteIdentity>,
    ),
    Offline {
        pane_id: PaneId,
        is_dock: bool,
        dest: nekoterm_store::Destination,
        route: Option<crate::route_identity::RouteIdentity>,
    },
}

pub struct Root {
    window_id: gpui::WindowId,
    /// The tabs (layout, active pane id, strip title) and the one map of every pane's state.
    ws: Workspace<PaneState>,
    /// Tabs opened by quick connect and where each one stands on the "Save as bookmark" bar
    /// (`quick_save`). A private tab is never in it.
    quick_saves: crate::quick_save::Tracker<PaneId>,
    /// Requests from outside (links, `--bookmark`, `--connect`, `--dir`) waiting their turn.
    external: external::ExternalQueue,
    /// True when cold startup consumed an `initial` list containing only `Open::Dir` while the
    /// store had not opened yet (`StorePhase::Failed`); cleared once store becomes ready.
    only_dir_initial: bool,
    phase: Phase,
    /// Tabs requested at start-up (command line); taken by `open_initial` once the store has opened or failed.
    initial: Option<Vec<Initial>>,
    settings: Arc<AppSettings>,
    /// The window look in force (the window starts opaque): see `root/look.rs`.
    window: look::WindowLook,
    /// The decoded background pictures.
    bg_cache: crate::bg_image::Cache,
    /// True while at least one open pane currently asks for a background picture.
    has_active_bg_images: bool,
    /// On-demand 30 s background image watcher; active only while `has_active_bg_images` is true.
    image_watch_task: Option<Task<()>>,
    /// Why the chosen backdrop is not in force, when it is not.
    backdrop_failure: Option<String>,
    /// The mode that was tried and failed (so it is not tried again on every call).
    backdrop_failed_for: Option<crate::bg_effect::Mode>,
    themes: Arc<Vec<StoreTheme>>,
    /// The named profiles as last read (raw data, refreshed after every profile event and
    /// settings change; resolved values are never kept).
    profiles: Arc<Vec<Profile>>,
    /// Counts changes of the settings, the profiles and the palette: what a tab mark is worked
    /// out from (`look::pane_marking`).
    look_gen: u64,
    /// The tree generation the root last drew with (a tree that loads redraws the tab marks).
    seen_tree_gen: u64,
    mark_cache: look::MarkCacheCell,
    last_env: std::cell::RefCell<crate::mark_cache::LastEnvMap<PaneId>>,
    label_cache: std::cell::RefCell<Option<(u64, Arc<Vec<nekoterm_store::env_label::EnvLabel>>)>>,
    theme_cache: HashMap<String, Arc<Theme>>,
    /// The shown tab's terminals are see-through (`tab_plan`), apart from the chrome's opacity.
    terminal_see_through: bool,
    preview: Option<String>,
    /// A custom theme's colours as Settings is editing them, shown on the active tab's panes
    /// that use that theme (`appearance::edited_colours`). Dropped with the preview when Settings
    /// closes.
    theme_edits: Option<Box<nekoterm_store::Theme>>,
    /// Renderer themes made from `theme_edits`, per minimum contrast; emptied whenever it changes.
    edits_cache: HashMap<String, Arc<Theme>>,
    palette: Palette,
    keymap: Keymap,
    /// Whether this window was created with the custom title bar (creation-only in gpui).
    custom_titlebar: bool,
    sidebar: Entity<Sidebar>,
    quick_drawer: Entity<crate::quick_drawer::QuickDrawer>,
    quick_drawer_prev_mode: crate::left_panel::QuickBack,
    /// True when `ToggleQuickCommands` revealed an otherwise-hidden sidebar so toggling it off
    /// hides the sidebar symmetrically without overwriting `SIDEBAR_VISIBLE`.
    quick_drawer_opened_sidebar: bool,
    /// True when a transient Files dock reveal (e.g. SSH terminal file drop) opened an
    /// otherwise-hidden sidebar without overwriting `SIDEBAR_VISIBLE` or `sidebar_pref`.
    files_reveal_opened_sidebar: bool,
    sidebar_visible: bool,
    /// The user's own choice for the panel (saved); `sidebar_visible` is what is drawn.
    sidebar_pref: bool,
    /// The user opened the panel while the window was narrow.
    sidebar_forced: bool,
    sidebar_width: f32,
    /// The right side's width (saved: `left_panel::keys::RIGHT_WIDTH`).
    right_width: f32,
    /// The bottom dock's height as the user set it (`ui.bottom_height`); drawn fitted to the
    /// window (`left_panel::bottom_height`), never written back smaller by a short window.
    bottom_height: f32,
    /// Was the bottom dock drawn with some height at the last drawing? A dock whose views a very
    /// short window draws at 0 px holds nothing on screen (`view_on_screen`). True until the
    /// first drawing.
    bottom_drawn: bool,
    /// The read generation at which the last `ui.bottom_height` write landed, and how many are
    /// in flight: a reload read before it (an older value) does not put the height back.
    bottom_written_gen: Option<u64>,
    bottom_pending_writes: u32,
    ai_panel: Entity<crate::ai_panel::AiPanel>,
    ai_panel_visible: bool,
    widgets_panel: Entity<crate::widgets_panel::WidgetsPanel>,
    widgets_panel_visible: bool,
    fleet_diff_panel: Entity<crate::fleet_diff_panel::FleetDiffPanel>,
    fleet_diff_visible: bool,
    fleet_diff_height: f32,
    /// Active `tmux -CC` gateways keyed by the gateway pane's `PaneId`.
    tmux_gateways: HashMap<PaneId, tmux::TmuxGatewayState>,
    /// Native virtual panes mirrored from `tmux -CC` windows, keyed by local `PaneId`.
    tmux_virtual_panes: HashMap<PaneId, tmux::TmuxVirtualPane>,
    /// Native virtual tab ids mirrored from `tmux -CC` windows -> `(gateway_pane_id, tmux_window_id)`.
    tmux_virtual_tabs: HashMap<u64, (PaneId, nekoterm_core::tmux_cc::TmuxWindowId)>,
    /// What each side shows and how it is split (remembered in the settings).
    panel: crate::left_panel::Docking,
    /// Remote browsers docked in the left panel, one per host (`root/left.rs`).
    docks: Vec<left::Dock>,
    /// Hosts whose docked browser is being opened (a connect, a question), and since when.
    dock_opening: HashMap<files_toggle::HostKey, Instant>,
    /// Confirmed SSH terminal-drop uploads waiting for a host's docked browser to be installed.
    pending_drop_uploads: HashMap<files_toggle::HostKey, Vec<left::PendingDropUpload>>,
    /// The views the user chose for each side (what is saved); `panel.sides` may show more for
    /// now.
    panel_saved: crate::left_panel::Sides,
    /// The side each view was on last (this session), for a rail click.
    view_last: crate::left_panel::LastSides,
    /// The rail icon (or panel tab) being dragged (drop zones are drawn while it is).
    rail_drag: Option<crate::left_panel::Icon>,
    /// This window's copy of where the toolbar is (set only from the app-wide place,
    /// `rail_window::place`, by `rail_moved`).
    rail: crate::rail_place::Place,
    /// The toolbar's grip is being dragged from this window's toolbar (or from the floating one,
    /// which this root draws).
    rail_grip: bool,
    /// Each side's drop bands as last drawn (left, right), in columns (one, or one per place side
    /// by side; heights in pixels, gaps for tab rows, `left_panel::band_columns`): where a rail
    /// icon let go over it from the floating toolbar lands (`zone_at`), with the side's layout
    /// they were drawn for (bands drawn for another layout, another arrangement included, are
    /// not used).
    zone_bands: [std::cell::RefCell<ZoneBands>; 3],
    /// Each side's width before it was widened for two places side by side, and the width it
    /// was widened to (given back when the pair breaks or is stacked; `left_panel::Widened`,
    /// `sync_widths`).
    widened: crate::left_panel::Widened,
    /// The sides the widths were last kept in step with (`sync_widths`); None before the first.
    widths_for: Option<crate::left_panel::Sides>,
    /// "Follow terminal folder" (saved: `left_panel::keys::FOLLOW`) and the bookkeeping it needs:
    /// the last terminal look acted on for each pane and the saves in flight (see `files_follow`).
    follow_terminal: bool,
    follow_pending_writes: u32,
    follow_written_gen: Option<u64>,
    /// The host each pane first reported (see `files_follow::accept_host`).
    follow_hosts: HashMap<PaneId, String>,
    follow_seen: HashMap<PaneId, crate::files_follow::Seen<PaneId>>,
    /// Where the docked Server view was for each SSH terminal (`files_place`; session only).
    places: crate::files_place::Places<PaneId, files_toggle::HostKey, crate::files::Place>,
    /// The local browser of the docked Files view.
    local: Option<(Entity<crate::files::local::LocalView>, Subscription)>,
    /// Where the panel body (under the Show switch) and the browsers' area last painted:
    /// (x, y, width, height) in window coordinates, for the plan and the divider drags.
    left_stack: Rc<Cell<Option<(f32, f32, f32, f32)>>>,
    files_stack: Rc<Cell<Option<(f32, f32, f32, f32)>>>,
    /// The right side's body, as `left_stack`.
    right_stack: Rc<Cell<Option<(f32, f32, f32, f32)>>>,
    /// Where the bottom dock's body last painted (as `right_stack`).
    bottom_stack: Rc<Cell<Option<(f32, f32, f32, f32)>>>,
    /// The browser the Files view's toolbar acts on (the one clicked or typed in last).
    files_active: crate::left_panel::Which,
    /// In a panel too short for bookmarks and files both: the user asked for the bookmarks.
    prefer_bookmarks: bool,
    /// The panel's state has been read from the settings.
    panel_loaded: bool,
    /// The newest settings read that had started when the panel's last write landed: reads up to
    /// it are older than the panel (`left_panel::on_reload`).
    panel_written_gen: u64,
    /// Number of panel settings writes currently in flight (`root/left.rs`).
    panel_pending_writes: u64,
    /// Where the keyboard was in the Files view at the last draw (`left_panel::follow_focus`).
    focus_seen: Option<crate::left_panel::Which>,
    /// The panel's last plan and what it was made from (for the divider drags and nudges).
    last_plan: left::PlanCell,
    /// The right side's, as `last_plan`.
    right_last_plan: left::PlanCell,
    bottom_last_plan: left::PlanCell,
    /// What the remote side draws besides its path line, header, list and count line, as last
    /// measured, and the measured height of that side and of its list.
    remote_extra: f32,
    remote_side: Rc<Cell<Option<(f32, f32, f32, f32)>>>,
    /// This computer's transfer strip as last measured (under its list; its height is not in
    /// the plan's parts).
    local_strip: Rc<Cell<Option<(f32, f32, f32, f32)>>>,
    /// The bookmark list's content height at the last draw (a change draws the panel again).
    sidebar_h_seen: f32,
    /// Whether the sidebar's context menu was open at the last observation (`Root::new`).
    sidebar_menu_seen: bool,
    split_focus: FocusHandle,
    /// Where the tiled area (the space right of the sidebar and below the tab bar) was last
    /// painted, in window coordinates. None until the first paint and after the window or the
    /// sidebar changed size (the estimate from `content_size` stands in then). Written by the
    /// area's own prepaint, which also asks for the panes to be resized when it changed.
    measured: Rc<Cell<Option<Rect>>>,
    /// Actual rendered height of the global toolbar (including wrapped rows in Customize Mode).
    /// `None` while hidden or before the first paint (`TOOLBAR_HEIGHT` is used as the estimate).
    measured_toolbar_height: Rc<Cell<Option<f32>>>,
    /// The pane question the window's dialog showed at the last draw (`pane_question`, rc.5 #2):
    /// the pane, the question and how the dialog named the pane. Compared with what the window
    /// shows now to say why a dialog closed by itself.
    asked_in_window: Option<(PaneId, crate::pane_question::QuestionId, String)>,
    modals: Vec<ModalEntry>,
    /// How many covering layers (dialogs, palette, menus) the last frame had.
    layers_seen: usize,
    next_modal: u64,
    /// Shortcuts whose async trust lookup is currently in flight (`chord action`). Once a
    /// confirmation dialog opens, ownership moves to `ModalRole::ShortcutTrust(key)` on `modals`.
    shortcut_lookups: std::collections::HashSet<String>,
    /// Connections waiting to be asked about trusted X11 forwarding, oldest first. Questions are
    /// asked one at a time and only when no other dialog is open (see `pump_x11_asks`).
    x11_asks: std::collections::VecDeque<(crate::x11::AskRequest, gpui::WeakEntity<SshView>)>,
    /// Connections waiting to be asked about SSH agent forwarding, oldest first.
    agent_fwd_asks:
        std::collections::VecDeque<(crate::agent_fwd::AskRequest, gpui::WeakEntity<SshView>)>,
    /// The shortcut key that is held down, to tell a repeat from a new press (`actions::KeyRepeat`).
    key_repeat: crate::actions::KeyRepeat,
    /// A one-shot focus request, consumed by `sync_focus` (the only mover of focus).
    intent: Option<Intent>,
    /// A post-frame focus check is scheduled.
    focus_check_pending: bool,
    palette_prev: Option<FocusHandle>,
    /// Which content layer the user last put the keyboard in (ui/focus.rs `Home`). Set by presses,
    /// drops and keyboard moves through `set_key_home`; gpui focus follows it, never decides it.
    key_home: Home,
    /// A drag of Files rows or of OS files is in flight over this window (set while it moves,
    /// cleared by the next press or by the drop). Only such a drop moves the keyboard home.
    files_drag: bool,
    /// What each open dialog saved when it opened; closing one hands the keyboard back by id.
    modal_focus: crate::ui::focus::SavedFocus<crate::ui::focus::SavedPlace<FocusHandle>>,
    palette_view: Option<(Entity<CommandPalette>, Subscription)>,
    toolbar_editor: Option<(Entity<crate::toolbar_editor::ToolbarEditor>, Subscription)>,
    /// Toolbar writes, one at a time in the order asked (`Root::commit_toolbar`).
    toolbar_commits: crate::edit_merge::Serial<toolbar::ToolbarCommit>,
    /// The customize editor whose Done is being saved.
    toolbar_saving: Option<gpui::EntityId>,
    known_bookmarks: std::collections::HashSet<String>,
    known_quick_commands: std::collections::HashSet<String>,
    /// The one root-owned context menu open at a time (terminal, tab strip, shell picker, files, or toolbar).
    active_menu: Option<ActiveMenu>,
    /// Timestamp + cursor position when `ShellMenu` was dismissed by an outside click, so
    /// clicking the `▾` toggle while open closes it instead of immediately reopening on mouse-up.
    shell_menu_dismissed: Option<(Instant, gpui::Point<gpui::Pixels>)>,
    /// Discovered local shells (loaded off the UI thread; never blocks render).
    discovered_shells: Vec<nekoterm_core::shell::ShellProfile>,
    shells_refreshed_at: Option<Instant>,
    shells_discovering: bool,
    shells_gen: u64,
    /// The tab strip's scroll, so the active tab can be brought into view (`reveal_active_tab`).
    tab_scroll: gpui::ScrollHandle,
    /// Tab strip overflow state as last laid out, and whether overflow just turned on and needs
    /// one layout pass before `reveal_active_tab` measures the shrunk strip.
    tab_overflow: bool,
    tab_overflow_settling: bool,
    /// The tab strip last drawn for: (active tab id, active tab index, tab count). A change means:
    /// reveal the active tab.
    tab_seen: (u64, usize, usize),
    /// Frames left to try bringing the active tab into view (its bounds may be a frame away).
    tab_reveal: u8,
    /// The panes of the shown tab that had a header strip when last drawn; a change means their
    /// sizes must be applied again (`layout_view`).
    headed: Vec<PaneId>,
    /// While a tab is dragged: either the strip slot or the terminal dock zone the pointer is over
    /// (`root/tab_menu.rs`, `ui/dock.rs`), never both at once.
    tab_drag_hover: Option<tab_menu::TabDragHover>,
    /// While a pane header is dragged: hovered tab, `+`, or 5-zone pane target (`root/tab_menu.rs`).
    pane_drag_hover: Option<tab_menu::PaneDragHover>,
    /// Live `PaneDrag` started from a pane header or floating grip in this window.
    active_pane_drag: Option<PaneId>,
    /// Active move or resize session for a floating pane (`ui/floating.rs`).
    float_drag: Option<FloatDragSession>,
    /// In-window snap target previewed while dragging a floating pane near an edge or corner.
    snap_preview: Option<(PaneId, SnapZone)>,
    /// Live `TabDrag` item currently active in this window (`on_drag_move::<TabDrag>`), used on
    /// release outside strip/dock bounds to trigger tear-off or cross-window attachment.
    active_tab_drag: Option<crate::ui::tab_drag::TabDrag>,
    /// Live tear-off badge shown on `TabGhost`.
    tab_tear_off_hint: Rc<Cell<bool>>,
    quick: Option<(Entity<QuickConnect>, Vec<Subscription>)>,
    toasts: Entity<ToastHost>,
    pending: PendingQueue,
    /// The in-memory profile is in use: nothing is saved (a banner says so).
    temporary: bool,
    /// The profile was used before this start (settings or bookmarks existed): with an older
    /// stored version, or none, this decides whether the What's new tab opens (`whats_new`).
    profile_existed: bool,
    /// Tabs saved before an in-app update restart, taken from `Opened`.
    pending_restore: (Option<std::path::PathBuf>, crate::update::restore::Taken),
    /// Cached saved layouts for the `+` new-tab menu and startup layout lookup.
    layouts: Vec<nekoterm_store::layouts::SavedLayout>,
    /// True once `open_initial` has run so debounced session saves never overwrite startup state
    /// before it is read.
    startup_restored: bool,
    session_save_gen: u64,
    sync_check_task: Option<Task<()>>,
    /// The one-time shell integration hint's checks (`shell_hint`); ends once it is shown.
    shell_hint_task: Option<Task<()>>,
    sync_check_gen: u64,
    /// Shared update controller (`AppRuntime`).
    update: Entity<crate::update::UpdateController>,
    /// The details dialog while it is open (gone from here once it is closed).
    update_dialog: Option<gpui::WeakEntity<crate::update::dialog::UpdateDialog>>,
    /// The Transfers view of the left panel while the panel shows it (made on first show,
    /// dropped when it is not shown any more so its store subscription goes).
    transfers_panel: Option<Entity<crate::transfers_panel::TransfersPanel>>,
    _transfers_panel_sub: Option<Subscription>,
    /// History's chip and rows drawn, kept while the panel above is dropped and made again.
    history_view: std::rc::Rc<std::cell::Cell<crate::transfers_view::HistoryView>>,
    /// The transfer strips under the docked lists and what they hold (`root/strip.rs`).
    strips: strip::Strips,
    /// The half holding the Transfers view was folded to a bar at the last draw.
    transfers_folded: bool,
    /// Persisted SFTP ledger rows waiting for a host's docked Files view to attach after Resume.
    pending_ledger_resumes: PendingLedgerResumes,
    /// True once this window has started closing (non-last window close or app-wide quit).
    closing_window: bool,
    /// True after initial window creation/maximize/reparenting settles so `observe_window_bounds`
    /// does not persist transient creation geometry.
    bounds_settled: bool,
    bounds_settle_task: Option<Task<()>>,
    bounds_save_task: Option<Task<()>>,
    _subs: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
    _sidebar_sub: Option<Subscription>,
    _quick_drawer_sub: Option<Subscription>,
    /// File browsers in this window that were closed with transfers running: forwarded to
    /// `window_hub` on non-last window close or drained on app quit.
    cleanups: Vec<futures::channel::oneshot::Receiver<bool>>,
    #[cfg(feature = "test-hooks")]
    e2e_window_ready: bool,
    #[cfg(feature = "test-hooks")]
    e2e_sidebar_ready: bool,
}

/// The short name of the shell a plain local tab starts (`tab_label::shell_short_name`): the
/// configured default shell, else the system's.
fn shell_name(settings: &AppSettings) -> String {
    let configured = settings
        .default_shell
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let exec = configured.map_or_else(nekoterm_core::default_shell, str::to_string);
    crate::tab_label::shell_short_name(&exec)
}

/// Open the store and load what the UI needs at startup. Runs on its own thread.
fn open_store() -> Result<Opened, OpenFailure> {
    let dir = nekoterm_store::default_data_dir().map_err(|e| OpenFailure {
        path: std::path::PathBuf::new(),
        message: e.to_string(),
        newer_version: false,
    })?;
    let path = dir.join(nekoterm_store::store::DB_FILE_NAME);
    let store = Store::open_in_dir(&dir).map_err(|e| OpenFailure {
        path: path.clone(),
        newer_version: matches!(e, nekoterm_store::Error::SchemaTooNew { .. }),
        message: app::describe_store_error(&e),
    })?;
    // Mark any transfers left Active/Paused before an earlier crash or restart as Interrupted.
    let _ = store.mark_interrupted_transfers();
    let sftp_resume_key = store.sftp_resume_key().ok();
    let mut o = load_opened(store, &path)?;
    o.sftp_resume_key = sftp_resume_key;
    // The machine-local key of the shortcut confirmations. Without a writable data directory a
    // key for this run only is used: confirmations then never carry over (the user is asked again).
    o.trust_key = Arc::new(
        binding_trust::TrustKey::load_or_create(&dir).unwrap_or_else(|e| {
            eprintln!("nekoterm: the shortcut confirmation key could not be stored: {e}");
            binding_trust::TrustKey::ephemeral()
        }),
    );
    o.restore = (
        Some(dir.clone()),
        crate::update::restore::peek(&dir, crate::update::now_secs(), env!("CARGO_PKG_VERSION")),
    );
    Ok(o)
}

/// The temporary profile: an in-memory store. Its secrets must never reach the real OS
/// keychain, so the encrypted vault (which then lives in memory too) is forced.
pub(crate) fn open_temporary() -> Result<Opened, String> {
    let store = Store::open_in_memory().map_err(|e| e.to_string())?;
    store
        .update_settings(|s| {
            s.secret_backend = nekoterm_store::settings::SecretBackendChoice::Vault
        })
        .map_err(|e| e.to_string())?;
    load_opened(store, std::path::Path::new("(memory)")).map_err(|f| f.message)
}

pub(crate) type StoreRx = futures::channel::oneshot::Receiver<Result<Opened, OpenFailure>>;

pub(crate) fn spawn_store_open_public() -> std::io::Result<StoreRx> {
    spawn_store_open()
}

fn spawn_store_open() -> std::io::Result<StoreRx> {
    let (tx, rx) = futures::channel::oneshot::channel();
    std::thread::Builder::new()
        .name("store-open".into())
        .spawn(move || {
            let _ = tx.send(open_store());
        })?;
    Ok(rx)
}

static PREFETCHED_STORE: std::sync::Mutex<Option<StoreRx>> = std::sync::Mutex::new(None);

/// Start opening the store now, on its own thread, so the open runs while the window is being
/// created and the start-up tab (which waits for the settings) is not delayed by it. Call once,
/// early in `main`; `AppRuntime` picks the result up. If the thread cannot start, it tries again.
pub fn prefetch_store() {
    if let (Ok(rx), Ok(mut g)) = (spawn_store_open(), PREFETCHED_STORE.lock()) {
        *g = Some(rx);
    }
}

pub(crate) fn take_prefetched_store() -> Option<StoreRx> {
    PREFETCHED_STORE.lock().ok().and_then(|mut g| g.take())
}

/// Convert a single-instance handoff request into `Initial` tabs (for `--new-window`).
pub(crate) fn initial_from_handoff(req: crate::single_instance::Request) -> Vec<Initial> {
    let mut initial: Vec<Initial> = req
        .ssh
        .into_iter()
        .map(|s| Initial::Ssh(s.into()))
        .collect();
    for text in req.stream {
        if let Some(Ok(plan)) = crate::streams::quick::parse(&text) {
            initial.push(Initial::Stream(Box::new(plan)));
        }
    }
    initial.extend(req.open.into_iter().map(Initial::Open));
    initial
}

/// Prefetch the first shell only on Windows. The shell starts at a guessed grid and is resized
/// once the window size is known. ConPTY repaints on a resize, so that is invisible there; on Unix
/// whatever the shell wrote before the resize (a zsh `PROMPT_SP` line, right prompts, a MOTD)
/// would stay in the grid at the wrong width.
const SHELL_PREFETCH: bool = cfg!(windows);

/// How long the first tab waits for a prefetch that is still starting. A fresh spawn costs about
/// 80 ms on Windows, so waiting longer than that is never better than spawning again.
const PREFETCH_WAIT: Duration = Duration::from_millis(250);

/// Size the prefetched shell starts at; the tab resizes it once the real grid is known.
const PREFETCH_GRID: (u16, u16) = (80, 24);

type ShellRx = std::sync::mpsc::Receiver<Result<Connected, String>>;

static PREFETCHED_SHELL: std::sync::Mutex<Option<ShellRx>> = std::sync::Mutex::new(None);

/// Start the default shell now, on its own thread (shell discovery and the PTY spawn take about
/// 80 ms on Windows), while gpui starts. The first tab takes it if the loaded settings still ask
/// for the default shell (`prefetch_usable`); otherwise it is dropped, which kills it. Call once,
/// early in `main`, and only when no command-line request opens the first tab.
pub fn prefetch_shell() {
    if !SHELL_PREFETCH {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let started = std::thread::Builder::new()
        .name("shell-prefetch".into())
        .spawn(move || {
            // The very spec a plain new tab gets under default settings (see `prefetch_usable`).
            let spec = flow::local_spawn_spec(
                None,
                &AppSettings::default(),
                PREFETCH_GRID.0,
                PREFETCH_GRID.1,
            );
            let r = crate::session::LocalSession::spawn_spec(spec);
            match &r {
                Ok(_) => crate::stats::trace("shell-prefetched"),
                // Not fatal: the first tab spawns normally. Shown with NEKOTERM_PERF=1.
                Err(e) => crate::stats::trace(&format!("shell-prefetch-failed: {e}")),
            }
            // If nobody wants the result any more the send fails and dropping it kills the shell.
            let _ = tx.send(r);
        });
    if started.is_ok()
        && let Ok(mut g) = PREFETCHED_SHELL.lock()
    {
        *g = Some(rx);
    }
}

/// Take the prefetched shell, waiting for it if it is still starting (a fresh spawn would take
/// as long). `None` when there is none or it failed: the caller then spawns normally.
fn take_prefetched_shell() -> Option<Connected> {
    let rx = PREFETCHED_SHELL.lock().ok().and_then(|mut g| g.take())?;
    match rx.recv_timeout(PREFETCH_WAIT) {
        Ok(Ok(c)) => Some(c),
        // A failure was already reported by the prefetch thread.
        Ok(Err(_)) => None,
        Err(_) => {
            crate::stats::trace("shell-prefetch-timeout");
            None
        }
    }
}

/// Drop an unused prefetched shell (kills it); for the end of the app.
pub fn discard_prefetched_shell() {
    if let Some(rx) = PREFETCHED_SHELL.lock().ok().and_then(|mut g| g.take()) {
        drop(rx.try_recv());
    }
}

/// Can a shell started with the default profile serve a tab under these settings?
/// This must mirror `flow::local_spawn_spec(None, settings, ..)`: every setting that feeds the
/// spec there (shell, arguments, and any future one) must be checked here too; the test
/// `plain_local_spec_equals_the_default_shell_spec` pins the other half.
fn prefetch_usable(s: &AppSettings) -> bool {
    s.default_shell
        .as_deref()
        .is_none_or(|x| x.trim().is_empty())
        && s.default_shell_args.is_empty()
        && crate::inband_ui::enabled(s)
        && crate::tmux_ui::mode(s) == crate::tmux_ui::TmuxCcMode::Ask
}

/// The prefetched value if it is usable; otherwise it is dropped here and there is none.
fn hand_over<T>(prefetched: Option<T>, usable: bool) -> Option<T> {
    prefetched.filter(|_| usable)
}

fn load_opened(store: Store, path: &std::path::Path) -> Result<Opened, OpenFailure> {
    let fail = |e: nekoterm_store::Error| OpenFailure {
        path: path.to_path_buf(),
        message: app::describe_store_error(&e),
        newer_version: false,
    };
    let snap = store.load_startup_snapshot().map_err(fail)?;
    let profile_existed = snap.profile_existed;
    let mut settings = snap.settings;
    // Confirmation records of shortcuts that are gone (or made under the old fingerprint) go now,
    // not only when Settings next writes the list.
    if binding_trust::apply(&mut settings.clone(), &[]) {
        store
            .update_settings(|st| {
                binding_trust::apply(st, &[]);
            })
            .map_err(fail)?;
        settings = store.settings().map_err(fail)?;
    }
    // One-time: a window effect stored by an earlier build keeps its see-through look.
    // A failed write is not worth refusing to open for: the migrated values are used for this run
    // and the write is tried again at the next start.
    let mut migrated = settings.clone();
    if crate::bg_effect::migrate_legacy(&mut migrated) {
        let written = store.update_settings(|st| {
            crate::bg_effect::migrate_legacy(st);
        });
        match written.and_then(|_| store.settings()) {
            Ok(s) => settings = s,
            Err(e) => {
                eprintln!(
                    "nekoterm: could not store the appearance migration: {}",
                    app::describe_store_error(&e)
                );
                settings = migrated;
            }
        }
    }
    let layouts = store.list_layouts().map_err(fail)?;
    Ok(Opened {
        store,
        settings,
        themes: snap.themes,
        profiles: snap.profiles,
        layouts,
        trust_key: Arc::new(binding_trust::TrustKey::ephemeral()),
        sftp_resume_key: None,
        profile_existed,
        restore: (None, crate::update::restore::Taken::NoFile),
    })
}

impl Root {
    #[cfg(all(test, not(windows)))]
    fn new_ready_for_test(window: &mut Window, cx: &mut Context<Self>) -> Root {
        Self::new_for_test(window, cx)
    }

    #[cfg(all(test, not(windows)))]
    fn new_in_memory_for_test(store: Store, window: &mut Window, cx: &mut Context<Self>) -> Root {
        let settings = store.settings().unwrap_or_default();
        let themes = store
            .list_themes()
            .unwrap_or_else(|_| nekoterm_store::theme::builtin_themes());
        let profiles = store.list_profiles().unwrap_or_default();
        let layouts = store.list_layouts().unwrap_or_default();
        let sftp_resume_key = store.sftp_resume_key().ok();
        crate::window_hub::ensure_runtime(cx);
        crate::window_hub::on_store_opened(
            Ok(Opened {
                store,
                settings,
                themes,
                profiles,
                layouts,
                trust_key: Arc::new(binding_trust::TrustKey::ephemeral()),
                sftp_resume_key,
                profile_existed: true,
                restore: (None, crate::update::restore::Taken::NoFile),
            }),
            cx,
        );
        let mut root = Self::new(window, cx, Vec::new(), true);
        root.initial = None;
        root.sidebar_visible = false;
        root
    }

    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        initial: Vec<Initial>,
        custom_titlebar: bool,
    ) -> Root {
        let mut root = Self::new_shell_init(window, cx, custom_titlebar);
        root.refresh_shells(cx);
        let phase = cx
            .global::<crate::window_hub::AppRuntime>()
            .store_phase
            .clone();
        match phase {
            crate::window_hub::StorePhase::Opening => {
                root.initial = Some(initial);
            }
            crate::window_hub::StorePhase::Ready { .. } => {
                root.initial = Some(initial);
                root.on_runtime_store_ready(window, cx);
            }
            crate::window_hub::StorePhase::Failed(f) => {
                root.initial = Some(initial);
                root.on_runtime_store_failed(f, window, cx);
            }
        }
        root
    }

    pub(crate) fn new_with_detached(
        window: &mut Window,
        cx: &mut Context<Self>,
        bundle: crate::window_hub::TabTransferBundle,
        custom_titlebar: bool,
    ) -> Root {
        let mut root = Self::new_shell_init(window, cx, custom_titlebar);
        root.refresh_shells(cx);
        let phase = cx
            .global::<crate::window_hub::AppRuntime>()
            .store_phase
            .clone();
        match phase {
            crate::window_hub::StorePhase::Opening => {}
            crate::window_hub::StorePhase::Ready { .. } => {
                root.apply_runtime_store_ready(window, cx);
            }
            crate::window_hub::StorePhase::Failed(f) => {
                root.phase = Phase::Failed(f);
            }
        }
        root.startup_restored = true;
        let _ = root.adopt_detached_tab(bundle, None, None, window, cx);
        root
    }

    fn new_shell_init(window: &mut Window, cx: &mut Context<Self>, custom_titlebar: bool) -> Root {
        crate::window_hub::ensure_runtime(cx);
        let (settings, themes, profiles, keymap, palette, update) = {
            let rt = cx.global::<crate::window_hub::AppRuntime>();
            (
                rt.settings.clone(),
                rt.themes.clone(),
                rt.profiles.clone(),
                rt.keymap.clone(),
                rt.palette,
                rt.update
                    .clone()
                    .expect("AppRuntime initializes UpdateController"),
            )
        };
        KeyboardGate::set(window, cx, Layer::Terminal);
        if crate::window_hub::window_count(cx) == 0 || window.is_window_active() {
            let vp = window.viewport_size();
            cx.set_global(ContentArea(gpui::size(
                vp.width - px(DEFAULT_SIDEBAR_WIDTH),
                vp.height - px(TAB_BAR_HEIGHT),
            )));
        }
        // The window's close button closes only this window (or asks to quit if it is the last).
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = weak.update(cx, |r, cx| r.request_close_window(window, cx));
            false
        });

        let sidebar = cx.new(|cx| Sidebar::new(window, cx));
        let ai_panel = cx.new(|cx| crate::ai_panel::AiPanel::new(window, cx));
        let widgets_panel = cx.new(|cx| crate::widgets_panel::WidgetsPanel::new(window, cx));
        let quick_drawer = cx.new(|cx| crate::quick_drawer::QuickDrawer::new(window, cx));
        let toasts = cx.new(|_| ToastHost::new(palette));
        if crate::window_hub::window_count(cx) == 0 || window.is_window_active() {
            cx.set_global(app::ToastHostGlobal(toasts.downgrade()));
        }
        let window_id = window.window_handle().window_id();
        let fleet_diff_panel =
            cx.new(|cx| crate::fleet_diff_panel::FleetDiffPanel::new(window_id, cx));
        // The window's gate goes with it (ui/focus.rs `WindowGates`).
        cx.on_release(move |_, cx| crate::ui::focus::WindowGates::forget(window_id, cx))
            .detach();
        let mut root = Root {
            window_id,
            ws: Workspace::default(),
            quick_saves: crate::quick_save::Tracker::default(),
            external: external::ExternalQueue::default(),
            only_dir_initial: false,
            phase: Phase::Opening,
            initial: None,
            settings,
            window: look::WindowLook::SOLID,
            bg_cache: Default::default(),
            has_active_bg_images: false,
            image_watch_task: None,
            backdrop_failure: None,
            backdrop_failed_for: None,
            themes,
            theme_cache: HashMap::new(),
            terminal_see_through: false,
            profiles,
            look_gen: 0,
            seen_tree_gen: 0,
            mark_cache: Default::default(),
            last_env: Default::default(),
            label_cache: Default::default(),
            preview: None,
            theme_edits: None,
            edits_cache: HashMap::new(),
            palette,
            keymap,
            custom_titlebar,
            sidebar: sidebar.clone(),
            quick_drawer: quick_drawer.clone(),
            quick_drawer_prev_mode: Default::default(),
            quick_drawer_opened_sidebar: false,
            files_reveal_opened_sidebar: false,
            sidebar_visible: true,
            sidebar_pref: true,
            sidebar_forced: false,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            right_width: DEFAULT_SIDEBAR_WIDTH,
            bottom_height: crate::left_panel::BOTTOM_DEFAULT_H,
            bottom_drawn: true,
            bottom_written_gen: None,
            bottom_pending_writes: 0,
            ai_panel: ai_panel.clone(),
            ai_panel_visible: false,
            widgets_panel: widgets_panel.clone(),
            widgets_panel_visible: false,
            fleet_diff_panel: fleet_diff_panel.clone(),
            fleet_diff_visible: false,
            fleet_diff_height: crate::fleet_diff_panel::DEFAULT_HEIGHT,
            tmux_gateways: HashMap::new(),
            tmux_virtual_panes: HashMap::new(),
            tmux_virtual_tabs: HashMap::new(),
            panel: Default::default(),
            docks: Vec::new(),
            dock_opening: HashMap::new(),
            pending_drop_uploads: HashMap::new(),
            panel_saved: Default::default(),
            view_last: Default::default(),
            rail_drag: None,
            rail: Default::default(),
            rail_grip: false,
            zone_bands: Default::default(),
            widened: Default::default(),
            widths_for: None,
            follow_terminal: false,
            follow_pending_writes: 0,
            follow_written_gen: None,
            follow_hosts: HashMap::new(),
            follow_seen: HashMap::new(),
            places: Default::default(),
            local: None,
            left_stack: Rc::new(Cell::new(None)),
            files_stack: Rc::new(Cell::new(None)),
            right_stack: Rc::new(Cell::new(None)),
            bottom_stack: Rc::new(Cell::new(None)),
            files_active: Default::default(),
            prefer_bookmarks: false,
            panel_loaded: false,
            panel_written_gen: 0,
            panel_pending_writes: 0,
            focus_seen: None,
            last_plan: Rc::new(Cell::new(None)),
            right_last_plan: Rc::new(Cell::new(None)),
            bottom_last_plan: Rc::new(Cell::new(None)),
            remote_extra: 0.0,
            remote_side: Rc::new(Cell::new(None)),
            local_strip: Rc::new(Cell::new(None)),
            sidebar_h_seen: 0.0,
            sidebar_menu_seen: false,
            split_focus: cx.focus_handle(),
            measured: Rc::new(Cell::new(None)),
            measured_toolbar_height: Rc::new(Cell::new(None)),
            asked_in_window: None,
            modals: Vec::new(),
            layers_seen: 0,
            next_modal: 1,
            shortcut_lookups: std::collections::HashSet::new(),
            x11_asks: std::collections::VecDeque::new(),
            agent_fwd_asks: std::collections::VecDeque::new(),
            key_repeat: crate::actions::KeyRepeat::default(),
            intent: None,
            focus_check_pending: false,
            palette_prev: None,
            key_home: Home::Panes,
            files_drag: false,
            modal_focus: Default::default(),
            palette_view: None,
            toolbar_editor: None,
            toolbar_commits: Default::default(),
            toolbar_saving: None,
            known_bookmarks: std::collections::HashSet::new(),
            known_quick_commands: std::collections::HashSet::new(),
            active_menu: None,
            shell_menu_dismissed: None,
            discovered_shells: Vec::new(),
            shells_refreshed_at: None,
            shells_discovering: false,
            shells_gen: 0,
            tab_scroll: gpui::ScrollHandle::new(),
            tab_overflow: false,
            tab_overflow_settling: false,
            tab_seen: (0, 0, 0),
            tab_reveal: 0,
            headed: Vec::new(),
            tab_drag_hover: None,
            pane_drag_hover: None,
            active_pane_drag: None,
            float_drag: None,
            snap_preview: None,
            active_tab_drag: None,
            tab_tear_off_hint: Rc::new(Cell::new(false)),
            quick: None,
            toasts,
            pending: PendingQueue::default(),
            temporary: false,
            profile_existed: false,
            pending_restore: (None, crate::update::restore::Taken::NoFile),
            layouts: Vec::new(),
            startup_restored: false,
            session_save_gen: 0,
            update: update.clone(),
            update_dialog: None,
            transfers_panel: None,
            _transfers_panel_sub: None,
            history_view: Default::default(),
            strips: strip::Strips::new(cx),
            transfers_folded: false,
            pending_ledger_resumes: PendingLedgerResumes::default(),
            sync_check_task: None,
            shell_hint_task: None,
            sync_check_gen: 0,
            closing_window: false,
            bounds_settled: false,
            bounds_settle_task: None,
            bounds_save_task: None,
            _subs: Vec::new(),
            _tasks: Vec::new(),
            _sidebar_sub: None,
            _quick_drawer_sub: None,
            cleanups: Vec::new(),
            #[cfg(feature = "test-hooks")]
            e2e_window_ready: false,
            #[cfg(feature = "test-hooks")]
            e2e_sidebar_ready: false,
        };
        crate::window_hub::register_window(window, cx.weak_entity(), cx);
        // A tree that loads or changes redraws the marks that depend on it; a sidebar context
        // menu opening or closing refreshes `KeyboardGate` immediately via `sync_focus`.
        root._subs
            .push(cx.observe_in(&sidebar, window, |this, sb, window, cx| {
                let s = sb.read(cx);
                let g = s.tree_gen();
                // The bookmark half of the left panel is sized from the list's content: a list that
                // grew or shrank (Recent folded, a search) plans the panel again.
                let h = s.content_height();
                let menu = s.menu_open();
                let menu_changed = menu != this.sidebar_menu_seen;
                let tree_changed = g != this.seen_tree_gen;
                if tree_changed || (h - this.sidebar_h_seen).abs() > 0.5 || menu_changed {
                    this.seen_tree_gen = g;
                    this.sidebar_h_seen = h;
                    this.sidebar_menu_seen = menu;
                    if tree_changed {
                        this.sync_prod_firewalls(cx);
                        this.sync_files_prod_locks(cx);
                        this.check_broadcast_prod_mix(cx);
                    }
                    if menu_changed {
                        this.sync_focus(window, cx);
                    }
                    cx.notify();
                }
            }));
        root._subs.push(cx.subscribe_in(
            &root.toasts,
            window,
            |this, _t, ev: &crate::ui::toast::ToastEvent, window, cx| match ev {
                crate::ui::toast::ToastEvent::Action { label, .. }
                    if label == crate::sync_auto::OPEN_SYNC_ACTION =>
                {
                    this.open_dialog(DialogKind::Sync, window, cx);
                }
                crate::ui::toast::ToastEvent::Action { label, .. }
                    if label == crate::shell_hint::ACTION =>
                {
                    this.open_dialog(DialogKind::ShellSetup, window, cx);
                }
                _ => {}
            },
        ));
        root._subs
            .push(cx.observe_global::<crate::sync_auto::SyncAutoGlobal>(|_this, cx| cx.notify()));
        root._sidebar_sub = Some(cx.subscribe_in(
            &sidebar,
            window,
            |this, _s, req: &AppRequest, window, cx| {
                this.handle_request(req.clone(), None, window, cx)
            },
        ));
        root._subs.push(cx.subscribe_in(
            &ai_panel,
            window,
            |this, _p, ev: &crate::ai_panel::AiPanelEvent, window, cx| {
                this.on_ai_panel_event(ev.clone(), window, cx)
            },
        ));
        root._subs.push(cx.subscribe_in(
            &widgets_panel,
            window,
            |this, _p, ev: &crate::widgets_panel::WidgetsPanelEvent, window, cx| {
                this.on_widgets_panel_event(ev.clone(), window, cx)
            },
        ));
        root._subs.push(cx.subscribe_in(
            &fleet_diff_panel,
            window,
            |this, _p, ev: &crate::fleet_diff_panel::FleetDiffPanelEvent, window, cx| {
                this.on_fleet_diff_panel_event(ev.clone(), window, cx)
            },
        ));
        root._quick_drawer_sub = Some(cx.subscribe_in(
            &quick_drawer,
            window,
            |this, _q, req: &AppRequest, window, cx| {
                this.handle_request(req.clone(), None, window, cx)
            },
        ));
        // The update mark in the tab bar follows the shared controller.
        root._subs
            .push(cx.observe(&update, |_this, _u, cx| cx.notify()));
        // Every tab, shown or hidden, follows the window size. The left panel follows it too, at
        // once: a window widened past the narrow limit shows the panel again (in an on-screen pass
        // on Windows the check in `render` alone left it hidden; the cause was not found there).
        root._subs
            .push(cx.observe_window_bounds(window, |this, window, cx| {
                crate::window_hub::update_window_bounds(window, cx);
                this.schedule_main_bounds_save(window, cx);
                this.apply_sidebar_shown(window, cx);
                this.resize_all(window, cx)
            }));
        root._subs
            .push(cx.observe_window_appearance(window, |_, _, cx| cx.notify()));
        root._subs
            .push(cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    crate::window_hub::note_window_activated(window, cx);
                    crate::window_hub::touch_activity(cx);
                    this.sync_window_globals(window, cx);
                    this.sync_focus(window, cx);
                    cx.notify();
                } else {
                    // Any key release while another window is active will not arrive here.
                    this.key_repeat.clear();
                    let mut changed = false;
                    let owns_drag = this.owns_active_drag(window, cx);
                    let over_other_window = if owns_drag && this.active_tab_drag.is_some() {
                        // Cancel stale tab drags (e.g. Alt-Tab mid-drag) unless the pointer is
                        // actively over another NekoTerm window waiting to receive the drop.
                        let pos = window.mouse_position();
                        let vp = window.viewport_size();
                        let in_win = crate::ui::tab_drag::in_window_bounds(
                            f32::from(pos.x),
                            f32::from(pos.y),
                            f32::from(vp.width),
                            f32::from(vp.height),
                        );
                        let win_bounds = window.bounds();
                        let global_pt =
                            gpui::point(win_bounds.origin.x + pos.x, win_bounds.origin.y + pos.y);
                        !in_win
                            && crate::window_hub::window_at_global_point(
                                global_pt,
                                this.window_id,
                                cx,
                            )
                            .is_some()
                    } else {
                        false
                    };
                    if !over_other_window {
                        if owns_drag {
                            cx.stop_active_drag(window);
                            clear_drag_owner_if_owned(this.window_id, cx);
                            changed = true;
                        }
                        if this.active_tab_drag.take().is_some() {
                            changed = true;
                        }
                        if this.tab_tear_off_hint.get() {
                            this.tab_tear_off_hint.set(false);
                            changed = true;
                        }
                    }
                    if !cx.has_active_drag() {
                        clear_drag_owner_if_owned(this.window_id, cx);
                    }
                    if this.tab_drag_hover.take().is_some() {
                        changed = true;
                    }
                    if this.pane_drag_hover.take().is_some() {
                        changed = true;
                    }
                    if this.active_pane_drag.take().is_some() {
                        changed = true;
                    }
                    if this.float_drag.take().is_some() {
                        changed = true;
                    }
                    if this.snap_preview.take().is_some() {
                        changed = true;
                    }
                    if let Some((ed, _)) = &this.toolbar_editor {
                        ed.update(cx, |ed, cx| ed.set_drag_hover(None, cx));
                    }
                    // Alt-Tab while a sidebar context menu is open: dismiss it here rather than
                    // polling `is_window_active()` on every frame (under Xvfb with no WM a window
                    // can receive clicks before any FocusIn arrives).
                    if this.sidebar.update(cx, |s, cx| {
                        let closed = s.dismiss_menu();
                        if closed {
                            cx.notify();
                        }
                        closed
                    }) {
                        this.sidebar_menu_seen = false;
                        this.sync_focus(window, cx);
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                }
            }));
        root.shell_hint_task = Some(Self::start_shell_hint(cx));
        root.bounds_settle_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            let _ = this.update_in(cx, |root, window, cx| {
                root.bounds_settled = true;
                if !root.closing_window
                    && !root.temporary
                    && !app::is_temporary(cx)
                    && !crate::window_hub::is_quitting(cx)
                    && let Some(captured) = crate::main_bounds::capture_window(window)
                {
                    crate::window_hub::cache_live_main_bounds(root.window_id, captured, cx);
                }
            });
        }));
        root
    }

    pub(crate) fn bounds_settled(&self) -> bool {
        self.bounds_settled
    }

    fn schedule_main_bounds_save(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.bounds_settled
            || self.closing_window
            || self.temporary
            || app::is_temporary(cx)
            || crate::window_hub::is_quitting(cx)
        {
            return;
        }
        let Some(captured) = crate::main_bounds::capture_window(window) else {
            return;
        };
        crate::window_hub::cache_live_main_bounds(self.window_id, captured, cx);
        self.bounds_save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(600))
                .await;
            let _ = this.update(cx, |root, cx| {
                if root.closing_window
                    || root.temporary
                    || app::is_temporary(cx)
                    || crate::window_hub::is_quitting(cx)
                {
                    return;
                }
                crate::window_hub::save_main_bounds_debounced(captured, cx);
            });
        }));
    }

    /// The checks of the one-time shell integration hint (`shell_hint`): the first one a while
    /// after the window opened, then every `POLL` until the hint was shown (here or in another
    /// window) or can never be.
    fn start_shell_hint(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut candidate = None;
            let mut checks = 0u32;
            cx.background_executor()
                .timer(crate::shell_hint::FIRST_CHECK)
                .await;
            loop {
                let go_on = this
                    .update(cx, |root, cx| {
                        root.shell_hint_check(&mut candidate, &mut checks, cx)
                    })
                    .unwrap_or(false);
                if !go_on {
                    break;
                }
                cx.background_executor()
                    .timer(crate::shell_hint::POLL)
                    .await;
            }
        })
    }

    /// One check of the shell integration hint; false when no more checks are needed.
    fn shell_hint_check(
        &mut self,
        candidate: &mut Option<PaneId>,
        checks: &mut u32,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::shell_hint::{Gate, Look, Step};
        use std::sync::atomic::{AtomicBool, Ordering};
        /// Shown by a window of this process (the settings write may not have landed yet).
        static SHOWN_HERE: AtomicBool = AtomicBool::new(false);
        let active = self.ws.active_pane().map(|(id, p)| match &p.view {
            Pane::Local(v) => {
                let v = v.read(cx);
                Look {
                    id,
                    local: true,
                    live: v.session_live(),
                    marks: v.shell_integration_seen(),
                }
            }
            _ => Look {
                id,
                local: false,
                live: false,
                marks: false,
            },
        });
        *checks += 1;
        // The setup dialog offers bash, zsh, fish and PowerShell, for the default shell.
        let helpable =
            crate::shell_ui::ShellKind::of_path(&nekoterm_core::default_shell()).is_some();
        let seen_here = self.ws.panes().any(|(_, p)| match &p.view {
            Pane::Local(v) => v.read(cx).shell_integration_seen(),
            _ => false,
        });
        let gate = if !helpable
            || seen_here
            || *checks > crate::shell_hint::MAX_CHECKS
            || crate::shell_hint::off_by_env()
        {
            Gate::Done
        } else if !matches!(self.phase, Phase::Ready)
            || !self.modals.is_empty()
            || crate::window_hub::active_window_id(cx) != Some(self.window_id)
        {
            Gate::NotNow
        } else {
            Gate::Open
        };
        let already = crate::shell_hint::shown(&self.settings) || SHOWN_HERE.load(Ordering::SeqCst);
        match crate::shell_hint::step(already, self.temporary, gate, *candidate, active) {
            Step::Stop => false,
            Step::Wait { candidate: c } => {
                *candidate = c;
                true
            }
            Step::Show => {
                if SHOWN_HERE.swap(true, Ordering::SeqCst) {
                    return false;
                }
                self.toasts.update(cx, |t, cx| {
                    t.push_with_action_lasting(
                        ToastLevel::Info,
                        crate::shell_hint::TEXT.into(),
                        crate::shell_hint::ACTION.into(),
                        crate::shell_hint::SHOWN_FOR,
                        cx,
                    );
                });
                app::with_store(
                    cx,
                    |s| {
                        s.store()
                            .update_settings(crate::shell_hint::mark_shown)
                            .is_ok()
                    },
                    |r, done, cx| {
                        if done == Some(true) {
                            crate::shell_hint::mark_shown(std::sync::Arc::make_mut(
                                &mut r.settings,
                            ));
                            crate::window_hub::update_settings_optimistic(r.settings.clone(), cx);
                        }
                    },
                );
                false
            }
        }
    }

    /// Construct a `Root` backed by an in-memory store without touching disk, the OS keychain,
    /// or spawning a startup shell / background shell discovery.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn new_for_test(window: &mut Window, cx: &mut Context<Self>) -> Root {
        if cx.try_global::<Services>().is_none() {
            let store = Store::open_in_memory().expect("in-memory store");
            let services = Services::new(store);
            cx.set_global(services);
        }
        let mut root = Self::new_shell_init(window, cx, true);
        root.phase = Phase::Ready;
        root.temporary = true;
        root.sidebar_visible = false;
        root
    }

    /// Open what the command line (or a later launch for the same profile) asked for.
    fn open_requests(
        &mut self,
        initial: Vec<Initial>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for i in initial {
            match i {
                Initial::Stream(plan) => self.open_stream(*plan, window, cx),
                Initial::Open(o) => self.enqueue_open(o, window, cx),
                Initial::RestoredWindow(w) => self.restore_window_tabs(*w, window, cx),
                Initial::Ssh(args) => {
                    let s = app::settings(cx);
                    match SshStart::from_args_with(&args, Some(&s)) {
                        Ok(start) => self.open_ssh(
                            start,
                            SavedSecrets::default(),
                            Layers::default(),
                            None,
                            window,
                            cx,
                        ),
                        Err(e) => {
                            eprintln!("nekoterm: {e}");
                            self.open_quick_connect(
                                Some((crate::ssh_view::strip_target_password(&args.target), e)),
                                window,
                                cx,
                            );
                        }
                    }
                }
            }
        }
    }

    /// A second launch for this profile was handed to us (`single_instance`): raise the window
    /// and open what that launch asked for.
    pub fn on_handoff(
        &mut self,
        req: crate::single_instance::Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.activate_window();
        let mut initial: Vec<Initial> = req
            .ssh
            .into_iter()
            .map(|s| Initial::Ssh(s.into()))
            .collect();
        // Telnet and serial requests travel as their quick-connect text and are parsed (and
        // validated) here, like anything typed into the quick-connect box.
        for text in req.stream {
            match crate::streams::quick::parse(&text) {
                Some(Ok(plan)) => initial.push(Initial::Stream(Box::new(plan))),
                Some(Err(e)) => {
                    eprintln!("nekoterm: {e}");
                    self.open_quick_connect(Some((text, e)), window, cx);
                }
                None => {
                    let e = "not a telnet or serial address".to_string();
                    eprintln!("nekoterm: {e}");
                    self.open_quick_connect(Some((text, e)), window, cx);
                }
            }
        }
        self.open_requests(initial, window, cx);
        // Links, bookmarks and `--connect` targets: queued (the store may not be open yet).
        self.queue_handoff_opens(req.open, window, cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    // ------------------------------------------------------------ store & runtime sync

    pub(crate) fn on_runtime_store_failed(
        &mut self,
        f: OpenFailure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.phase = Phase::Failed(f);
        self.open_initial(window, cx);
        self.pump_external(window, cx);
        cx.notify();
    }

    fn apply_runtime_store_ready(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (profile_existed, temporary, settings, themes, profiles, layouts) = {
            let rt = cx.global::<crate::window_hub::AppRuntime>();
            let (profile_existed, temporary) = match rt.store_phase {
                crate::window_hub::StorePhase::Ready {
                    profile_existed,
                    temporary,
                } => (profile_existed, temporary),
                _ => (false, false),
            };
            (
                profile_existed,
                temporary,
                rt.settings.clone(),
                rt.themes.clone(),
                rt.profiles.clone(),
                rt.layouts.clone(),
            )
        };
        self.profile_existed = profile_existed;
        self.temporary = temporary;
        self.layouts = layouts;
        self.phase = Phase::Ready;
        self.apply_settings(settings, themes, profiles, None, window, cx);
        self.sidebar.update(cx, |s, cx| s.reload(cx));
        self.quick_drawer.update(cx, |q, cx| q.reload(cx));
        self.refresh_toolbar_refs(cx);
        self.reload_discovery_saved_marks(cx);
    }

    pub(crate) fn on_runtime_store_ready(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_runtime_store_ready(window, cx);
        self.open_initial(window, cx);
        self.pump_external(window, cx);
        self.finish_deferred_only_dir_fallback(window, cx);
    }

    pub(crate) fn on_global_reloaded(
        &mut self,
        accepted: bool,
        changed: bool,
        profile_change: Option<nekoterm_store::profiles::ProfileChange>,
        generation: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if accepted {
            let (settings, themes, profiles) = {
                let rt = cx.global::<crate::window_hub::AppRuntime>();
                (rt.settings.clone(), rt.themes.clone(), rt.profiles.clone())
            };
            if changed {
                self.apply_settings(settings, themes, profiles, generation, window, cx);
            } else {
                crate::mark_cache::assign_profiles(
                    &mut self.profiles,
                    &mut self.look_gen,
                    profiles,
                );
                cx.notify();
            }
        }
        if let Some(change) = profile_change {
            self.on_profile_change(change, window, cx);
        }
    }

    pub(crate) fn on_bookmarks_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_ledger_resumes.clear_all_bookmarks();
        self.sidebar.update(cx, |s, cx| s.reload(cx));
        self.quick_drawer.update(cx, |q, cx| q.reload(cx));
        self.reload_layouts(cx);
        self.reload_all_files_pins(cx);
        self.revalidate_offers(cx);
        self.refresh_tints(window, cx);
        self.refresh_toolbar_refs(cx);
        self.reload_discovery_saved_marks(cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// Reload the saved marks of an open host discovery dialog: on every bookmarks change and when
    /// the store becomes ready (a dialog opened before that found no store to load from).
    fn reload_discovery_saved_marks(&self, cx: &mut Context<Self>) {
        for m in &self.modals {
            if let Ok(d) = m
                .view
                .clone()
                .downcast::<crate::host_discovery_ui::HostDiscoveryDialog>()
            {
                d.update(cx, |d, cx| d.reload_saved(cx));
            }
        }
    }

    fn reload_all_files_pins(&self, cx: &mut Context<Self>) {
        for (_, p) in self.ws.panes() {
            if let Pane::Ssh(v) = &p.view
                && let Some(files) = v.read(cx).files_view()
            {
                files.update(cx, |f, cx| f.reload_pinned_paths(cx));
            }
        }
        for dock in &self.docks {
            if let Pane::Ssh(v) = &dock.state.view
                && let Some(files) = v.read(cx).files_view()
            {
                files.update(cx, |f, cx| f.reload_pinned_paths(cx));
            }
        }
    }

    pub(crate) fn on_layouts_changed(&mut self, cx: &mut Context<Self>) {
        self.reload_layouts(cx);
        self.sidebar.update(cx, |s, cx| s.reload(cx));
        for m in &self.modals {
            if m.role == ModalRole::Settings
                && let Ok(d) = m
                    .view
                    .clone()
                    .downcast::<crate::settings_ui::SettingsDialog>()
            {
                d.update(cx, |d, cx| d.reload_startup_layouts(cx));
            }
        }
        cx.notify();
    }

    pub(crate) fn reload_sidebar_only(&mut self, cx: &mut Context<Self>) {
        self.sidebar.update(cx, |s, cx| s.reload(cx));
        cx.notify();
    }

    pub(crate) fn on_vault_locked_global(&mut self, cx: &mut Context<Self>) {
        self.on_vault_locked(cx);
        cx.notify();
    }

    pub(crate) fn on_vault_unlocked_elsewhere(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.unlock_queue_modal().is_some() || !self.pending.is_empty() {
            self.start_pending(window, cx);
        }
        let fs: Vec<_> = self
            .modals
            .iter()
            .filter_map(|m| m.on_unlock.clone())
            .collect();
        for f in fs {
            window.defer(cx, move |w, cx| f(w, cx));
        }
        cx.notify();
    }

    /// Create the start-up tab(s): one per command-line request, opt-in startup restore (or one-time
    /// update restore), or one local shell. Runs once, after the store result is in place.
    fn open_initial(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_toolbar_refs(cx);
        let Some(initial) = self.initial.take() else {
            return;
        };
        // A start with a link, `--bookmark`, `--connect`, `--dir`, `ssh` ... opens what was asked
        // for instead of the default local shell (the shell was not prefetched either, see `main`).
        // A window of the last session is not a request: if none of its tabs open, the window
        // still gets a default tab below.
        let asked = initial
            .iter()
            .any(|i| !matches!(i, Initial::RestoredWindow(_)));
        let only_dirs = asked
            && initial
                .iter()
                .all(|i| matches!(i, Initial::Open(crate::deep_link::Open::Dir(_))));
        self.only_dir_initial = only_dirs && !self.services_ready();
        self.open_requests(initial, window, cx);
        // Only the very first startup window restores update-restart tabs / startup restore and
        // opens "What's new".
        let startup_restore = crate::window_hub::take_startup_restore(cx);
        let is_first_startup_window = startup_restore.is_some();
        let reopened_update = if let Some(restore) = startup_restore {
            self.pending_restore = restore;
            self.reopen_after_update(window, cx)
        } else {
            false
        };
        // Opt-in startup restore (D3): runs only on the first startup window when no CLI target
        // and no update-restore tabs opened.
        if is_first_startup_window && self.ws.is_empty() && !asked && !reopened_update {
            self.restore_on_startup(window, cx);
        }
        let whats_new = if is_first_startup_window {
            self.whats_new_for_start(cx)
        } else {
            None
        };
        let show_welcome = is_first_startup_window
            && whats_new.is_none()
            && self.welcome_for_start(asked, reopened_update, cx);
        // Always taken, so a prefetched shell the settings do not allow is killed right away.
        let prefetched = take_prefetched_shell();
        if Self::should_open_default_after_initial(
            self.ws.is_empty(),
            asked,
            only_dirs,
            self.services_ready(),
        ) {
            let usable = prefetch_usable(&self.settings);
            self.new_local_with(
                None,
                None,
                Layers::default(),
                None,
                hand_over(prefetched, usable),
                None,
                window,
                cx,
            );
        }
        // Last, so it is the tab in front: the notes of the version now running, or first-run welcome.
        if let Some(w) = whats_new {
            self.open_notice_tab(NoticeKind::WhatsNew(w), window, cx);
        } else if show_welcome {
            self.open_notice_tab(NoticeKind::Welcome, window, cx);
        }
        self.startup_restored = true;
    }

    /// Whether `open_initial` should open a fallback default local tab after processing `initial`.
    /// When `--dir` was the only startup request and failed (leaving `ws` empty while services are
    /// ready), the window still opens a default local tab rather than starting empty.
    fn should_open_default_after_initial(
        ws_empty: bool,
        asked: bool,
        only_dirs: bool,
        services_ready: bool,
    ) -> bool {
        ws_empty && (!asked || (only_dirs && services_ready))
    }

    /// Whether `on_runtime_store_ready` should open a fallback default local tab after a deferred
    /// cold-start `--dir` (held across `StorePhase::Failed`) failed once the store became ready.
    fn should_finish_deferred_only_dir(
        only_dir_initial: bool,
        ws_empty: bool,
        services_ready: bool,
        external_idle: bool,
    ) -> bool {
        only_dir_initial && ws_empty && services_ready && external_idle
    }

    fn finish_deferred_only_dir_fallback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if Self::should_finish_deferred_only_dir(
            self.only_dir_initial,
            self.ws.is_empty(),
            self.services_ready(),
            self.external.is_idle(),
        ) {
            self.only_dir_initial = false;
            let prefetched = take_prefetched_shell();
            let usable = prefetch_usable(&self.settings);
            self.new_local_with(
                None,
                None,
                Layers::default(),
                None,
                hand_over(prefetched, usable),
                None,
                window,
                cx,
            );
        } else if self.services_ready() && self.external.is_idle() {
            self.only_dir_initial = false;
        }
    }

    /// The one-time exception to "restore on start is opt-in" (docs/ui-design.md, D3): when the
    /// previous run quit to install an update from inside the app, it left a file
    /// (`update::restore`). If it is fresh and for exactly this version, and the setting is on, the
    /// tabs that were open come back. The file is peeked off-thread during `open_store` and
    /// deleted off-thread here once consumed, so it applies once and never vanishes if window
    /// creation fails. Nothing connects: a saved or quick connection becomes a Reconnect tab; a
    /// plain local shell starts fresh (it is no connection, holds no secret and asks nothing).
    /// Returns `true` if `update-restore.json` restored tabs.
    fn reopen_after_update(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        use crate::update::restore::{self, TabKind, Taken};
        let (dir, taken) = std::mem::replace(&mut self.pending_restore, (None, Taken::NoFile));
        // A temporary profile writes nothing and reads nothing; a store that did not open leaves
        // the file for the next start.
        if self.temporary || app::is_temporary(cx) || !matches!(self.phase, Phase::Ready) {
            return false;
        }
        if !matches!(taken, Taken::NoFile)
            && let Some(dir) = dir
        {
            cx.background_executor()
                .spawn(async move { restore::remove(&dir) })
                .detach();
        }
        let read = match taken {
            Taken::NoFile => return false,
            Taken::Rejected(why) => {
                eprintln!(
                    "nekoterm: update: the saved tabs from before a restart were ignored ({why:?})"
                );
                return false;
            }
            Taken::Found(s) => Ok(*s),
        };
        let tabs = restore::decide(read, self.settings.reopen_tabs_after_update);
        if tabs.is_empty() {
            return false;
        }
        eprintln!(
            "nekoterm: update: reopening {} tab(s) after the update",
            tabs.len()
        );
        for rec in tabs {
            match rec.kind {
                TabKind::Local => {
                    let before = self.ws.tabs.len();
                    self.new_local_with(
                        None,
                        None,
                        Layers::default(),
                        None,
                        None,
                        None,
                        window,
                        cx,
                    );
                    if let (Some(n), true) = (&rec.name, self.ws.tabs.len() > before)
                        && let Some(pane) = self.ws.tabs.last().map(|t| t.active)
                    {
                        self.name_tab_of_pane(pane, n, window, cx);
                    }
                }
                TabKind::Target { target } => {
                    let name = rec.name.clone();
                    let kind = NoticeKind::restored_target(target, rec.title.clone());
                    let pane = self.open_notice_tab(kind, window, cx);
                    if let (Some(n), Some(pane)) = (name, pane) {
                        self.name_tab_of_pane(pane, &n, window, cx);
                    }
                }
                _ => {
                    // The Reconnect tab carries the name; it moves to the tab that replaces it.
                    let name = rec.name.clone();
                    let pane = self.open_notice_tab(NoticeKind::Reconnect(rec), window, cx);
                    if let (Some(n), Some(pane)) = (name, pane) {
                        self.name_tab_of_pane(pane, &n, window, cx);
                    }
                }
            }
        }
        true
    }

    /// The What's new tab to open at this start, if any (`whats_new::should_show`); the version
    /// now running is remembered either way. Nothing for a temporary profile or a store that did
    /// not open.
    fn whats_new_for_start(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<crate::whats_new::WhatsNew> {
        if self.temporary || app::is_temporary(cx) || !matches!(self.phase, Phase::Ready) {
            return None;
        }
        let running = env!("CARGO_PKG_VERSION");
        let last = self.settings.last_run_version.as_deref();
        let w = crate::whats_new::for_start(last, running, self.profile_existed);
        if w.is_some() {
            eprintln!("nekoterm: whats-new: opening the notes for {running}");
        }
        if let Some(v) = crate::whats_new::version_to_store(last, running) {
            app::with_store(
                cx,
                move |s| {
                    let _ = s
                        .store()
                        .update_settings(|st| st.last_run_version = Some(v));
                },
                |_, _, _| {},
            );
        }
        w
    }

    /// Decide whether to open the first-run Welcome tab on this start, and record
    /// `ui.welcome_shown = true` when it fires so even dev builds show it at most once.
    fn welcome_for_start(
        &mut self,
        asked: bool,
        reopened_update: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let temp = self.temporary || app::is_temporary(cx);
        if temp || !matches!(self.phase, Phase::Ready) {
            return false;
        }
        let show = crate::welcome::should_show(crate::welcome::StartState {
            last_run_version: self.settings.last_run_version.as_deref(),
            profile_existed: self.profile_existed,
            welcome_shown: crate::welcome::welcome_shown(&self.settings),
            temporary: temp,
            asked_on_cli: asked,
            reopened_update,
            non_interactive: crate::window_hub::is_non_interactive(cx),
            suppressed_by_hook: crate::update::hooks::no_welcome(),
        });
        if show {
            std::sync::Arc::make_mut(&mut self.settings).extra.insert(
                crate::welcome::SETTING_KEY.to_string(),
                serde_json::Value::Bool(true),
            );
            app::with_store(
                cx,
                |s| {
                    let _ = s.store().update_settings(|st| {
                        st.extra.insert(
                            crate::welcome::SETTING_KEY.to_string(),
                            serde_json::Value::Bool(true),
                        );
                    });
                },
                |_, _, _| {},
            );
        }
        show
    }

    /// Build a `PaneState` for a `NoticeView` (used by `open_notice_tab`, layout placeholders, and
    /// restored sessions).
    fn build_notice_entry(
        &self,
        id: PaneId,
        kind: NoticeKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneState {
        let title = crate::notice_view::title_of(&kind);
        let view = cx.new(|cx| NoticeView::new(kind, cx));
        let pane = Pane::Notice(view);
        let sub = self.subscribe_pane(id, &pane, None, window, cx);
        PaneState {
            view: pane,
            title: title.clone(),
            osc: String::new(),
            bookmark_id: None,
            fingerprint: None,
            layers: Layers::default(),
            log: LogMeta::default(),
            private: false,
            quick_text: None,
            open_label: title,
            activity: Default::default(),
            history_target: None,
            broadcast_opt_out: false,
            origin: LocalOrigin::DefaultShell,
            _sub: Some(sub),
        }
    }

    /// Subscribe this `Root` + `Window` to every event emitted by `pane`. Extracted so both newly
    /// opened panes and tabs transferred from another OS window bind cleanly to their current
    /// owner window without leaving stale subscriptions on the source window.
    fn subscribe_pane(
        &self,
        id: PaneId,
        pane: &Pane,
        history_target: Option<&(String, String, &'static str)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        // The pane now belongs to this window (new, or moved here from another): its Files view
        // waits for this window's dialogs, not the old window's.
        if let Pane::Ssh(v) = pane {
            // This root's own window, not `window`: a pane subscribed from a view window's
            // listener would otherwise name the view window as its host.
            let id = self.window_id;
            v.update(cx, |v, cx| v.set_host_window(id, cx));
        }
        match pane {
            Pane::Local(view) => {
                cx.subscribe_in(view, window, move |this, _v, ev, window, cx| match ev {
                    ViewEvent::TitleChanged => this.pane_title_changed(id, window, cx),
                    ViewEvent::Typed(t) => this.typed_in(id, t, window, cx),
                    ViewEvent::ContextMenu(r) => this.open_term_menu(id, r.clone(), window, cx),
                    ViewEvent::OpenLink(u) => this.confirm_open_link(u.clone(), window, cx),
                    ViewEvent::Bell => {}
                    ViewEvent::PasteRequested {
                        text,
                        hidden,
                        broadcast,
                    } => this.paste_in(id, text.clone(), *hidden, *broadcast, window, cx),
                    // A local pane has no notice bar: NekoTerm's own messages about it are toasts.
                    ViewEvent::Notice(n) => this.pane_notice(id, n.clone(), cx),
                    // A clean exit (status 0) or a close we asked for closes the pane (and its tab
                    // when it was the last); anything else keeps it with a status line.
                    ViewEvent::Ended(end) if end.is_clean() => {
                        this.on_tmux_gateway_disconnected(id, end, window, cx);
                        this.close_pane(id, window, cx);
                    }
                    ViewEvent::Ended(end) => {
                        this.on_tmux_gateway_disconnected(id, end, window, cx);
                        let was_private = this.ws.pane(id).is_some_and(|p| p.private);
                        crate::window_hub::fleet_pane_ended(
                            Some(this.window_id),
                            id,
                            was_private,
                            cx,
                        );
                        this.broadcast_reconcile(true, cx);
                        this.apply_sizes(window, cx);
                    }
                    ViewEvent::Activity { bell } => this.pane_activity(id, *bell, cx),
                    ViewEvent::TriggerAlert(n) => this.trigger_alert(n.clone(), cx),
                    ViewEvent::Notification { title, body } => {
                        this.pane_notification(id, title, body, window, cx)
                    }
                    ViewEvent::ScrollChanged => {
                        if this.ws.is_active(id) && crate::status_bar::enabled(&this.settings) {
                            cx.notify();
                        }
                    }
                    ViewEvent::InbandTransferChanged => {
                        this.notify_transfers_changed(cx);
                    }
                    ViewEvent::Pointed => this.pane_clicked(id, window, cx),
                    ViewEvent::ExternalDrop(_) | ViewEvent::RemoteDrop { .. } => {}
                    ViewEvent::FirewallBlocked {
                        line,
                        hit,
                        submit,
                        session_token,
                    } => this.on_firewall_blocked(
                        id,
                        line.clone(),
                        hit.clone(),
                        submit.clone(),
                        *session_token,
                        window,
                        cx,
                    ),
                    ViewEvent::BroadcastSubmit {
                        submit,
                        hidden,
                        session_token,
                    } => this.on_broadcast_submit(
                        id,
                        submit.clone(),
                        *hidden,
                        *session_token,
                        window,
                        cx,
                    ),
                    ViewEvent::FleetMark {
                        session_token,
                        event,
                    } => this.on_fleet_mark(id, *session_token, event.clone(), window, cx),
                    ViewEvent::Tmux(msg) => this.on_tmux_adapter_msg(id, msg.clone(), window, cx),
                })
            }
            Pane::Ssh(view) => {
                let ht = history_target.cloned();
                cx.subscribe_in(view, window, move |this, v, ev, window, cx| match ev {
                    _ if this.dock_by_id(id).is_some() => this.dock_event(id, ev, window, cx),
                    SshEvent::LeaveFiles => {}
                    SshEvent::FilesMenu(m) => this.open_files_menu(m.clone(), None, window, cx),
                    SshEvent::TitleChanged => this.pane_title_changed(id, window, cx),
                    SshEvent::SeparateConnection => {
                        this.separate_connection_question(id, window, cx)
                    }
                    SshEvent::Typed(t) => this.typed_in(id, t, window, cx),
                    SshEvent::ContextMenu(r) => this.open_term_menu(id, r.clone(), window, cx),
                    SshEvent::OpenLink(u) => this.confirm_open_link(u.clone(), window, cx),
                    SshEvent::Bell => {}
                    SshEvent::PasteRequested {
                        text,
                        hidden,
                        broadcast,
                    } => this.paste_in(id, text.clone(), *hidden, *broadcast, window, cx),
                    SshEvent::Close => {
                        this.on_tmux_gateway_disconnected(
                            id,
                            &crate::session::SessionEnd::Exited(0),
                            window,
                            cx,
                        );
                        this.pane_closes_itself(id);
                        this.close_pane(id, window, cx)
                    }
                    SshEvent::HistoryEntry(w) => {
                        let w = w.clone();
                        app::with_store(
                            cx,
                            move |s| {
                                w.run(s.store());
                            },
                            |root: &mut Root, _, cx| {
                                root.sidebar.update(cx, |s, cx| s.reload(cx));
                                crate::window_hub::broadcast_recent_changed(
                                    Some(root.window_id),
                                    cx,
                                );
                            },
                        );
                    }
                    SshEvent::Established => {
                        this.sync_pane_visibility(cx);
                        this.quick_established(id, cx);
                        this.sync_prod_firewalls(cx);
                        this.sync_files_prod_locks(cx);
                        if let Some(f) = v.read(cx).files_view() {
                            let dest = v.read(cx).files_destination();
                            let route = v.read(cx).files_route();
                            this.drain_pending_ledger_resumes(&f, dest, route, cx);
                        }
                        if let Some(b) = v.read(cx).bookmark_id().map(str::to_string)
                            && let Some((t, tgt, kind)) = ht.clone()
                        {
                            app::with_store(
                                cx,
                                move |s| {
                                    let _ = s.store().touch_bookmark(&b);
                                    let _ = s.store().record_connection(Some(&b), &t, kind, &tgt);
                                },
                                |root, _, cx| {
                                    // The Recent group lists what was used last: refresh across windows.
                                    root.sidebar.update(cx, |s, cx| s.reload(cx));
                                    crate::window_hub::broadcast_recent_changed(
                                        Some(root.window_id),
                                        cx,
                                    );
                                },
                            );
                        }
                    }
                    SshEvent::SavePassword { secret, dest } => this.save_password(
                        id,
                        v.read(cx).bookmark_id().map(str::to_string),
                        dest.clone(),
                        secret.clone(),
                        window,
                        cx,
                    ),
                    SshEvent::Notice(n) => this.pane_notice(id, n.clone(), cx),
                    SshEvent::WantsFocus => this.pane_wants_focus(id, window, cx),
                    SshEvent::ReconnectRequested { auto } => {
                        this.connect_pane_again(id, *auto, window, cx)
                    }
                    SshEvent::ClaimKeyboard => {
                        if this.ws.is_active(id) {
                            this.intent = Some(Intent::ActivePane);
                            this.sync_focus(window, cx);
                        }
                    }
                    SshEvent::OfferGone => {
                        this.pending.drop_offer(id);
                        this.sync_unlock_dialog(window, cx);
                    }
                    SshEvent::X11Ask(req) => this.x11_ask(req.clone(), v.downgrade(), window, cx),
                    SshEvent::AgentFwdAsk(req) => {
                        this.agent_fwd_ask(req.clone(), v.downgrade(), window, cx)
                    }
                    SshEvent::PortForwards => this.open_port_forwards_for(v, window, cx),
                    // The file browser inside asks for a dialog or a toast.
                    SshEvent::App(r) => this.handle_request(r.clone(), None, window, cx),
                    SshEvent::Activity { bell } => this.pane_activity(id, *bell, cx),
                    SshEvent::TriggerAlert(n) => this.trigger_alert(n.clone(), cx),
                    SshEvent::Notification { title, body } => {
                        this.pane_notification(id, title, body, window, cx)
                    }
                    SshEvent::ScrollChanged => {
                        if this.ws.is_active(id) && crate::status_bar::enabled(&this.settings) {
                            cx.notify();
                        }
                    }
                    SshEvent::TransfersChanged => {
                        this.notify_transfers_changed(cx);
                    }
                    SshEvent::ExternalDrop {
                        paths,
                        reported_cwd,
                    } => {
                        this.ssh_external_drop(id, paths.clone(), reported_cwd.clone(), window, cx)
                    }
                    SshEvent::Pointed => this.pane_clicked(id, window, cx),
                    SshEvent::RemoteDrop { origin, text } => {
                        this.ssh_remote_drop(id, origin.clone(), text.clone(), window, cx)
                    }
                    SshEvent::FilesLocalChanged(p) => {
                        this.refresh_local_if_affected(p, cx);
                    }
                    SshEvent::FirewallBlocked {
                        line,
                        hit,
                        submit,
                        session_token,
                    } => this.on_firewall_blocked(
                        id,
                        line.clone(),
                        hit.clone(),
                        submit.clone(),
                        *session_token,
                        window,
                        cx,
                    ),
                    SshEvent::BroadcastSubmit {
                        submit,
                        hidden,
                        session_token,
                    } => this.on_broadcast_submit(
                        id,
                        submit.clone(),
                        *hidden,
                        *session_token,
                        window,
                        cx,
                    ),
                    SshEvent::FleetMark {
                        session_token,
                        event,
                    } => this.on_fleet_mark(id, *session_token, event.clone(), window, cx),
                    SshEvent::Tmux(msg) => this.on_tmux_adapter_msg(id, msg.clone(), window, cx),
                    SshEvent::Disconnected => {
                        this.on_tmux_gateway_disconnected(
                            id,
                            &crate::session::SessionEnd::Lost("SSH session disconnected".into()),
                            window,
                            cx,
                        );
                        let was_private = this.ws.pane(id).is_some_and(|p| p.private);
                        crate::window_hub::fleet_pane_ended(
                            Some(this.window_id),
                            id,
                            was_private,
                            cx,
                        );
                        this.broadcast_reconcile(true, cx);
                        this.apply_sizes(window, cx);
                    }
                })
            }
            Pane::Stream(view) => {
                let ht = history_target.cloned();
                cx.subscribe_in(view, window, move |this, v, ev, window, cx| match ev {
                    StreamEvent::TitleChanged => this.pane_title_changed(id, window, cx),
                    StreamEvent::Typed(t) => this.typed_in(id, t, window, cx),
                    StreamEvent::ContextMenu(r) => this.open_term_menu(id, r.clone(), window, cx),
                    StreamEvent::OpenLink(u) => this.confirm_open_link(u.clone(), window, cx),
                    StreamEvent::Bell => {}
                    StreamEvent::PasteRequested {
                        text,
                        hidden,
                        broadcast,
                    } => this.paste_in(id, text.clone(), *hidden, *broadcast, window, cx),
                    StreamEvent::Close => {
                        this.pane_closes_itself(id);
                        this.close_pane(id, window, cx)
                    }
                    StreamEvent::Established => {
                        this.sync_pane_visibility(cx);
                        this.quick_established(id, cx);
                        this.sync_prod_firewalls(cx);
                        if let Some(b) = v.read(cx).bookmark_id().map(str::to_string)
                            && let Some((t, tgt, kind)) = ht.clone()
                        {
                            app::with_store(
                                cx,
                                move |s| {
                                    let _ = s.store().touch_bookmark(&b);
                                    let _ = s.store().record_connection(Some(&b), &t, kind, &tgt);
                                },
                                |root, _, cx| {
                                    root.sidebar.update(cx, |s, cx| s.reload(cx));
                                    crate::window_hub::broadcast_recent_changed(
                                        Some(root.window_id),
                                        cx,
                                    );
                                },
                            );
                        }
                    }
                    StreamEvent::Notice(n) => this.pane_notice(id, n.clone(), cx),
                    StreamEvent::WantsFocus => this.pane_wants_focus(id, window, cx),
                    StreamEvent::ReconnectRequested { auto } => {
                        this.connect_pane_again(id, *auto, window, cx)
                    }
                    StreamEvent::Activity { bell } => this.pane_activity(id, *bell, cx),
                    StreamEvent::TriggerAlert(n) => this.trigger_alert(n.clone(), cx),
                    StreamEvent::Notification { title, body } => {
                        this.pane_notification(id, title, body, window, cx)
                    }
                    StreamEvent::ScrollChanged => {
                        if this.ws.is_active(id) && crate::status_bar::enabled(&this.settings) {
                            cx.notify();
                        }
                    }
                    StreamEvent::TransfersChanged => {
                        this.notify_transfers_changed(cx);
                    }
                    StreamEvent::Pointed => this.pane_clicked(id, window, cx),
                    StreamEvent::ClaimKeyboard => {
                        if this.ws.is_active(id) {
                            this.intent = Some(Intent::ActivePane);
                            this.sync_focus(window, cx);
                        }
                    }
                    StreamEvent::FirewallBlocked {
                        line,
                        hit,
                        submit,
                        session_token,
                    } => this.on_firewall_blocked(
                        id,
                        line.clone(),
                        hit.clone(),
                        submit.clone(),
                        *session_token,
                        window,
                        cx,
                    ),
                    StreamEvent::BroadcastSubmit {
                        submit,
                        hidden,
                        session_token,
                    } => this.on_broadcast_submit(
                        id,
                        submit.clone(),
                        *hidden,
                        *session_token,
                        window,
                        cx,
                    ),
                    StreamEvent::FleetMark {
                        session_token,
                        event,
                    } => this.on_fleet_mark(id, *session_token, event.clone(), window, cx),
                    StreamEvent::Disconnected => {
                        let was_private = this.ws.pane(id).is_some_and(|p| p.private);
                        crate::window_hub::fleet_pane_ended(
                            Some(this.window_id),
                            id,
                            was_private,
                            cx,
                        );
                        this.broadcast_reconcile(true, cx);
                        this.apply_sizes(window, cx);
                    }
                })
            }
            Pane::RemoteDesktop(view) => {
                let ht = history_target.cloned();
                cx.subscribe_in(view, window, move |this, v, ev, window, cx| match ev {
                    RemoteDesktopViewEvent::TitleChanged => this.pane_title_changed(id, window, cx),
                    RemoteDesktopViewEvent::Close => {
                        this.pane_closes_itself(id);
                        this.close_pane(id, window, cx);
                    }
                    RemoteDesktopViewEvent::Established => {
                        this.sync_pane_visibility(cx);
                        this.quick_established(id, cx);
                        if !v.read(cx).is_edited()
                            && let Some(b) = v.read(cx).bookmark_id().map(str::to_string)
                            && let Some((t, tgt, kind)) = ht.clone()
                        {
                            app::with_store(
                                cx,
                                move |s| {
                                    let _ = s.store().touch_bookmark(&b);
                                    let _ = s.store().record_connection(Some(&b), &t, kind, &tgt);
                                },
                                |root, _, cx| {
                                    root.sidebar.update(cx, |s, cx| s.reload(cx));
                                    crate::window_hub::broadcast_recent_changed(
                                        Some(root.window_id),
                                        cx,
                                    );
                                },
                            );
                        }
                    }
                    RemoteDesktopViewEvent::Notice(n) => this.pane_notice(id, n.clone(), cx),
                    RemoteDesktopViewEvent::WantsFocus => this.pane_wants_focus(id, window, cx),
                    RemoteDesktopViewEvent::ReconnectRequested => {
                        this.connect_pane_again(id, false, window, cx)
                    }
                    RemoteDesktopViewEvent::Bell => this.pane_activity(id, true, cx),
                    RemoteDesktopViewEvent::ClaimKeyboard => {
                        if this.ws.is_active(id) {
                            this.intent = Some(Intent::ActivePane);
                            this.sync_focus(window, cx);
                        }
                    }
                })
            }
            Pane::Notice(view) => cx.subscribe_in(
                view,
                window,
                move |this, _v, ev: &NoticeEvent, window, cx| match ev {
                    NoticeEvent::Reconnect => this.reconnect_restored(id, window, cx),
                    NoticeEvent::Close => this.close_pane(id, window, cx),
                    NoticeEvent::WelcomeAction(action) => match action {
                        WelcomeAction::QuickConnect => this.open_quick_connect(None, window, cx),
                        WelcomeAction::ImportBookmarks => {
                            this.open_dialog(DialogKind::ImportExport, window, cx)
                        }
                        WelcomeAction::SettingsAppearance => this.open_dialog(
                            DialogKind::Settings(SettingsSection::Appearance),
                            window,
                            cx,
                        ),
                        WelcomeAction::ShellIntegration => {
                            this.open_dialog(DialogKind::ShellSetup, window, cx)
                        }
                        WelcomeAction::NewLocalTerminal => this.new_local_tab(window, cx),
                    },
                },
            ),
        }
    }

    /// A tab that holds no session (`notice_view`).
    fn open_notice_tab(
        &mut self,
        kind: NoticeKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let id = PaneId::alloc();
        let state = self.build_notice_entry(id, kind, window, cx);
        self.push_state_tab(id, state, Placement::NewTab, window, cx)
            .then_some(id)
    }

    /// Enter (or the button) on a Reconnect tab or SessionReconnect pane: open that session the
    /// usual way. For `Reconnect` (update restore), opens a new tab and closes the placeholder;
    /// for `SessionReconnect` (session restore / startup layout), replaces the placeholder in place
    /// inside its existing split tree.
    fn reconnect_restored(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        use crate::update::restore::TabKind;
        let target = self.ws.pane(id).and_then(|p| match &p.view {
            Pane::Notice(v) => v.read(cx).reconnectable_target().cloned(),
            _ => None,
        });
        if let Some(target) = target {
            self.reconnect_target(id, target, window, cx);
            return;
        }
        let info = self.ws.pane(id).and_then(|p| match &p.view {
            Pane::Notice(v) => {
                let vr = v.read(cx);
                vr.record().cloned().map(|r| (r, vr.is_session_reconnect()))
            }
            _ => None,
        });
        let Some((rec, is_session)) = info else {
            return;
        };
        // One connect at a time: it is asynchronous, and a second press before it answers would
        // open a second session.
        let allowed = match self.ws.pane(id).map(|p| &p.view) {
            Some(Pane::Notice(v)) => v.update(cx, |v, cx| v.begin_reconnect(cx)),
            _ => false,
        };
        if !allowed {
            return;
        }
        let dest = if is_session {
            Dest::ReplaceInPlace(id)
        } else {
            Dest::Replace(id)
        };
        let placement = dest.placement();
        match rec.kind {
            TabKind::Local => {
                let new = self.new_local_at(
                    None,
                    None,
                    Layers::default(),
                    None,
                    None,
                    None,
                    placement,
                    window,
                    cx,
                );
                if let Some(new_id) = new {
                    if !is_session {
                        self.close_replaced(&dest, Some(new_id), window, cx);
                    }
                } else {
                    self.end_reconnect(id, cx);
                }
            }
            TabKind::Bookmark { id: bookmark } => {
                self.connect_bookmark(bookmark, dest, window, cx);
            }
            // A restored target is a `RestoredTarget` placeholder, never a Reconnect record.
            TabKind::Target { .. } | TabKind::Unknown => self.end_reconnect(id, cx),
            TabKind::Quick { text } => {
                match self.connect_quick_text_at(&text, false, false, placement, window, cx) {
                    Ok(new) => {
                        if !is_session {
                            self.close_replaced(&dest, Some(new), window, cx);
                        }
                    }
                    Err(r) => {
                        self.end_reconnect(id, cx);
                        if is_session
                            && let Some(PaneState {
                                view: Pane::Notice(v),
                                ..
                            }) = self.ws.pane(id)
                        {
                            let v = v.clone();
                            let msg = r.message.clone();
                            v.update(cx, |v, cx| v.set_reconnect_error(Some(msg), cx));
                        }
                        self.toast(ToastLevel::Warning, r.message, cx)
                    }
                }
            }
        }
    }

    /// Reconnect on a restored container, discovered-host or shell-list placeholder. The command is
    /// rebuilt from the structured target by the same builders and validators the live paths
    /// use. A failure says why on the placeholder, which keeps Reconnect; a target that fails the
    /// validators was already marked invalid when the placeholder was built (Close only).
    fn reconnect_target(
        &mut self,
        id: PaneId,
        target: crate::pane_origin::RestoreTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::pane_origin::RestoreTarget;
        let notice = match self.ws.pane(id).map(|p| &p.view) {
            Some(Pane::Notice(v)) => Some(v.clone()),
            _ => None,
        };
        let Some(notice) = notice else {
            return;
        };
        if !notice.update(cx, |v, cx| v.begin_reconnect(cx)) {
            return;
        }
        // The last failure is old news once a new attempt starts.
        notice.update(cx, |v, cx| v.set_reconnect_error(None, cx));
        let notice = notice.downgrade();
        let at = Placement::ReplaceInPlace(id);
        if let RestoreTarget::ShellProfile { id: profile_id } = target {
            // The shell list is probed off the UI thread, as the new tab menu does.
            app::bg_in(
                window,
                cx,
                nekoterm_core::shell::discover,
                move |this, profiles, window, cx| {
                    if this.ws.pane(id).is_none() {
                        // The tab moved to another window or closed: that notice is not ours to
                        // leave waiting.
                        if let Some(v) = notice.upgrade() {
                            v.update(cx, |v, cx| v.end_reconnect(cx));
                        }
                        return;
                    }
                    let Some(profile) = profiles.into_iter().find(|p| p.id == profile_id) else {
                        this.fail_target_reconnect(
                            id,
                            format!("The shell \"{profile_id}\" is not available any more."),
                            cx,
                        );
                        return;
                    };
                    if this
                        .open_profile_at(&profile, None, Placement::ReplaceInPlace(id), window, cx)
                        .is_none()
                    {
                        this.fail_target_reconnect(id, "The shell could not be opened.".into(), cx);
                    }
                },
            );
            return;
        }
        let result = if let Some(a) = target.attach_target() {
            self.attach_container_at(&a, at, window, cx)
        } else if let Some(c) = target.host_connect() {
            self.open_discovered_local_at(String::new(), &c, at, window, cx)
        } else {
            Err("This target is not valid, so it cannot be opened.".to_string())
        };
        match result {
            Ok(Some(_)) => {}
            Ok(None) => self.fail_target_reconnect(id, "It could not be opened here.".into(), cx),
            Err(e) => self.fail_target_reconnect(id, e, cx),
        }
    }

    /// A restored target's Reconnect failed: the placeholder says why and keeps Reconnect
    /// (only a target that never passed the validators is Close only).
    fn fail_target_reconnect(&mut self, id: PaneId, msg: String, cx: &mut Context<Self>) {
        let view = self.ws.pane(id).and_then(|p| match &p.view {
            Pane::Notice(v) => Some(v.clone()),
            _ => None,
        });
        if let Some(v) = view {
            v.update(cx, |v, cx| {
                v.end_reconnect(cx);
                v.set_reconnect_error(Some(msg), cx);
            });
        }
    }

    /// A Reconnect tab's connect ended without opening anything: its next press may retry.
    fn end_reconnect(&mut self, id: PaneId, cx: &mut Context<Self>) {
        let view = self.ws.pane(id).and_then(|p| match &p.view {
            Pane::Notice(v) => Some(v.clone()),
            _ => None,
        });
        if let Some(v) = view {
            v.update(cx, |v, cx| v.end_reconnect(cx));
        }
    }

    /// Close the Reconnect tab a finished connect replaces (`placeholder_to_close`).
    fn close_replaced(
        &mut self,
        dest: &Dest,
        placed: Option<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(old) = placeholder_to_close(dest, placed) {
            // The name the person gave the Reconnect tab goes to the tab that replaces it.
            let name = self.tab_name_of_pane(old);
            self.close_pane(old, window, cx);
            if let (Some(n), Some(new)) = (name, placed) {
                self.name_tab_of_pane(new, &n, window, cx);
            }
        }
    }

    /// The tabs to write down before an update restart: one record per session. Private quick
    /// connects, Files panes and sessions with no address to open again (command line, deep link)
    /// leave nothing; a Reconnect tab not yet used is carried over; the What's new tab is not.
    /// Split layouts are not kept (each pane is its own tab afterwards), and a pane opened from
    /// the command line as a local shell comes back as a plain local shell.
    fn restore_records(&self, cx: &gpui::App) -> Vec<crate::update::restore::TabRecord> {
        use crate::update::restore::{LivePane, TabKind, TabRecord, record_for};
        let mut out = Vec::new();
        for tab in &self.ws.tabs {
            let origin = Some(tab.label_pane());
            for id in tab.all_panes() {
                // The tab's own name goes with its origin pane (each pane comes back as a tab).
                let name = tab.name.as_deref().filter(|_| Some(id) == origin);
                let Some(ps) = self.ws.pane(id) else { continue };
                if ps.private || self.tmux_virtual_panes.contains_key(&id) {
                    continue;
                }
                let files = match &ps.view {
                    Pane::Notice(v) => {
                        if let Some(r) = v.read(cx).record() {
                            out.push(r.clone().with_name(name.or(r.name.as_deref())));
                        } else if let Some((target, label)) = v.read(cx).restored_target() {
                            // A restored placeholder not used yet is carried over.
                            out.extend(
                                TabRecord::new(
                                    TabKind::Target {
                                        target: target.clone(),
                                    },
                                    label,
                                )
                                .map(|r| r.with_name(name)),
                            );
                        }
                        continue;
                    }
                    Pane::Ssh(v) => v.read(cx).is_files_pane(),
                    _ => false,
                };
                let saved_label = tmux::saved_pane_label(
                    &ps.open_label,
                    self.tmux_gateways.get(&id).map(|g| g.host_label.as_str()),
                );
                let local = ps.local_origin_record(saved_label, cx);
                let target = match &local {
                    Some(OriginRecord::Target { target, .. }) => Some(target),
                    _ => None,
                };
                out.extend(record_for(&LivePane {
                    private: ps.private,
                    files,
                    plain_local: matches!(local, Some(OriginRecord::Local { .. })),
                    bookmark_id: ps.live_bookmark_id(cx),
                    quick_text: ps.live_quick_text(cx),
                    target,
                    // Never the live terminal title: a program sets that, and it can hold a
                    // command line with a password in it.
                    label: saved_label,
                    name,
                }));
            }
        }
        out
    }

    /// A profile was written. The panes the event touches (`profile_events`) resolve again from
    /// fresh data; after a delete, a pane that recorded the deleted id first reads its bookmark
    /// again, because the delete cleared its `profile_id` and a pane must never keep the deleted id.
    fn on_profile_change(
        &mut self,
        change: nekoterm_store::profiles::ProfileChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::profile_events::{Redo, panes_to_redo};
        let work = panes_to_redo(
            &change,
            self.settings.default_profile_id.as_deref(),
            self.ws
                .panes()
                .chain(self.docks.iter().map(|d| (d.id, &d.state)))
                .map(|(id, ps)| (id, ps.layers.profile_id.as_deref())),
        );
        let ids: Vec<PaneId> = work.iter().map(|(id, _)| *id).collect();
        let reads: Vec<(PaneId, Option<String>)> = work
            .iter()
            .filter(|(_, r)| *r == Redo::ReadBookmarkThenResolve)
            .map(|(id, _)| (*id, self.pane_any(*id).and_then(|p| p.bookmark_id.clone())))
            .collect();
        if reads.is_empty() {
            self.apply_to_pane_ids(&ids, window, cx);
            self.check_broadcast_prod_mix(cx);
            cx.notify();
            return;
        }
        let svc = app::services(cx);
        app::bg_in(
            window,
            cx,
            move || {
                let st = svc.as_ref()?.store().clone();
                let rebound: Vec<(PaneId, Option<String>, Option<Option<String>>)> = reads
                    .into_iter()
                    .map(|(pane, b)| {
                        let bm = b.and_then(|b| st.get_bookmark(&b).ok());
                        let tint = bm.as_ref().map(|bm| bm.color.clone());
                        (pane, bm.and_then(|bm| bm.profile_id), tint)
                    })
                    .collect();
                Some(rebound)
            },
            move |root: &mut Root, rebound, window, cx| {
                for (pane, now, tint) in rebound.unwrap_or_default() {
                    if let Some(ps) = root.pane_any_mut(pane) {
                        ps.layers.profile_id = now;
                        if let Some(tint) = tint {
                            ps.layers.set_tint(tint);
                        }
                    }
                }
                root.apply_to_pane_ids(&ids, window, cx);
                root.check_broadcast_prod_mix(cx);
                cx.notify();
            },
        );
    }

    /// A bookmark was edited or imported: open tabs and docked browsers opened from bookmarks take
    /// the colour the bookmark has now (a tab keeps only the layers it opened with, and the colour
    /// was one).
    fn refresh_tints(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let reads: Vec<(PaneId, String)> = self
            .ws
            .panes()
            .chain(self.docks.iter().map(|d| (d.id, &d.state)))
            .filter_map(|(id, ps)| ps.live_bookmark_id(cx).map(|b| (id, b.to_string())))
            .collect();
        if reads.is_empty() {
            return;
        }
        let svc = app::services(cx);
        app::bg_in(
            window,
            cx,
            move || {
                let st = svc.as_ref()?.store().clone();
                Some(
                    reads
                        .into_iter()
                        .filter_map(|(id, b)| st.get_bookmark(&b).ok().map(|bm| (id, bm.color)))
                        .collect::<Vec<_>>(),
                )
            },
            move |root: &mut Root, r, window, cx| {
                let mut changed = false;
                for (id, colour) in r.unwrap_or_default() {
                    if let Some(ps) = root.pane_any_mut(id) {
                        changed |= ps.layers.set_tint(colour);
                    }
                }
                if changed {
                    root.apply_to_panes(window, cx);
                    cx.notify();
                }
            },
        );
    }

    /// Replace settings, themes, keymap and palette as a unit and push them to every view in this window.
    fn apply_settings(
        &mut self,
        settings: Arc<AppSettings>,
        themes: Arc<Vec<StoreTheme>>,
        profiles: Arc<Vec<Profile>>,
        read_gen: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old = self.settings.clone();
        if settings.keybindings != old.keybindings
            || !matches!(self.phase, Phase::Opening)
                && self.keymap.overrides() != settings.keybindings
        {
            let before = self.keymap.issue_signature();
            self.keymap = Keymap::from_overrides(&settings.keybindings);
            // After a start or an import: say so when stored shortcuts were not applied.
            let after = self.keymap.issue_signature();
            if after.iter().any(|x| !before.contains(x)) {
                self.toast(
                    ToastLevel::Warning,
                    format!(
                        "{} stored keyboard shortcut(s) were not applied or clash. See Settings > Keybindings.",
                        self.keymap.issue_count()
                    ),
                    cx,
                );
            }
        }
        // A previewed theme that has just been saved is no longer a preview.
        if self.preview.as_deref() == Some(settings.theme_id.as_str()) {
            self.preview = None;
        }
        self.settings = settings.clone();
        self.look_gen += 1;
        // The Recent connections section follows the history settings (on/off, how many are kept).
        if old.history_enabled != settings.history_enabled
            || old.history_max_quick_connect != settings.history_max_quick_connect
        {
            self.sidebar.update(cx, |s, cx| s.reload(cx));
        }
        if self.startup_restored
            && crate::layouts_ui::StartupRestoreMode::from_settings(&old)
                != crate::layouts_ui::StartupRestoreMode::from_settings(&settings)
        {
            if crate::layouts_ui::StartupRestoreMode::from_settings(&settings)
                == crate::layouts_ui::StartupRestoreMode::LastSession
            {
                self.schedule_session_save(cx);
            } else if !self.temporary && !app::is_temporary(cx) {
                self.session_save_gen = crate::session_restore::next_save_gen();
                let save_gen = self.session_save_gen;
                cx.background_spawn(async move {
                    if let Ok(dir) = nekoterm_store::default_data_dir() {
                        crate::session_restore::remove_gen(&dir, save_gen);
                    }
                })
                .detach();
            }
        }
        self.themes = themes.clone();
        crate::mark_cache::assign_profiles(&mut self.profiles, &mut self.look_gen, profiles);
        self.theme_cache.clear();
        self.retry_failed_images(window, cx);
        self.recheck_images(window, cx);
        if let Some(w) = app::extra_f64(&settings, app::ui_keys::SIDEBAR_WIDTH)
            .and_then(crate::left_panel::stored_side_width)
        {
            self.sidebar_width = w;
        }
        self.load_panel(&settings, read_gen, window, cx);
        // Names on the toolbar turned on or off: an attached toolbar's size changed.
        if crate::rail_window::labels_in(&old) != crate::rail_window::labels_in(&settings) {
            self.resize_all(window, cx);
        }
        if let Some(v) = app::extra_bool(&settings, app::ui_keys::SIDEBAR_VISIBLE) {
            self.sidebar_pref = v;
            self.apply_sidebar_shown(window, cx);
        }
        self.refresh_palette(window, cx);
        self.refresh_toolbar_refs(cx);
        self.measured.set(None);
        if old.ssh_connection_sharing
            && !settings.ssh_connection_sharing
            && let Some(svc) = app::services(cx)
        {
            svc.ssh_pool().detach_all();
        }
        self.apply_to_panes(window, cx);
        self.check_broadcast_prod_mix(cx);
        self.apply_sizes(window, cx);
        if crate::status_bar::enabled(&old) != crate::status_bar::enabled(&settings) {
            self.resize_all(window, cx);
        }
        if crate::lasting_status::backend_change_clears(
            (old.secret_backend, old.secret_backend_resolved),
            (settings.secret_backend, settings.secret_backend_resolved),
        ) {
            // A real change of the secret backend: what was said about the old one no longer holds.
            crate::lasting_status::keychain_ok();
        }
        let path_changed =
            crate::sync_ui::sync_path_of(&old) != crate::sync_ui::sync_path_of(&settings);
        let auto_changed = crate::sync_ui::sync_auto_check_of(&old)
            != crate::sync_ui::sync_auto_check_of(&settings);
        if path_changed {
            crate::sync_auto::update_waiting(cx, |w| w.forget());
        }
        if path_changed
            || auto_changed
            || (self.sync_check_task.is_none()
                && crate::sync_ui::sync_auto_check_of(&settings)
                && !crate::sync_ui::sync_path_of(&settings).is_empty())
        {
            self.schedule_sync_check(cx);
        }
        cx.notify();
    }

    /// Terminal settings for a tab; the fill opacity follows the window in force and the picture
    /// and minimum contrast follow the tab's resolved settings.
    fn term_settings(&self, ov: &Layers, cx: &mut gpui::App) -> TermSettings {
        let profile = self.profile_for(ov);
        let fonts = app::all_fonts(cx);
        let mut s = appearance::term_settings(&self.settings, profile, &ov.overrides, &fonts);
        self.pane_background(ov, &mut s);
        s
    }

    /// Look up a pane in either the tab workspace or the docked Files panel.
    fn pane_any(&self, id: PaneId) -> Option<&PaneState> {
        self.ws
            .pane(id)
            .or_else(|| self.dock_by_id(id).map(|i| &self.docks[i].state))
    }

    /// Look up a pane mutably in either the tab workspace or the docked Files panel.
    fn pane_any_mut(&mut self, id: PaneId) -> Option<&mut PaneState> {
        if self.ws.pane(id).is_some() {
            self.ws.pane_mut(id)
        } else {
            self.dock_by_id(id).map(|i| &mut self.docks[i].state)
        }
    }

    /// Record what the pane just opened was connected with, so a reconnect can tell when its
    /// bookmark has changed since. By pane id: covers both tab panes and docked browsers.
    fn note_opened_fingerprint(&mut self, id: PaneId, fingerprint: Option<String>) {
        if let Some(p) = self.pane_any_mut(id) {
            p.fingerprint = fingerprint;
        }
    }

    fn refresh_palette(&mut self, window: &Window, cx: &mut Context<Self>) {
        // The chrome follows the saved theme; a preview shows on the active terminal only.
        let id = appearance::chrome_theme_id(&self.settings);
        let t = appearance::find_theme(&self.themes, &id);
        // The chrome opacity follows the window, not the theme (`sync_chrome_alpha`).
        let chrome_alpha = self.palette.chrome_alpha;
        self.palette = Palette::from_theme(t);
        self.palette.chrome_alpha = chrome_alpha;
        self.look_gen += 1;
        if self.owns_window_globals(window, cx) {
            cx.set_global(self.palette);
            cx.set_global(app::ToastHostGlobal(self.toasts.downgrade()));
        }
        if let Some((ed, _)) = &self.toolbar_editor {
            let p = self.palette;
            ed.update(cx, |e, cx| e.set_palette(p, cx));
        }
    }

    /// The renderer's theme for a theme id, with the tab's minimum contrast (0 = off). Cached per
    /// (theme, contrast): the theme changes when either does, which restyles the rows.
    fn renderer_theme(&mut self, id: &str, min_contrast: f32) -> Arc<Theme> {
        let key = format!("{id}\u{0}{min_contrast}");
        if let Some(t) = self.theme_cache.get(&key) {
            return t.clone();
        }
        let mut t = Theme::from_store(appearance::find_theme(&self.themes, id));
        t.min_contrast = min_contrast;
        let t = Arc::new(t);
        self.theme_cache.insert(key, t.clone());
        t
    }

    /// The renderer's theme for the colours being edited, cached per minimum contrast until the
    /// edits change (`set_theme_edits` empties the cache), so redrawing restyles nothing.
    fn edited_theme(
        cache: &mut HashMap<String, Arc<Theme>>,
        edited: &nekoterm_store::Theme,
        min_contrast: f32,
    ) -> Arc<Theme> {
        cache
            .entry(min_contrast.to_string())
            .or_insert_with(|| {
                let mut t = Theme::from_store(edited);
                t.min_contrast = min_contrast;
                Arc::new(t)
            })
            .clone()
    }

    /// Settings and theme for one pane (None: the pane is gone). A theme preview shows on every
    /// pane of the active tab.
    fn pane_look(
        &mut self,
        pane: PaneId,
        cx: &mut gpui::App,
    ) -> Option<(TermSettings, Arc<Theme>)> {
        let in_active_tab = self.ws.tab_index_of(pane) == Some(self.ws.active);
        let ps = self.pane_any(pane)?;
        let ov = ps.layers.clone();
        let log = ps.log.spec(&self.settings.session_log);
        let mut s = self.term_settings(&ov, cx);
        s.log = log;
        let id = self.theme_id_of(&ov, self.preview.as_deref(), in_active_tab);
        let theme = if let Some(edited) =
            appearance::edited_colours(self.theme_edits.as_deref(), &id, in_active_tab)
        {
            Self::edited_theme(&mut self.edits_cache, edited, s.min_contrast)
        } else {
            self.renderer_theme(&id, s.min_contrast)
        };
        Some((s, theme))
    }

    /// The profile a pane's layers resolve to: the one its bookmark named when it opened if it
    /// still exists, else the default profile.
    fn profile_for(&self, l: &Layers) -> Option<&Profile> {
        appearance::pick_profile(
            &self.profiles,
            l.profile_id.as_deref(),
            self.settings.default_profile_id.as_deref(),
        )
    }

    fn theme_id_of(&self, l: &Layers, preview: Option<&str>, active: bool) -> String {
        appearance::theme_id_for(
            &self.settings,
            self.profile_for(l),
            &l.overrides,
            preview,
            active,
        )
    }

    fn apply_to_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut ids: Vec<PaneId> = self.ws.panes().map(|(id, _)| id).collect();
        ids.extend(self.docks.iter().map(|d| d.id));
        self.apply_to_pane_ids(&ids, window, cx);
    }

    pub(crate) fn window_id_hint(&self, _cx: &gpui::App) -> gpui::WindowId {
        self.window_id
    }

    fn owns_window_globals(&self, window: &Window, cx: &gpui::App) -> bool {
        crate::window_hub::is_active_window_for_globals(window, cx)
    }

    /// Publish this window's own gate: the keyboard owner the terminals of this window consult,
    /// the container Tab stays in, and whether a layer / dialog is open (tooltips, Files
    /// questions). Per window, so a dialog here never closes another window's terminals. Called
    /// from the event paths (`sync_focus_with`, each key), never from render.
    fn publish_gate(&mut self, window: &Window, cx: &mut Context<Self>) {
        let owner = self.focus_state(window, cx).owner();
        let container = self.active_container_for(owner, cx);
        let layers = self.layers_open(cx);
        let modals_open = !self.modals.is_empty();
        let before = crate::ui::focus::WindowGates::read(window, cx, |g| g.map(|g| g.modals_open));
        crate::ui::focus::WindowGates::update(window, cx, |g| {
            g.owner = Some(owner);
            g.container = container;
            g.dialog_open = layers > 0;
            g.modals_open = modals_open;
        });
        // The view windows cover their content while a question is open here: they draw again.
        if before != Some(modals_open) {
            crate::view_window::redraw_all(cx);
        }
    }

    /// How many layers are open over the content: dialogs, the palette, menus, the toolbar editor.
    fn layers_open(&self, cx: &gpui::App) -> usize {
        self.modals.len()
            + usize::from(self.palette_view.is_some())
            + usize::from(self.active_menu.is_some())
            + usize::from(self.sidebar.read(cx).menu_open())
            + usize::from(self.toolbar_editor.is_some())
    }

    /// Re-apply this window's single-instance globals when this window becomes active so
    /// background windows cannot leave stale `WindowStatus`/palette values. (The keyboard gate is
    /// not one of them: every window has its own, `publish_gate`.)
    pub(crate) fn sync_window_globals(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.publish_gate(window, cx);
        if !self.owns_window_globals(window, cx) {
            return;
        }
        cx.set_global(self.palette);
        cx.set_global(app::ToastHostGlobal(self.toasts.downgrade()));
        self.publish_tab_theme(window, cx);
        self.sync_window_effect(window, cx);
        self.ensure_images(window, cx);
    }

    fn apply_to_pane_ids(&mut self, ids: &[PaneId], window: &mut Window, cx: &mut Context<Self>) {
        // The window effect and the pictures follow the settings of the tab now shown. When the
        // window's look changed, every pane of the tab is refilled, not only the ones asked for.
        self.publish_tab_theme(window, cx);
        let changed = self.sync_window_effect(window, cx);
        self.ensure_images(window, cx);
        let mut all: Vec<PaneId> = self.ws.panes().map(|(id, _)| id).collect();
        all.extend(self.docks.iter().map(|d| d.id));
        for id in look::panes_to_refresh(changed, ids, &all) {
            let Some((s, t)) = self.pane_look(id, cx) else {
                continue;
            };
            if let Some(ps) = self.pane_any(id) {
                match &ps.view {
                    Pane::Local(v) => v.update(cx, |v, cx| v.apply(&s, t, window, cx)),
                    Pane::Ssh(v) => v.update(cx, |v, cx| v.apply(&s, t, window, cx)),
                    Pane::Stream(v) => v.update(cx, |v, cx| v.apply(&s, t, window, cx)),
                    Pane::RemoteDesktop(v) => v.update(cx, |v, cx| v.apply(&s, t, cx)),
                    Pane::Notice(_) => {}
                }
            }
        }
        self.sync_prod_firewalls(cx);
        self.sync_files_prod_locks(cx);
    }

    fn save_extra(&self, key: &'static str, value: serde_json::Value, cx: &mut Context<Self>) {
        app::with_store(
            cx,
            move |s| s.store().set_setting_raw(key, value).ok(),
            |_, _, _| {},
        );
    }

    // ------------------------------------------------------------ tabs

    /// The terminal view of the active pane (for the self-test); an SSH pane has one once connected.
    pub fn active_view(&self, cx: &gpui::App) -> Option<Entity<TerminalView>> {
        self.ws.active_pane()?.1.view.terminal(cx)
    }

    /// Active live SSH connection (if the focused pane is an open SSH shell).
    pub fn active_ssh_target(&self, cx: &gpui::App) -> Option<crate::keygen_ui::ActiveSshTarget> {
        let (_, p) = self.ws.active_pane()?;
        let Pane::Ssh(v) = &p.view else {
            return None;
        };
        let (label, conn) = v.read(cx).active_connection()?;
        Some(crate::keygen_ui::ActiveSshTarget { label, conn })
    }

    /// Surface a rate-limited trigger alert toast from any terminal pane.
    fn trigger_alert(&mut self, rule_name: String, cx: &mut Context<Self>) {
        self.toast(ToastLevel::Info, format!("Trigger: {rule_name}"), cx);
    }

    fn active_right_drawer_width(&self, window: &Window) -> f32 {
        if self.ai_panel_visible || self.widgets_panel_visible {
            right_drawer_width(f32::from(window.viewport_size().width))
        } else {
            0.0
        }
    }

    fn status_bar_height(&self) -> f32 {
        if crate::status_bar::enabled(&self.settings) {
            crate::status_bar::HEIGHT
        } else {
            0.0
        }
    }

    /// The widths the two sides are drawn at (0 for a side that is not drawn): the remembered
    /// ones, shrunk together when they would not leave the terminal its least width.
    pub(crate) fn drawn_side_widths(&self, window: &Window) -> (f32, f32) {
        // The attached toolbar on the left or the right is not part of the room.
        let ins = self.rail_insets();
        let room = f32::from(window.viewport_size().width)
            - ins.left
            - ins.right
            - self.active_right_drawer_width(window);
        let open = |side: crate::left_panel::Side, w: f32| {
            (self.sidebar_visible && self.panel.sides.get(side).is_some()).then_some(w)
        };
        crate::left_panel::fit_sides(
            room,
            open(crate::left_panel::Side::Left, self.sidebar_width),
            open(crate::left_panel::Side::Right, self.right_width),
        )
    }

    /// The height the bottom dock's body is drawn at (0 when it is not drawn: nothing docked
    /// there, or the sides collapsed): the user's height fitted to the window
    /// (`left_panel::bottom_height`, its grip left out of the room). Taken from the terminal area
    /// and both sides, never from the tab bar, toolbars or status bar (a toolbar attached left or
    /// right runs the body's whole height beside the dock: `left_panel::bottom_span`).
    /// Height the bottom dock would take if `sidebar_visible` were true (0 when no bottom dock is
    /// configured or the window is too short to draw it).
    pub(crate) fn bottom_fit_height(&self, window: &Window) -> f32 {
        if self.panel.sides.bottom.is_none() {
            return 0.0;
        }
        let ins = self.rail_insets();
        let room = self.body_rect(window).h - ins.top - ins.bottom - crate::ui::split::GRIP_WIDTH;
        crate::left_panel::bottom_height(self.bottom_height, room)
    }

    pub(crate) fn bottom_drawn_height(&self, window: &Window) -> f32 {
        if !self.sidebar_visible {
            return 0.0;
        }
        self.bottom_fit_height(window)
    }

    /// Where the bottom dock runs across the window (window x, from and to): between a toolbar
    /// attached left or right and the other edge, else the whole width
    /// (`left_panel::bottom_span`).
    pub(crate) fn bottom_span(&self, window: &Window) -> (f32, f32) {
        let ins = self.rail_insets();
        crate::left_panel::bottom_span(f32::from(window.viewport_size().width), ins.left, ins.right)
    }

    /// What the bottom dock takes from the body's height: its body and its grip (0 when it is
    /// not drawn).
    pub(crate) fn bottom_taken(&self, window: &Window) -> f32 {
        let h = self.bottom_drawn_height(window);
        if h > 0.0 {
            h + crate::ui::split::GRIP_WIDTH
        } else {
            0.0
        }
    }

    fn fleet_diff_drawn_height(&self, window: &Window) -> f32 {
        if !self.fleet_diff_visible {
            return 0.0;
        }
        crate::fleet_diff_panel::clamp_height(
            self.fleet_diff_height,
            f32::from(window.viewport_size().height),
        )
    }

    fn fleet_diff_taken(&self, window: &Window) -> f32 {
        let h = self.fleet_diff_drawn_height(window);
        if h > 0.0 {
            h + crate::ui::split::GRIP_WIDTH
        } else {
            0.0
        }
    }

    fn content_size(&self, window: &Window) -> gpui::Size<gpui::Pixels> {
        let r = self.tile_rect(window);
        gpui::size(px(r.w), px(r.h))
    }

    /// The tiled area from the window's size: the toolbar where it is attached, each side (and
    /// its grip) only while it is drawn, the drawer, the bars (`rail_place::tile_rect`).
    fn tile_rect(&self, window: &Window) -> Rect {
        let vp = window.viewport_size();
        let (l, r) = self.drawn_side_widths(window);
        let t = crate::rail_place::tile_rect(
            (f32::from(vp.width), f32::from(vp.height)),
            TAB_BAR_HEIGHT + self.toolbar_height(),
            self.status_bar_height() + self.bottom_taken(window) + self.fleet_diff_taken(window),
            self.rail_insets(),
            l,
            r,
            self.active_right_drawer_width(window),
            tiles::DIVIDER,
        );
        Rect::new(t.x, t.y, t.w, t.h)
    }

    /// The logging (or casting) mark of one pane: `REC` while it records, a failure, or "log off"
    /// for a pane the user stopped logging that the settings would otherwise log
    /// (`streams::logging::tab_badge`).
    fn pane_log_badge(&self, id: PaneId, cx: &gpui::App) -> Option<&'static str> {
        let ps = self.ws.pane(id)?;
        let v = ps.view.terminal(cx)?;
        let vr = v.read(cx);
        crate::streams::logging::tab_badge(
            &vr.log_status(),
            vr.is_casting(),
            ps.log.excluded(&self.settings.session_log),
        )
    }

    fn build_status_bar(&self, cx: &Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let model = self.status_bar_model(cx)?;
        let root_transfers = cx.weak_entity();
        let root_sync = cx.weak_entity();
        let root_log = cx.weak_entity();
        Some(crate::status_bar::render_status_bar(
            &model,
            &self.palette,
            Some(move |window: &mut Window, cx: &mut gpui::App| {
                // The running count brings up the file list whose strip shows a running
                // transfer (History when only Files panes run); a second click never hides it.
                let _ = root_transfers.update(cx, |this, cx| {
                    this.show_running_transfers(window, cx);
                });
            }),
            Some(move |window: &mut Window, cx: &mut gpui::App| {
                let _ = root_sync.update(cx, |this, cx| {
                    this.open_dialog(DialogKind::Sync, window, cx);
                });
            }),
            Some(move |_window: &mut Window, cx: &mut gpui::App| {
                let _ = root_log.update(cx, |this, cx| {
                    this.toggle_logging(cx);
                });
            }),
        ))
    }

    fn status_bar_model(&self, cx: &gpui::App) -> Option<crate::status_bar::StatusBarModel> {
        if !crate::status_bar::enabled(&self.settings) {
            return None;
        }
        let (protocol, destination, grid, scrollback, logging) =
            if let Some((_, ps)) = self.ws.active_pane() {
                let (protocol, destination) = match &ps.view {
                    Pane::Local(_) => {
                        let dest = if ps.open_label.is_empty() {
                            ps.title.clone()
                        } else {
                            ps.open_label.clone()
                        };
                        ("Local".to_string(), dest)
                    }
                    Pane::Ssh(v) => {
                        let vr = v.read(cx);
                        let proto = if vr.is_files_pane() { "Files" } else { "SSH" };
                        (proto.to_string(), vr.target_display())
                    }
                    Pane::Stream(v) => {
                        let vr = v.read(cx);
                        (vr.protocol_label().to_string(), vr.target_display())
                    }
                    Pane::RemoteDesktop(v) => {
                        let vr = v.read(cx);
                        (vr.protocol_label().to_string(), vr.current_label())
                    }
                    Pane::Notice(_) => ("Notice".to_string(), ps.title.clone()),
                };
                let (grid, scrollback, logging) = match ps.view.terminal(cx) {
                    Some(tv) => {
                        let tr = tv.read(cx);
                        (
                            tr.grid_size(),
                            tr.scrollback_offset(),
                            tr.log_status().badge().is_some(),
                        )
                    }
                    None => (None, 0, false),
                };
                (protocol, destination, grid, scrollback, logging)
            } else {
                (String::new(), String::new(), None, 0, false)
            };
        let active_transfers = crate::window_hub::active_transfers_across_windows_with_local(
            Some((self.window_id, self.unified_active_transfers(cx))),
            cx,
        );
        let logging_stopped = self.ws.active_pane().is_some_and(|(_, ps)| {
            ps.view.terminal(cx).is_some() && ps.log.excluded(&self.settings.session_log)
        });
        let casting = self
            .ws
            .active_pane()
            .and_then(|(_, ps)| ps.view.terminal(cx))
            .is_some_and(|v| v.read(cx).is_casting());
        let sync_indicator = if self.is_temporary_session(cx) {
            None
        } else {
            let auto_on = crate::sync_ui::sync_auto_sync_of(&self.settings);
            let has_path = !crate::sync_ui::sync_path_of(&self.settings).is_empty();
            let auto_state = cx
                .try_global::<crate::sync_auto::SyncAutoGlobal>()
                .map(|g| g.state.clone())
                .unwrap_or_default();
            let waiting = cx
                .try_global::<crate::sync_auto::SyncAutoGlobal>()
                .and_then(|g| g.waiting.badge());
            crate::sync_auto::status_badge(&auto_state, auto_on, has_path).or(waiting)
        };
        Some(crate::status_bar::StatusBarModel::build(
            crate::status_bar::StatusBarInput {
                protocol,
                destination,
                grid,
                scrollback,
                logging,
                logging_stopped,
                casting,
                broadcast: self.effective_broadcast(cx).scope(),
                active_transfers,
                sync_indicator,
            },
        ))
    }

    /// The tiled area in window coordinates: as last painted, else estimated from the window.
    fn tile_area(&self, window: &Window) -> Rect {
        if let Some(r) = self.measured.get() {
            return r;
        }
        self.tile_rect(window)
    }

    /// The same area with its own corner as the origin (what the panes are laid out in).
    fn tile_box(&self, window: &Window) -> Rect {
        let a = self.tile_area(window);
        Rect::new(0.0, 0.0, a.w, a.h)
    }

    /// Where a new pane would sit, as the size it would have; None (with a message) when it
    /// cannot be placed: the pane to split is gone, or there is no room for two minimum panes.
    fn plan_placement(
        &mut self,
        id: PaneId,
        at: Placement,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Size<gpui::Pixels>> {
        if let Placement::ReplaceInPlace(target) = at {
            let area = self.tile_box(window);
            let tab = self
                .ws
                .tab_index_of(target)
                .and_then(|i| self.ws.tabs.get(i))?;
            let r = tab
                .layout
                .as_ref()
                .and_then(|l| l.rect_of(area, target))
                .or_else(|| tab.floating_pane(target).map(|fp| fp.rect.to_pixels(area)))?;
            return Some(gpui::size(px(r.w), px(r.h)));
        }
        let Placement::Split { target, axis } = at else {
            return Some(self.content_size(window));
        };
        let area = self.tile_box(window);
        let Some(layout) = self
            .ws
            .tab_index_of(target)
            .and_then(|i| self.ws.tabs.get(i))
            .and_then(|t| t.layout.clone())
        else {
            self.toast(
                ToastLevel::Info,
                "The pane was closed or floating, so the split was not opened.".into(),
                cx,
            );
            return None;
        };
        let fits = layout
            .rect_of(area, target)
            .is_some_and(|r| tiles::can_split(r, axis));
        let mut after = layout;
        if !fits || !after.split_leaf(target, axis, id) {
            self.toast(
                ToastLevel::Info,
                "There is not enough room to split this pane.".into(),
                cx,
            );
            return None;
        }
        let r = after.rect_of(area, id)?;
        Some(gpui::size(px(r.w), px(r.h)))
    }

    #[cfg(all(test, not(windows)))]
    #[allow(clippy::too_many_arguments)]
    fn push_tab(
        &mut self,
        id: PaneId,
        view: Pane,
        title: String,
        bookmark_id: Option<String>,
        layers: Layers,
        log: LogMeta,
        history_target: Option<(String, String, &'static str)>,
        sub: Subscription,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let state = PaneState {
            view,
            title: title.clone(),
            osc: String::new(),
            bookmark_id,
            fingerprint: None,
            layers,
            log,
            private: false,
            quick_text: None,
            open_label: title,
            activity: Default::default(),
            history_target,
            broadcast_opt_out: false,
            origin: LocalOrigin::DefaultShell,
            _sub: Some(sub),
        };
        self.push_state_tab(id, state, at, window, cx)
    }

    fn push_state_tab(
        &mut self,
        id: PaneId,
        state: PaneState,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if at == Placement::Dock {
            let Some(sub) = state._sub else {
                return false;
            };
            return self.install_dock(
                id,
                state.view,
                state.title,
                state.bookmark_id,
                state.layers,
                state.log,
                sub,
                window,
                cx,
            );
        }
        let title = state.title.clone();
        let idx = match at {
            Placement::NewTab => {
                let tab_id = panes::alloc_tab_id();
                self.ws.push_tab(tab_id, title, id, state)
            }
            Placement::Split { target, axis } => {
                match self.ws.split_pane(target, axis, id, state) {
                    Some(i) => i,
                    None => return false,
                }
            }
            Placement::ReplaceInPlace(target) => {
                let Some((old, i)) = self.ws.replace_pane_in_place(target, id, state) else {
                    return false;
                };
                self.track_cleanup(&old.view, window, cx);
                drop(old);
                self.pending.drop_pane(target);
                i
            }
            Placement::Dock => return false,
        };
        match at {
            Placement::NewTab => self.select(idx, window, cx),
            Placement::Dock => {}
            Placement::Split { .. } => {
                if panes::split_shows_tab(self.ws.active, idx) {
                    self.select(idx, window, cx);
                } else {
                    // The user is on another tab by now: the pane joined its own tab (and is that
                    // tab's active pane); nothing here takes the shown tab or the keyboard.
                    self.sync_pane_visibility(cx);
                    self.sync_prod_firewalls(cx);
                    self.sync_files_prod_locks(cx);
                    self.refresh_titles(window, cx);
                }
                // The layout changed: every pane of the tab gets its new size once.
                self.apply_sizes(window, cx);
            }
            Placement::ReplaceInPlace(_) => {
                self.sync_unlock_dialog(window, cx);
                self.broadcast_reconcile(false, cx);
                if panes::split_shows_tab(self.ws.active, idx)
                    && self.focus_state(window, cx).keyboard_in_panes()
                {
                    self.select(idx, window, cx);
                } else {
                    self.refresh_titles(window, cx);
                }
                self.apply_sizes(window, cx);
                self.apply_to_panes(window, cx);
            }
        }
        self.schedule_session_save(cx);
        true
    }

    fn new_local_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let start_dir = self.start_dir_for_new_shell(cx);
        self.new_local_with(
            None,
            None,
            Layers::default(),
            None,
            None,
            start_dir,
            window,
            cx,
        );
    }

    pub(super) fn new_local_tab_with_profile(
        &mut self,
        profile: &nekoterm_core::shell::ShellProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let start_dir = self.start_dir_for_new_shell(cx);
        self.open_profile_at(profile, start_dir, Placement::NewTab, window, cx);
    }

    /// A shell from the shell list at `at`. The new pane's id, or None when it could not be placed.
    fn open_profile_at(
        &mut self,
        profile: &nekoterm_core::shell::ShellProfile,
        start_dir: Option<std::path::PathBuf>,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let local = crate::shell_picker::local_session_for(profile);
        self.new_local_at_with_kind(
            Some(local),
            Some(profile.kind),
            None,
            Layers::default(),
            None,
            None,
            start_dir,
            LocalOrigin::ShellProfile {
                id: profile.id.clone(),
                name: profile.name.clone(),
            },
            at,
            window,
            cx,
        )
    }

    /// Where a new local shell opened from the active pane starts, when the setting is on: the
    /// directory the operating system gives for what runs in that pane (`TerminalView::start_dir`).
    /// Nothing a program printed is consulted, and nothing is looked up on disk here (the spawn
    /// falls back to the default directory when it is not one). `None`: the default directory.
    fn start_dir_for_new_shell(&self, cx: &gpui::App) -> Option<std::path::PathBuf> {
        if !crate::shell_ui::new_in_cwd(&self.settings) {
            return None;
        }
        let (_, ps) = self.ws.active_pane()?;
        let Pane::Local(v) = &ps.view else {
            return None;
        };
        v.read(cx).start_dir().map(|d| d.into_path())
    }

    fn new_local_with(
        &mut self,
        local: Option<(nekoterm_store::model::LocalSession, String)>,
        bookmark_id: Option<String>,
        ov: Layers,
        log_overrides: Option<nekoterm_store::model::LogOverrides>,
        prefetched: Option<Connected>,
        start_dir: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_local_at(
            local,
            bookmark_id,
            ov,
            log_overrides,
            prefetched,
            start_dir,
            Placement::NewTab,
            window,
            cx,
        );
    }

    /// Build a `PaneState` for a local shell without inserting it yet.
    #[allow(clippy::too_many_arguments)]
    fn build_local_entry(
        &mut self,
        id: PaneId,
        size: gpui::Size<gpui::Pixels>,
        local: Option<(nekoterm_store::model::LocalSession, String)>,
        shell_kind: Option<nekoterm_core::shell::ShellKind>,
        bookmark_id: Option<String>,
        ov: Layers,
        log_overrides: Option<nekoterm_store::model::LogOverrides>,
        prefetched: Option<Connected>,
        start_dir: Option<std::path::PathBuf>,
        origin: LocalOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneState {
        // A prefetched shell is the plain default shell: no bookmark, no per-tab overrides.
        debug_assert!(
            prefetched.is_none()
                || (local.is_none() && bookmark_id.is_none() && ov == Layers::default()),
            "a prefetched shell can only serve a plain default local tab"
        );
        let title = local
            .as_ref()
            .map(|(_, t)| t.clone())
            .unwrap_or_else(|| shell_name(&self.settings));
        let app_settings = self.settings.clone();
        let ls = local.as_ref().map(|(l, _)| l.clone());
        let resolved_shell_kind = shell_kind.unwrap_or_else(|| {
            let explicit = ls
                .as_ref()
                .and_then(|l| l.shell.as_deref())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    app_settings
                        .default_shell
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                });
            match explicit {
                Some(prog) => crate::drop_escape::infer_shell_kind(prog),
                None => nekoterm_core::shell::default_profile().kind,
            }
        });
        let has_own_dir = ls
            .as_ref()
            .and_then(|l| l.start_directory.as_deref())
            .is_some_and(|d| !d.trim().is_empty());
        let post = ls.as_ref().and_then(flow::local_post_input);
        let launch = LocalLaunch {
            spec: Arc::new(move |c, r| {
                let mut spec = flow::local_spawn_spec(ls.as_ref(), &app_settings, c, r);
                // A bookmark's own start directory wins over the directory of the pane we came from
                // (the plain spec already holds the home directory, so look at the bookmark itself).
                if !has_own_dir && let Some(d) = &start_dir {
                    spec.cwd = Some(d.clone());
                }
                spec
            }),
            post_input: post,
            shell_kind: Some(resolved_shell_kind),
        };
        self.build_local_launch_entry(
            id,
            size,
            title,
            "local",
            bookmark_id,
            ov,
            log_overrides,
            prefetched,
            launch,
            origin,
            window,
            cx,
        )
    }

    /// Attach a new local PTY tab directly executing `docker exec` or `kubectl exec`.
    fn attach_container(
        &mut self,
        target: nekoterm_core::containers::AttachTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.attach_container_at(&target, Placement::NewTab, window, cx) {
            self.toast(ToastLevel::Error, e, cx);
        }
    }

    /// Attach a container shell at `at` (a restored placeholder's place, or a new tab). `Err`:
    /// the target did not pass the attach validators and nothing was started.
    fn attach_container_at(
        &mut self,
        target: &nekoterm_core::containers::AttachTarget,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Option<PaneId>, String> {
        let (base_spec, title) = nekoterm_core::containers::attach_spawn_spec(target, 80, 24)
            .map_err(|e| e.to_string())?;
        let origin = LocalOrigin::Container {
            target: crate::pane_origin::RestoreTarget::from_attach(target),
            title: title.clone(),
        };
        let (exec, args, cwd, env) = (base_spec.exec, base_spec.args, base_spec.cwd, base_spec.env);
        let launch = LocalLaunch {
            spec: Arc::new(move |c, r| nekoterm_core::SpawnSpec {
                exec: exec.clone(),
                args: args.clone(),
                cwd: cwd.clone(),
                env: env.clone(),
                cols: c,
                rows: r,
            }),
            post_input: None,
            shell_kind: Some(nekoterm_core::shell::ShellKind::Posix),
        };
        Ok(self.open_local_launch_at(
            title,
            "container",
            None,
            Layers::default(),
            None,
            None,
            launch,
            origin,
            at,
            window,
            cx,
        ))
    }

    /// Open a new local PTY tab for a discovered local VM or AWS SSM host.
    fn open_discovered_local(
        &mut self,
        title: String,
        connect: nekoterm_core::host_discovery::HostConnect,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) =
            self.open_discovered_local_at(title, &connect, Placement::NewTab, window, cx)
        {
            self.toast(ToastLevel::Error, e, cx);
        }
    }

    /// Open a discovered host at `at`. `Err`: the connect did not pass the discovery allow-list
    /// and nothing was started.
    fn open_discovered_local_at(
        &mut self,
        title: String,
        connect: &nekoterm_core::host_discovery::HostConnect,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Option<PaneId>, String> {
        let (base_spec, fallback_title) =
            nekoterm_core::host_discovery::local_spawn_spec(connect, 80, 24)
                .map_err(|e| e.to_string())?;
        let target = crate::pane_origin::RestoreTarget::from_connect(connect).ok_or_else(|| {
            "this host cannot be opened again from a saved description".to_string()
        })?;
        let tab_title = {
            let clean = nekoterm_core::host_discovery::sanitize_text(&title, 64);
            if clean.is_empty() {
                fallback_title
            } else {
                clean
            }
        };
        let shell_kind = if base_spec.exec.eq_ignore_ascii_case("wsl.exe") {
            Some(nekoterm_core::shell::ShellKind::Wsl)
        } else {
            Some(nekoterm_core::shell::ShellKind::Posix)
        };
        let origin = LocalOrigin::Discovered {
            target,
            title: tab_title.clone(),
        };
        let (exec, args, cwd, env) = (base_spec.exec, base_spec.args, base_spec.cwd, base_spec.env);
        let launch = LocalLaunch {
            spec: Arc::new(move |c, r| nekoterm_core::SpawnSpec {
                exec: exec.clone(),
                args: args.clone(),
                cwd: cwd.clone(),
                env: env.clone(),
                cols: c,
                rows: r,
            }),
            post_input: None,
            shell_kind,
        };
        Ok(self.open_local_launch_at(
            tab_title,
            "discovered",
            None,
            Layers::default(),
            None,
            None,
            launch,
            origin,
            at,
            window,
            cx,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn build_local_launch_entry(
        &mut self,
        id: PaneId,
        size: gpui::Size<gpui::Pixels>,
        title: String,
        kind: &'static str,
        bookmark_id: Option<String>,
        ov: Layers,
        log_overrides: Option<nekoterm_store::model::LogOverrides>,
        prefetched: Option<Connected>,
        launch: LocalLaunch,
        origin: LocalOrigin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneState {
        let meta = LogMeta {
            overrides: log_overrides,
            host: origin.log_host(),
            kind,
            title: title.clone(),
            stopped: false,
        };
        let mut settings = self.term_settings(&ov, cx);
        settings.log = meta.spec(&self.settings.session_log);
        let tid = self.theme_id_of(&ov, None, true).to_string();
        let theme = self.renderer_theme(&tid, settings.min_contrast);
        let (cols, rows) = estimate_grid_for(window, &settings.font, settings.font_size, size);
        let t = title.clone();
        let view = cx.new(|cx| {
            TerminalView::new_launch(settings, theme, t, launch, prefetched, cols, rows, cx)
        });
        let pane = Pane::Local(view);
        let sub = self.subscribe_pane(id, &pane, None, window, cx);
        PaneState {
            view: pane,
            title: title.clone(),
            osc: String::new(),
            bookmark_id,
            fingerprint: None,
            layers: ov,
            log: meta,
            private: false,
            quick_text: None,
            open_label: title,
            activity: Default::default(),
            history_target: None,
            broadcast_opt_out: false,
            origin,
            _sub: Some(sub),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_local_launch_at(
        &mut self,
        title: String,
        kind: &'static str,
        bookmark_id: Option<String>,
        ov: Layers,
        log_overrides: Option<nekoterm_store::model::LogOverrides>,
        prefetched: Option<Connected>,
        launch: LocalLaunch,
        origin: LocalOrigin,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let id = PaneId::alloc();
        let size = self.plan_placement(id, at, window, cx)?;
        let state = self.build_local_launch_entry(
            id,
            size,
            title,
            kind,
            bookmark_id,
            ov,
            log_overrides,
            prefetched,
            launch,
            origin,
            window,
            cx,
        );
        self.push_state_tab(id, state, at, window, cx).then_some(id)
    }

    /// A local shell pane at `at`. The new pane's id, or None when it could not be placed.
    #[allow(clippy::too_many_arguments)]
    fn new_local_at(
        &mut self,
        local: Option<(nekoterm_store::model::LocalSession, String)>,
        bookmark_id: Option<String>,
        ov: Layers,
        log_overrides: Option<nekoterm_store::model::LogOverrides>,
        prefetched: Option<Connected>,
        start_dir: Option<std::path::PathBuf>,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        self.new_local_at_with_kind(
            local,
            None,
            bookmark_id,
            ov,
            log_overrides,
            prefetched,
            start_dir,
            LocalOrigin::DefaultShell,
            at,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_local_at_with_kind(
        &mut self,
        local: Option<(nekoterm_store::model::LocalSession, String)>,
        shell_kind: Option<nekoterm_core::shell::ShellKind>,
        bookmark_id: Option<String>,
        ov: Layers,
        log_overrides: Option<nekoterm_store::model::LogOverrides>,
        prefetched: Option<Connected>,
        start_dir: Option<std::path::PathBuf>,
        origin: LocalOrigin,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let id = PaneId::alloc();
        let size = self.plan_placement(id, at, window, cx)?;
        let state = self.build_local_entry(
            id,
            size,
            local,
            shell_kind,
            bookmark_id,
            ov,
            log_overrides,
            prefetched,
            start_dir,
            origin,
            window,
            cx,
        );
        self.push_state_tab(id, state, at, window, cx).then_some(id)
    }

    fn open_ssh(
        &mut self,
        start: SshStart,
        saved: SavedSecrets,
        ov: Layers,
        log_overrides: Option<nekoterm_store::model::LogOverrides>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_ssh_at(
            start,
            saved,
            ov,
            log_overrides,
            Placement::NewTab,
            window,
            cx,
        );
    }

    /// Build a `PaneState` for an SSH session without inserting it yet.
    fn build_ssh_entry(
        &mut self,
        id: PaneId,
        size: gpui::Size<gpui::Pixels>,
        start: SshStart,
        saved: SavedSecrets,
        ov: Layers,
        log_overrides: Option<nekoterm_store::model::LogOverrides>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneState {
        // The report redacts what the log says about this host, user, title, jumps, and proxy.
        crate::report::seen::note_connection(
            &start.opts.target.host,
            &start.opts.target.user,
            &start.label,
        );
        for hop in &start.opts.jumps {
            crate::report::seen::note_connection(&hop.host, &hop.user, "");
        }
        match &start.opts.proxy {
            Some(
                nekoterm_core::ssh::Proxy::Socks5 { host, username, .. }
                | nekoterm_core::ssh::Proxy::HttpConnect { host, username, .. },
            ) => {
                crate::report::seen::note_connection(host, username.as_deref().unwrap_or(""), "");
            }
            Some(nekoterm_core::ssh::Proxy::Command { name: Some(n), .. }) => {
                crate::report::seen::note_connection(n, "", "");
            }
            _ => {}
        }
        // The size the view starts its terminal with (it is corrected once at its first paint).
        if self.owns_window_globals(window, cx) {
            cx.set_global(ContentArea(size));
        }
        let meta = LogMeta {
            overrides: log_overrides,
            host: start.opts.target.host.clone(),
            kind: "ssh",
            title: start.label.clone(),
            // A private tab writes no session log unless the user starts one from the tab.
            stopped: start.private,
        };
        let mut settings = self.term_settings(&ov, cx);
        settings.log = meta.spec(&self.settings.session_log);
        let tid = self.theme_id_of(&ov, None, true).to_string();
        let theme = self.renderer_theme(&tid, settings.min_contrast);
        let label = start.label.clone();
        let bookmark_id = start.bookmark_id.clone();
        let private = start.private;
        let target = format!(
            "{}@{}:{}",
            start.opts.target.user, start.opts.target.host, start.opts.target.port
        );
        let title_for_history = label.clone();
        let view = cx.new(|cx| SshView::new(start, saved, settings, theme, Some(size), window, cx));
        let pane = Pane::Ssh(view);
        let history_target = Some((title_for_history, target, "ssh"));
        let sub = self.subscribe_pane(id, &pane, history_target.as_ref(), window, cx);
        PaneState {
            view: pane,
            title: label.clone(),
            osc: String::new(),
            bookmark_id,
            fingerprint: None,
            layers: ov,
            log: meta,
            private,
            quick_text: None,
            open_label: label,
            activity: Default::default(),
            history_target,
            broadcast_opt_out: false,
            origin: LocalOrigin::DefaultShell,
            _sub: Some(sub),
        }
    }

    /// An SSH pane at `at`. The new pane's id, or None when it could not be placed.
    fn open_ssh_at(
        &mut self,
        start: SshStart,
        saved: SavedSecrets,
        ov: Layers,
        log_overrides: Option<nekoterm_store::model::LogOverrides>,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let id = PaneId::alloc();
        let size = self.plan_placement(id, at, window, cx)?;
        let private = start.private;
        let state = self.build_ssh_entry(id, size, start, saved, ov, log_overrides, window, cx);
        let placed = self.push_state_tab(id, state, at, window, cx).then_some(id);
        self.mark_private(placed, private, cx)
    }

    /// Record on a pane that was just placed that it is a private quick connect (the tab marker),
    /// and stop/discard any active `.cast` recording in that tab.
    fn mark_private(
        &mut self,
        pane: Option<PaneId>,
        private: bool,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        if let (Some(id), true) = (pane, private)
            && let Some(p) = self.ws.pane_mut(id)
        {
            p.private = true;
            let tab_panes: Vec<PaneId> = self
                .ws
                .tab_index_of(id)
                .and_then(|ti| self.ws.tabs.get(ti))
                .map(|t| t.all_panes())
                .unwrap_or_else(|| vec![id]);
            for pid in tab_panes {
                if let Some(ps) = self.ws.pane(pid)
                    && let Some(term_view) = ps.view.terminal(cx)
                    && term_view.read(cx).is_casting()
                {
                    term_view.update(cx, |v, _| {
                        let _ = v.discard_asciinema();
                    });
                }
            }
        }
        pane
    }

    /// A telnet or serial tab for `plan` (a bookmark, or quick-connect text).
    fn open_stream(&mut self, plan: StreamPlan, window: &mut Window, cx: &mut Context<Self>) {
        self.open_stream_at(plan, Placement::NewTab, window, cx);
    }

    /// Build a `PaneState` for a telnet or serial session without inserting it yet.
    fn build_stream_entry(
        &mut self,
        id: PaneId,
        size: gpui::Size<gpui::Pixels>,
        plan: StreamPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneState {
        crate::report::seen::note_connection(&plan.host(), "", &plan.label);
        if self.owns_window_globals(window, cx) {
            cx.set_global(ContentArea(size));
        }
        let ov = plan.terminal.clone();
        let meta = LogMeta {
            overrides: plan.log.clone(),
            host: plan.host(),
            kind: plan.kind().label(),
            title: plan.label.clone(),
            stopped: plan.private,
        };
        let mut settings = self.term_settings(&ov, cx);
        settings.log = meta.spec(&self.settings.session_log);
        let tid = self.theme_id_of(&ov, None, true).to_string();
        let theme = self.renderer_theme(&tid, settings.min_contrast);
        let private = plan.private;
        let (label, bookmark_id, target, kind) = (
            plan.label.clone(),
            plan.bookmark_id.clone(),
            plan.target(),
            plan.kind().label(),
        );
        let view = cx.new(|cx| StreamView::new(plan, settings, theme, Some(size), window, cx));
        let title = view.read(cx).title(cx);
        let pane = Pane::Stream(view);
        let history_target = Some((label, target, kind));
        let sub = self.subscribe_pane(id, &pane, history_target.as_ref(), window, cx);
        PaneState {
            view: pane,
            title: title.clone(),
            osc: String::new(),
            bookmark_id,
            fingerprint: None,
            layers: ov,
            log: meta,
            private,
            quick_text: None,
            open_label: title,
            activity: Default::default(),
            history_target,
            broadcast_opt_out: false,
            origin: LocalOrigin::DefaultShell,
            _sub: Some(sub),
        }
    }

    /// A telnet or serial pane at `at`. The new pane's id, or None when it could not be placed
    /// (the plan's password is released then).
    fn open_stream_at(
        &mut self,
        plan: StreamPlan,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let id = PaneId::alloc();
        let Some(size) = self.plan_placement(id, at, window, cx) else {
            plan.release_password();
            return None;
        };
        let private = plan.private;
        let state = self.build_stream_entry(id, size, plan, window, cx);
        let placed = self.push_state_tab(id, state, at, window, cx).then_some(id);
        self.mark_private(placed, private, cx)
    }

    /// A VNC or RDP remote desktop tab for `plan`.
    fn open_remote_desktop(
        &mut self,
        plan: RemoteDesktopPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_remote_desktop_at(plan, Placement::NewTab, window, cx);
    }

    /// A VNC or RDP remote desktop pane at `at`.
    fn open_remote_desktop_at(
        &mut self,
        plan: RemoteDesktopPlan,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        crate::report::seen::note_connection(plan.host(), &plan.username, &plan.label);
        let id = PaneId::alloc();
        let Some(size) = self.plan_placement(id, at, window, cx) else {
            plan.release_password();
            return None;
        };
        if self.owns_window_globals(window, cx) {
            cx.set_global(ContentArea(size));
        }
        let state = self.build_remote_desktop_entry(id, size, plan, window, cx);
        let private = state.private;
        let placed = self.push_state_tab(id, state, at, window, cx).then_some(id);
        self.mark_private(placed, private, cx)
    }

    pub(super) fn build_remote_desktop_entry(
        &mut self,
        id: PaneId,
        size: gpui::Size<gpui::Pixels>,
        plan: RemoteDesktopPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneState {
        let ov = plan.terminal.clone();
        let meta = LogMeta {
            overrides: None,
            host: plan.host.clone(),
            kind: plan.kind_label(),
            title: plan.label.clone(),
            stopped: true,
        };
        let settings = self.term_settings(&ov, cx);
        let tid = self.theme_id_of(&ov, None, true).to_string();
        let theme = self.renderer_theme(&tid, settings.min_contrast);
        let private = plan.private;
        let (label, bookmark_id, target, kind) = (
            plan.label.clone(),
            plan.bookmark_id.clone(),
            plan.target(),
            plan.kind_label(),
        );
        let view =
            cx.new(|cx| RemoteDesktopView::new(plan, settings, theme, Some(size), window, cx));
        let title = view.read(cx).title();
        let pane = Pane::RemoteDesktop(view);
        let history_target = Some((label, target, kind));
        let sub = self.subscribe_pane(id, &pane, history_target.as_ref(), window, cx);
        PaneState {
            view: pane,
            title: title.clone(),
            osc: String::new(),
            bookmark_id,
            fingerprint: None,
            layers: ov,
            log: meta,
            private,
            quick_text: None,
            open_label: title,
            activity: Default::default(),
            history_target,
            broadcast_opt_out: false,
            origin: LocalOrigin::DefaultShell,
            _sub: Some(sub),
        }
    }

    /// Run `f` on the active pane when it is a telnet or serial session (the palette's bar actions).
    fn with_stream(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut StreamView, &mut Context<StreamView>),
    ) {
        if let Some((
            _,
            PaneState {
                view: Pane::Stream(v),
                ..
            },
        )) = self.ws.active_pane()
        {
            v.update(cx, f);
        }
    }

    /// Change a pane's logging origin and give its view the spec the next session starts with
    /// (the running log is untouched). No-op for a pane that is gone.
    fn update_log(&mut self, pane: PaneId, f: impl FnOnce(&mut LogMeta), cx: &mut Context<Self>) {
        let global = self.settings.session_log.clone();
        let Some(ps) = self.pane_any_mut(pane) else {
            return;
        };
        f(&mut ps.log);
        let spec = ps.log.spec(&global);
        ps.view.set_log_spec(spec, cx);
    }

    /// Start or stop logging the active pane's session.
    fn toggle_logging(&mut self, cx: &mut Context<Self>) {
        let Some((id, ps)) = self.ws.active_pane() else {
            return;
        };
        let Some(view) = ps.view.terminal(cx) else {
            self.toast(
                ToastLevel::Info,
                "This tab has no running session to log yet.".into(),
                cx,
            );
            return;
        };
        if !view.read(cx).session_live() {
            // Nothing is left to record: starting would create an empty file for a dead session.
            self.toast(
                ToastLevel::Info,
                "This session has ended, so there is nothing to log. Reconnect first.".into(),
                cx,
            );
            return;
        }
        let (meta, global) = (ps.log.clone(), self.settings.session_log.clone());
        // One answer to "is it logging?": the live log handle (`LogStatus`), failed or not.
        if view.read(cx).log_status() != crate::streams::logging::LogStatus::Off {
            view.update(cx, |v, cx| {
                v.stop_logging();
                cx.notify();
            });
            // Remembered for the session: a reconnect or a restarted shell does not start it again.
            self.update_log(id, |l| l.stopped = true, cx);
            self.toast(ToastLevel::Info, "Stopped logging this tab.".into(), cx);
        } else {
            let spec = meta.spec_forced(&global);
            let r = view.update(cx, |v, cx| {
                let r = v.start_logging(&spec);
                cx.notify();
                r
            });
            match r {
                Ok(p) => {
                    self.update_log(id, |l| l.stopped = false, cx);
                    // The file name only; "Open the log folder" shows where it is.
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.toast(ToastLevel::Success, format!("Logging to {name}"), cx);
                }
                Err(e) => self.toast(ToastLevel::Error, e, cx),
            }
        }
        cx.notify();
    }

    /// A pane reconnects from its bookmark, which may have been edited since it opened: its
    /// logging origin (overrides, host, title) follows it, and the view gets the spec the new
    /// session will start with. The "stopped" choice stays.
    fn refresh_log_meta(
        &mut self,
        pane: PaneId,
        overrides: Option<nekoterm_store::model::LogOverrides>,
        host: String,
        title: String,
        cx: &mut Context<Self>,
    ) {
        self.update_log(
            pane,
            |l| {
                l.overrides = overrides;
                l.host = host;
                l.title = title;
            },
            cx,
        );
    }

    /// A History row's Show in folder: open `dir` in the system file manager, off the UI thread
    /// (a folder on a network share can hang); a folder that is gone, or a manager that fails,
    /// says so in a toast. Nothing is created or changed.
    pub(crate) fn show_in_folder(&mut self, dir: std::path::PathBuf, cx: &mut Context<Self>) {
        let (tx, rx) = futures::channel::oneshot::channel();
        let shown = dir.clone();
        // If the thread cannot start, `tx` is dropped with the closure and the receiver says so.
        let _ = std::thread::Builder::new()
            .name("show-in-folder".into())
            .spawn(move || {
                let r = if shown.is_dir() {
                    nekoterm_core::platform::open_in_file_manager(&shown)
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "the folder is not there any more",
                    ))
                };
                let _ = tx.send(r);
            });
        cx.spawn(async move |this, cx| {
            let r = rx.await;
            let _ = this.update(cx, |this, cx| match r {
                Ok(Ok(())) => {}
                Ok(Err(e)) => this.toast(
                    ToastLevel::Error,
                    format!("Could not open {}: {e}", dir.display()),
                    cx,
                ),
                Err(_) => this.toast(
                    ToastLevel::Error,
                    format!("Could not open {}", dir.display()),
                    cx,
                ),
            });
        })
        .detach();
    }

    fn open_log_folder(&mut self, cx: &mut Context<Self>) {
        let dir = self
            .ws
            .active_pane()
            .map(|(_, p)| p.log.directory(&self.settings.session_log))
            .unwrap_or_else(crate::streams::logging::default_directory);
        // Off the UI thread: looking at a folder on a network share can hang.
        let done = crate::streams::logging::open_folder(dir.clone());
        cx.spawn(async move |this, cx| {
            let r = done.await;
            let _ = this.update(cx, |this, cx| match r {
                Ok(Ok(())) => {}
                Ok(Err(e)) => this.toast(
                    ToastLevel::Error,
                    format!("Could not open {}: {e}", dir.display()),
                    cx,
                ),
                Err(_) => this.toast(
                    ToastLevel::Error,
                    format!("Could not open {}", dir.display()),
                    cx,
                ),
            });
        })
        .detach();
    }

    fn toggle_asciinema_record(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, ps)) = self.ws.active_pane() else {
            return;
        };
        if self.pane_is_private(id) {
            if let Some(view) = ps.view.terminal(cx)
                && view.read(cx).is_casting()
            {
                view.update(cx, |v, _| {
                    let _ = v.discard_asciinema();
                });
                self.apply_sizes(window, cx);
                cx.notify();
            }
            self.toast(
                ToastLevel::Info,
                "Terminal recording is disabled in Private tabs.".into(),
                cx,
            );
            return;
        }
        let Some(view) = ps.view.terminal(cx) else {
            self.toast(
                ToastLevel::Info,
                "This tab has no terminal session to record yet.".into(),
                cx,
            );
            return;
        };
        let title = ps.title.clone();
        if view.read(cx).is_casting() {
            let bytes = view.update(cx, |v, _| v.stop_asciinema());
            self.apply_sizes(window, cx);
            cx.notify();
            if let Some(bytes) = bytes {
                self.save_asciinema_bytes(bytes, cx);
            }
        } else {
            if !view.read(cx).session_live() {
                self.toast(
                    ToastLevel::Info,
                    "This session has ended, so there is nothing to record.".into(),
                    cx,
                );
                return;
            }
            view.update(cx, |v, _| v.start_asciinema(Some(&title)));
            self.apply_sizes(window, cx);
            cx.notify();
            self.toast(
                ToastLevel::Info,
                "Recording terminal (.cast). Run \"Record terminal (.cast)\" again to stop and save."
                    .into(),
                cx,
            );
        }
    }

    fn export_asciinema(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, ps)) = self.ws.active_pane() else {
            return;
        };
        if self.pane_is_private(id) {
            self.toast(
                ToastLevel::Info,
                "Exporting a recording is disabled in Private tabs.".into(),
                cx,
            );
            return;
        }
        let Some(view) = ps.view.terminal(cx) else {
            self.toast(
                ToastLevel::Info,
                "This tab has no terminal text to export yet.".into(),
                cx,
            );
            return;
        };
        let title = ps.title.clone();
        let Some(bytes) = view.read(cx).export_asciinema_snapshot(Some(&title)) else {
            self.toast(
                ToastLevel::Info,
                "This tab has no terminal text to export yet.".into(),
                cx,
            );
            return;
        };
        self.save_asciinema_bytes(bytes, cx);
    }

    fn save_asciinema_bytes(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        let dir = nekoterm_store::default_export_dir();
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let (y, m, d) = crate::import_export::civil_from_unix(now_secs);
        let suggested = format!("nekoterm-recording-{y:04}{m:02}{d:02}.cast");
        let rx = cx.prompt_for_new_path(&dir, Some(&suggested));
        cx.spawn(async move |this, cx| {
            let picked = match rx.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => return,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.toast(
                            ToastLevel::Error,
                            format!("Could not open save dialog: {e}"),
                            cx,
                        );
                    });
                    return;
                }
                Err(_) => return,
            };
            let write_path = picked.clone();
            let res = cx
                .background_executor()
                .spawn(async move {
                    nekoterm_core::terminal::asciinema::write_cast_atomic(&write_path, &bytes)
                })
                .await;
            let _ = this.update(cx, |this, cx| match res {
                Ok(()) => {
                    let name = picked
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "recording.cast".into());
                    this.toast(
                        ToastLevel::Success,
                        format!("Saved recording to {name}"),
                        cx,
                    );
                }
                Err(e) => {
                    this.toast(
                        ToastLevel::Error,
                        format!("Could not save recording: {e}"),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// The user pressed "Save password" in a pane's notice bar. The pane keeps the offer until this
    /// reports an outcome (`SshView::offer_result`); the secret moves into the background closure
    /// and is dropped (zeroised) there. The store checks that the bookmark still points where the
    /// login went (invariant 2, `nekoterm_store::binding`). A locked or missing vault queues the
    /// save behind the unlock dialog instead of losing the password.
    fn save_password(
        &mut self,
        pane: PaneId,
        bookmark_id: Option<String>,
        dest: nekoterm_store::Destination,
        secret: nekoterm_core::ssh::Secret,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = bookmark_id else { return };
        let Some(svc) = app::services(cx) else { return };
        let bm = id.clone();
        app::bg_in(
            window,
            cx,
            move || -> Result<(), nekoterm_store::Error> {
                let ss = svc.secret_store()?;
                svc.store().save_secret(
                    &*ss,
                    &nekoterm_store::SecretKey::password(&id),
                    &nekoterm_store::SecretString::new(secret.expose()),
                    Some(&dest),
                )
            },
            move |root: &mut Root, r, window, cx| {
                // The offer may be gone by now (the vault locked while the save ran, the user
                // pressed "Not now", the tab closed): then there is nothing to wait for an unlock
                // for, and no Unlock dialog is opened on its behalf.
                let offer_alive = root
                    .pane_any(pane)
                    .is_some_and(|p| matches!(&p.view, Pane::Ssh(v) if v.read(cx).has_offer()));
                let outcome = match r {
                    Ok(()) => {
                        root.toast(ToastLevel::Success, "Password saved.".into(), cx);
                        OfferResult::Saved
                    }
                    Err(nekoterm_store::Error::DestinationChanged { was, now }) => {
                        root.toast(ToastLevel::Warning, format!("The password was not saved. It was typed for {was}, and this bookmark no longer connects there (it now goes to {now}). A password is only saved for the host it was typed for."), cx);
                        OfferResult::Moved
                    }
                    Err(
                        nekoterm_store::Error::VaultLocked
                        | nekoterm_store::Error::VaultNotInitialised
                        | nekoterm_store::Error::VaultChanged,
                    ) if !offer_alive => OfferResult::UnlockCancelled,
                    Err(
                        nekoterm_store::Error::VaultLocked
                        | nekoterm_store::Error::VaultNotInitialised
                        | nekoterm_store::Error::VaultChanged,
                    ) => {
                        let label = root
                            .pane_any(pane)
                            .map(|p| p.title.clone())
                            .unwrap_or_default();
                        root.pending.push(PendingConnect {
                            bookmark_id: bm,
                            dest: Dest::SaveOffer(pane),
                            label,
                            expect: None,
                        });
                        // The offer waits only if the dialog is really open; if it could not be
                        // opened the queue was dropped and the offer is a plain offer again.
                        let opened = root.open_unlock(String::new(), window, cx);
                        root.sync_focus(window, cx);
                        if opened {
                            OfferResult::WaitingForUnlock
                        } else {
                            OfferResult::UnlockCancelled
                        }
                    }
                    Err(e) => {
                        let m = app::describe_store_error(&e);
                        root.toast(
                            ToastLevel::Error,
                            format!("Could not save the password: {m}"),
                            cx,
                        );
                        OfferResult::Failed
                    }
                };
                root.tell_offer(pane, outcome, cx);
            },
        );
    }

    fn tell_offer(&mut self, pane: PaneId, r: OfferResult, cx: &mut Context<Self>) {
        if let Some(PaneState {
            view: Pane::Ssh(v), ..
        }) = self.pane_any(pane)
        {
            let v = v.clone();
            v.update(cx, |v, cx| v.offer_result(r, cx));
        }
    }

    /// A bookmark was edited, imported over or deleted: an open "Save password" offer whose
    /// bookmark no longer points where the login went is withdrawn.
    fn revalidate_offers(&mut self, cx: &mut Context<Self>) {
        let offers: Vec<(PaneId, String, nekoterm_store::Destination)> = self
            .ws
            .panes()
            .chain(self.docks.iter().map(|d| (d.id, &d.state)))
            .filter_map(|(id, p)| match &p.view {
                Pane::Ssh(v) => v.read(cx).offer_target().map(|(b, d)| (id, b, d)),
                Pane::Local(_) | Pane::Stream(_) | Pane::RemoteDesktop(_) | Pane::Notice(_) => None,
            })
            .collect();
        if offers.is_empty() {
            return;
        }
        app::with_store(
            cx,
            move |s| {
                offers
                    .into_iter()
                    .filter(|(_, b, d)| {
                        s.store()
                            .bookmark_destination(b)
                            .map(|now| now != *d)
                            .unwrap_or(true)
                    })
                    .map(|(t, _, _)| t)
                    .collect::<Vec<PaneId>>()
            },
            |root: &mut Root, moved, cx| {
                for p in moved.unwrap_or_default() {
                    root.tell_offer(p, OfferResult::Moved, cx);
                }
            },
        );
    }

    /// A pane asks for the keyboard (a prompt appeared, it connected, ...). Granted only to the
    /// active pane of the active tab, and then only by `sync_focus` and only if nothing above the
    /// tab owns the keyboard. A pane in a background tab just gets its attention marker (derived at
    /// render time).
    fn pane_wants_focus(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        // A prompt appearing, a connect finishing, a session ending: who is at a terminal changed.
        self.broadcast_reconcile(true, cx);
        if self.ws.pane(pane).is_none() {
            return;
        }
        // A pane that merely asks (a prompt arrived, the login finished) does not take the keyboard
        // from a layer the user is typing in (ui/focus.rs rule 5).
        let user_elsewhere = matches!(
            self.focus_state(window, cx).owner(),
            Layer::Sidebar
                | Layer::QuickConnect
                | Layer::AiPanel
                | Layer::WidgetsPanel
                | Layer::FleetDiff
        );
        if !user_elsewhere && self.ws.is_active(pane) {
            self.intent = Some(Intent::ActivePane);
        }
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// A pane's session said something worth a toast. A pane that is gone says nothing.
    fn pane_notice(&mut self, pane: PaneId, text: String, cx: &mut Context<Self>) {
        self.broadcast_reconcile(true, cx);
        if self.ws.pane(pane).is_some() {
            self.toast(ToastLevel::Warning, text, cx);
        }
    }

    /// A terminal notification (`OSC 9`, `OSC 777`, `OSC 99`) arrived from `pane`. Show a toast
    /// naming the tab when allowed by `ui.notifications` (never leaking raw untrusted text to logs).
    fn pane_notification(
        &mut self,
        pane: PaneId,
        title: &str,
        body: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.ws.tab_index_of(pane) else {
            return;
        };
        let zoomed = self.ws.tabs.get(tab).and_then(|t| t.zoomed);
        let shown = crate::tab_activity::on_screen(tab == self.ws.active, zoomed, pane);
        let focused_active = shown && self.ws.is_active(pane);
        let mode = crate::notifications::chosen(&self.settings);
        if !crate::notifications::should_notify(mode, focused_active, window.is_window_active()) {
            return;
        }
        let tab_label = self
            .ws
            .tabs
            .get(tab)
            .map(|t| t.title.as_str())
            .unwrap_or("Terminal");
        let text = crate::notifications::format_toast(tab_label, title, body);
        if !text.is_empty() {
            self.toast(ToastLevel::Info, text, cx);
        }
    }

    /// A pane printed output that changed its screen, or rang the bell: mark it when its tab is
    /// not the one on screen (`tab_activity`). A docked pane is in no tab and gets no mark.
    fn pane_activity(&mut self, pane: PaneId, bell: bool, cx: &mut Context<Self>) {
        use crate::tab_activity::Signal;
        let Some(tab) = self.ws.tab_index_of(pane) else {
            return;
        };
        // A pane hidden behind a zoom in the shown tab is not on screen: it gets a mark.
        let zoomed = self.ws.tabs.get(tab).and_then(|t| t.zoomed);
        let shown = crate::tab_activity::on_screen(tab == self.ws.active, zoomed, pane);
        let enabled = crate::tab_activity::enabled(&self.settings);
        let signal = if bell { Signal::Bell } else { Signal::Output };
        if let Some(p) = self.ws.pane_mut(pane) {
            let next = p.activity.note(signal, shown, enabled);
            if next != p.activity {
                p.activity = next;
                cx.notify();
            }
        }
    }

    /// A pane on screen carries no activity mark, and with the setting off none does: clear what
    /// is left (a mark set before the tab was shown, before a zoom ended, or before the setting
    /// changed). Run at every frame, so every way of showing a pane clears its mark. A pane hidden
    /// by a zoom in the shown tab keeps its mark, and the tab shows it.
    fn settle_activity(&mut self) {
        if !crate::tab_activity::enabled(&self.settings) {
            for (_, p) in self.ws.panes_mut() {
                p.activity = crate::tab_activity::Activity::None;
            }
            return;
        }
        self.ws.visit_active_tab_panes_mut(|id, zoomed, p| {
            if crate::tab_activity::on_screen(true, zoomed, id) {
                p.activity = crate::tab_activity::Activity::None;
            }
        });
    }

    /// A pane's own title changed (the program set it): record it as that pane's secondary text.
    /// The tab's label does not change (`PaneState::stable_label`); only a working directory a
    /// local shell reports can move a local pane's label.
    fn pane_title_changed(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        self.broadcast_reconcile(true, cx);
        let Some(ps) = self.ws.pane(pane) else {
            return;
        };
        let (label, osc) = (ps.stable_label(cx), ps.view.osc_title(cx));
        if let Some(p) = self.ws.pane_mut(pane) {
            p.osc = osc;
        }
        self.ws.set_title(pane, label);
        self.finish_title_refresh(window, cx);
    }

    /// Connect a pane's session again. A bookmark pane loads its secrets afresh (and asks for an
    /// unlock if the vault is locked, unless `auto` is true); a quick-connect pane has none.
    fn connect_pane_again(
        &mut self,
        pane: PaneId,
        auto: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connect_pane_with_mode(pane, false, auto, window, cx)
    }

    /// One entry per SSH pane of this window that runs on a live connection: tabs' panes (labelled
    /// with the tab) and docked Files panes (a tab number of their own).
    fn collect_sharers(&self, cx: &gpui::App) -> Vec<crate::share_chip::Sharer> {
        let wid = self.window_id.as_u64();
        let mut out = Vec::new();
        for t in &self.ws.tabs {
            for id in t.all_panes() {
                let Some(Pane::Ssh(v)) = self.ws.pane(id).map(|p| &p.view) else {
                    continue;
                };
                if let Some(conn) = v.read(cx).share_conn_id() {
                    out.push(crate::share_chip::Sharer {
                        conn,
                        window: wid,
                        tab: t.id,
                        view: v.entity_id().as_u64(),
                        label: t.title.clone(),
                    });
                }
            }
        }
        for d in &self.docks {
            if let Pane::Ssh(v) = &d.state.view
                && let Some(conn) = v.read(cx).share_conn_id()
            {
                out.push(crate::share_chip::Sharer {
                    conn,
                    window: wid,
                    tab: (1 << 63) | v.entity_id().as_u64(),
                    view: v.entity_id().as_u64(),
                    label: "Files panel".to_string(),
                });
            }
        }
        out
    }

    /// Publish this window's SSH panes for the Shared chips, and redraw the other windows when that
    /// changed what anyone can see. Called from the events that change it (a pane's connection, a
    /// tab or dock coming or going, a window closing); no draw code writes it.
    fn sync_share_roster(&self, cx: &mut Context<Self>) {
        // A closing window has forgotten its panes and must not list them again.
        if self.closing_window {
            return;
        }
        let list = self.collect_sharers(cx);
        if crate::share_chip::publish(self.window_id.as_u64(), list, cx) {
            cx.refresh_windows();
        }
    }

    /// "Use a separate connection" on the Shared chip of a pane: ask, then reconnect the pane on its
    /// own connection (the other tabs keep theirs and the tunnels on it).
    fn separate_connection_question(
        &mut self,
        id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self.pane_any(id).map(|p| p.title.clone()) else {
            return;
        };
        let siblings = match self.pane_any(id).map(|p| &p.view) {
            Some(Pane::Ssh(v)) => v.read(cx).share_conn_id().map_or(0, |c| {
                crate::share_chip::siblings_for_view(c, v.entity_id().as_u64(), cx)
            }),
            _ => 0,
        };
        let this = cx.entity();
        let spec = app::ConfirmSpec {
            title: "Use a separate connection?".into(),
            message: crate::share_chip::separate_question(&title, siblings),
            confirm_label: "Reconnect".into(),
            danger: true,
            starts_on_confirm: true,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: std::rc::Rc::new(move |window, cx| {
                this.update(cx, |r, cx| r.connect_pane_again_fresh(id, window, cx))
            }),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    /// Connect a pane's session again on a brand-new independent SSH transport.
    fn connect_pane_again_fresh(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connect_pane_with_mode(pane, true, false, window, cx)
    }

    fn connect_pane_with_mode(
        &mut self,
        pane: PaneId,
        fresh: bool,
        auto: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dock_by_id(pane).is_some() {
            self.reconnect_dock_with_mode(pane, fresh, auto, window, cx);
            return;
        }
        self.broadcast_reconcile(true, cx);
        let Some(ps) = self.ws.pane(pane) else {
            return;
        };
        if let Pane::Stream(v) = &ps.view {
            // Only a request made now may restart this pane if it is still alive when the answer comes.
            v.update(cx, |v, cx| {
                if !auto {
                    v.on_manual_reconnect(cx);
                }
                v.mark_reconnect();
            });
            match ps.live_bookmark_id(cx).map(str::to_string) {
                Some(b) => self.connect_bookmark_with(
                    b,
                    Dest::Pane {
                        id: pane,
                        fresh: false,
                    },
                    None,
                    auto,
                    window,
                    cx,
                ),
                None => {
                    let v = v.clone();
                    v.update(cx, |v, cx| v.restart_same(window, cx));
                }
            }
            return;
        }
        if let Pane::RemoteDesktop(v) = &ps.view {
            v.update(cx, |v, _| v.mark_reconnect());
            match ps.live_bookmark_id(cx).map(str::to_string) {
                Some(b) => self.connect_bookmark(
                    b,
                    Dest::Pane {
                        id: pane,
                        fresh: false,
                    },
                    window,
                    cx,
                ),
                None => {
                    let v = v.clone();
                    v.update(cx, |v, cx| v.restart_same(window, cx));
                }
            }
            return;
        }
        let Pane::Ssh(v) = &ps.view else { return };
        // Only a request made now may restart this pane if it is still alive when the answer comes.
        // Do NOT mutate share state or detach from pool yet: if Unlock or "bookmark changed" is
        // cancelled, the live pane stays completely intact.
        v.update(cx, |v, cx| {
            if !auto {
                v.on_manual_reconnect(cx);
            }
            v.mark_reconnect();
        });
        let bookmark = v.read(cx).bookmark_id().map(str::to_string);
        match bookmark {
            Some(b) => self.connect_bookmark_with(
                b,
                Dest::Pane { id: pane, fresh },
                None,
                auto,
                window,
                cx,
            ),
            None => {
                let v = v.clone();
                v.update(cx, |v, cx| {
                    v.restart_same_with_mode(SavedSecrets::default(), fresh, window, cx)
                });
            }
        }
    }

    fn abort_auto_reconnect(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        let Some(ps) = self.pane_any(pane) else {
            return;
        };
        match &ps.view {
            Pane::Ssh(v) => {
                let v = v.clone();
                v.update(cx, |v, cx| {
                    v.reconnect_question_open(cx);
                    v.cancel_auto_reconnect(cx);
                });
            }
            Pane::Stream(v) => {
                let v = v.clone();
                v.update(cx, |v, cx| {
                    v.reconnect_question_open(cx);
                    v.cancel_auto_reconnect(cx);
                });
            }
            Pane::Local(_) | Pane::Notice(_) | Pane::RemoteDesktop(_) => {}
        }
    }

    fn auto_reconnect_still_attempting(&self, pane: PaneId, cx: &gpui::App) -> bool {
        let Some(ps) = self.pane_any(pane) else {
            return false;
        };
        match &ps.view {
            Pane::Ssh(v) => v.read(cx).is_auto_reconnect_attempting(),
            Pane::Stream(v) => v.read(cx).is_auto_reconnect_attempting(),
            Pane::Local(_) | Pane::Notice(_) | Pane::RemoteDesktop(_) => false,
        }
    }
    /// The waiting bar's Cancel, Esc and the palette action: every keychain wait that has started
    /// stops waiting (nothing is marked broken; the abandoned call finishes on its own).
    fn cancel_keychain_wait(&mut self, cx: &mut Context<Self>) {
        crate::window_hub::cancel_keychain_wait(Some(self.window_id), cx);
        cx.notify();
    }

    fn cancel_pane_drop_uploads(&self, id: PaneId, cx: &mut Context<Self>) {
        if let Some(PaneState {
            view: Pane::Ssh(v), ..
        }) = self.pane_any(id)
        {
            let v = v.clone();
            v.update(cx, |v, cx| v.cancel_pending_drop_uploads(cx));
        }
    }

    /// A reconnect answer found no pane of the bookmark's kind to restart. When the pane is still
    /// there it is of another kind (the bookmark was changed while the request waited): say so.
    /// A pane that was closed meanwhile needs no message.
    fn reconnect_dropped(&mut self, bookmark_id: &str, dest: &Dest, cx: &mut Context<Self>) {
        self.pending_ledger_resumes.clear_bookmark(bookmark_id);
        if let Dest::Pane { id, .. } = dest {
            self.cancel_pane_drop_uploads(*id, cx);
            if self.pane_any(*id).is_some() {
                self.toast(
                    ToastLevel::Info,
                    "The bookmark was changed to another type, so this tab was not reconnected. Open it again from the sidebar."
                        .into(),
                    cx,
                );
            }
        }
    }

    fn toast(&mut self, level: ToastLevel, text: String, cx: &mut Context<Self>) {
        // Toasts carry text from servers, files and errors: one line, no control or bidi characters, capped.
        let text = crate::ui::display::message_text(&text);
        self.toasts.update(cx, |t, cx| {
            t.push(level, text, cx);
        });
    }

    pub(crate) fn toast_public(&mut self, level: ToastLevel, text: String, cx: &mut Context<Self>) {
        self.toast(level, text, cx);
    }

    pub(crate) fn toast_with_action_public(
        &mut self,
        level: ToastLevel,
        text: String,
        action: String,
        cx: &mut Context<Self>,
    ) {
        let text = crate::ui::display::message_text(&text);
        self.toasts.update(cx, |t, cx| {
            t.push_with_action(level, text, action, cx);
        });
    }

    /// The window or the sidebar/drawer changed size: forget the painted area (the estimate
    /// stands in until the next paint measures it again) and size every pane.
    fn resize_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ai_panel_visible
            && self.widgets_panel_visible
            && f32::from(window.viewport_size().height) < 600.0
        {
            if self.key_home == Home::WidgetsPanel {
                self.ai_panel_visible = false;
            } else {
                self.widgets_panel_visible = false;
            }
            self.sync_focus(window, cx);
        }
        self.measured.set(None);
        self.apply_sizes(window, cx);
    }

    /// Give every pane of every tab the size its place in the layout has. A zoomed pane has the
    /// whole area; the panes it hides keep their tiled size, so ending the zoom resizes only the
    /// one that was zoomed. A terminal ignores a size it already has, so this costs one resize
    /// per real change however often it runs.
    fn apply_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let area = self.tile_box(window);
        // Each pane's size is its own (`Workspace::pane_rects`), whichever pane is active, less the
        // header strip a marked pane in a split has for its chip (`pane_header`).
        // Only the shown tab's terminals are resized now (`Workspace::pane_sizes`); a hidden pane
        // still learns its size (whether its question fits) and takes it when it is drawn again.
        let rects = self.ws.pane_sizes(area);
        let jobs: Vec<(PaneId, gpui::Size<gpui::Pixels>, bool)> = rects
            .into_iter()
            .map(|(id, r, now)| {
                let border = self.pane_border_inset(id);
                let w = (r.w - border).max(1.0);
                let h = (r.h - border - self.pane_header(id, cx)).max(1.0);
                (id, gpui::size(px(w), px(h)), now)
            })
            .collect();
        // The global is only the fallback for a view that has no rectangle yet.
        let active = self.ws.active_pane_id();
        if self.owns_window_globals(window, cx)
            && let Some((_, sz, _)) = jobs.iter().find(|(id, _, _)| Some(*id) == active)
        {
            cx.set_global(ContentArea(*sz));
        }
        for (id, sz, now) in jobs {
            let Some(ps) = self.ws.pane(id) else { continue };
            match &ps.view {
                // A session that (re)starts later begins with this pane's size.
                Pane::Stream(v) => v.update(cx, |v, cx| {
                    v.set_pane_size(sz, cx);
                    if now {
                        v.set_viewport(sz, window, cx)
                    }
                }),
                Pane::Ssh(v) => {
                    v.update(cx, |v, cx| v.set_pane_size(sz, cx));
                    if now && let Some(t) = ps.view.terminal(cx) {
                        t.update(cx, |t, _| t.set_viewport(sz, window));
                    }
                }
                Pane::Local(v) if now => v.update(cx, |v, _| v.set_viewport(sz, window)),
                Pane::RemoteDesktop(v) => v.update(cx, |v, _| v.set_pane_size(sz)),
                Pane::Local(_) | Pane::Notice(_) => {}
            }
        }
        // Notify tmux of the active virtual tab's overall viewport grid size (debounced & guarded
        // against inbound layout apply oscillation inside `TmuxController`).
        if let Some(tab) = self.ws.tabs.get(self.ws.active)
            && self.is_tmux_tab(tab.id)
        {
            let tab_id = tab.id;
            let active_layers = self.active_layers();
            let ts = self.term_settings(&active_layers, cx);
            let (cols, rows) = estimate_grid_for(
                window,
                &ts.font,
                ts.font_size,
                gpui::size(px(area.w), px(area.h)),
            );
            self.tmux_on_tab_resized(tab_id, cols, rows, cx);
        }
    }

    /// Every pane's label is derived afresh (a program's own title is untrusted text: sanitised and
    /// kept as secondary text); each tab's strip title is its name, else its origin pane's label.
    fn refresh_titles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let labels: Vec<(PaneId, String, String)> = self
            .ws
            .panes()
            .map(|(id, p)| (id, p.stable_label(cx), p.view.osc_title(cx)))
            .collect();
        for (id, label, osc) in labels {
            if let Some(p) = self.ws.pane_mut(id) {
                p.title = label;
                p.osc = osc;
            }
        }
        self.ws.refresh_titles();
        self.finish_title_refresh(window, cx);
    }

    fn finish_title_refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Every path that renames or moves a tab or pane ends here, after the titles are set.
        self.sync_share_roster(cx);
        // The window is named after the application and the active pane's working directory. A
        // title set by the shell or the server (OSC 0/2) labels its tab only: it is untrusted text
        // and often noise.
        let dir = self
            .ws
            .active_pane()
            .and_then(|(_, p)| p.view.terminal(cx))
            .and_then(|t| t.read(cx).shown_dir());
        window.set_window_title(&crate::shell_ui::window_title(
            dir.as_ref(),
            crate::shell_ui::home_text().as_deref(),
        ));
        self.sync_quick_drawer_bookmark(cx);
        let tab_title = self
            .ws
            .tabs
            .get(self.ws.active)
            .map(|t| t.title.clone())
            .unwrap_or_else(|| "NekoTerm".into());
        crate::window_hub::update_window_meta(window, tab_title, self.ws.tabs.len(), cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    pub(super) fn sync_pane_visibility(&self, cx: &mut Context<Self>) {
        let active_tab = self.ws.active;
        let mut updates = Vec::new();
        for (ti, tab) in self.ws.tabs.iter().enumerate() {
            let on_tab = ti == active_tab;
            let zoomed = tab.zoomed;
            for id in tab.all_panes() {
                if let Some(ps) = self.ws.pane(id)
                    && let Some(tv) = ps.view.terminal(cx)
                {
                    let vis = crate::tab_activity::on_screen(on_tab, zoomed, id);
                    updates.push((tv, vis));
                }
            }
        }
        for (tv, vis) in updates {
            tv.update(cx, |v, cx| v.set_visible(vis, cx));
        }
    }

    /// The broadcast as this window sees it. The one owner is in the window hub; a window keeps
    /// no copy.
    fn effective_broadcast(&self, cx: &gpui::App) -> Broadcast {
        crate::window_hub::broadcast_for(self.window_id, cx)
    }

    /// The one place a pane's broadcast flag is computed: member of the broadcast this window
    /// sees. Called by the hub after every change of the owner, by every path that adds or moves
    /// a pane into this window; nothing writes it at draw time.
    pub(crate) fn derive_broadcast_flags(&mut self, cx: &mut Context<Self>) {
        self.derive_broadcast_flags_excluding(None, cx);
    }

    pub(crate) fn derive_broadcast_flags_excluding(
        &mut self,
        busy_window: Option<gpui::WindowId>,
        cx: &mut Context<Self>,
    ) {
        let bc = self.effective_broadcast(cx);
        let views: Vec<_> = self
            .ws
            .panes()
            .filter_map(|(id, p)| {
                let in_bc = bc.contains(id);
                let arm = in_bc || crate::window_hub::fleet_pane_needs_capture(id, cx);
                p.view.terminal(cx).map(|tv| (tv, in_bc, arm))
            })
            .collect();
        for (v, active, arm) in views {
            if v.read(cx).broadcast_flag() != active {
                v.update(cx, |v, _| v.set_broadcast_active(active));
            }
            v.update(cx, |v, _| v.set_fleet_capture_armed(arm));
        }
        self.sync_prod_firewalls_excluding(busy_window, cx);
    }

    pub(crate) fn focus_pane_public(
        &mut self,
        id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.focus_pane(id, window, cx)
    }

    pub(crate) fn apply_sizes_public(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_sizes(window, cx);
    }

    pub(crate) fn on_fleet_state_changed(
        &mut self,
        busy_window: Option<gpui::WindowId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A round opening closes the previous one, so capture arming must be derived again.
        self.derive_broadcast_flags_excluding(busy_window, cx);
        self.apply_sizes(window, cx);
        cx.notify();
    }

    /// Build a [`crate::ui::fleet_diff::PaneInit`] and any buffered replay marks for a local pane.
    pub(crate) fn fleet_pane_init_public(
        &self,
        pane_id: PaneId,
        multiline: bool,
        cx: &mut gpui::App,
    ) -> Option<(
        crate::ui::fleet_diff::PaneInit,
        Vec<(u64, crate::ui::fleet_diff::FleetMarkEvent)>,
    )> {
        self.fleet_pane_init_with_override(pane_id, None, multiline, true, cx)
    }

    fn fleet_pane_init_with_override(
        &self,
        pane_id: PaneId,
        pre_override: Option<&crate::view::PreSubmitSnapshot>,
        multiline: bool,
        collect_replay: bool,
        cx: &mut gpui::App,
    ) -> Option<(
        crate::ui::fleet_diff::PaneInit,
        Vec<(u64, crate::ui::fleet_diff::FleetMarkEvent)>,
    )> {
        let ps = self.ws.pane(pane_id)?;
        let tv = ps.view.terminal(cx)?;
        let snap = match pre_override {
            Some(s) => s.clone(),
            None => tv.read(cx).pre_submit_snapshot(false)?,
        };
        let label = ps.stable_label(cx);
        let host_token = if ps.private {
            None
        } else {
            match &ps.view {
                Pane::Local(_) | Pane::RemoteDesktop(_) | Pane::Notice(_) => None,
                Pane::Ssh(v) => extract_host_token(v.read(cx).current_destination().parts().0),
                Pane::Stream(v) => extract_host_token(&v.read(cx).current_label()),
            }
        };
        let env_badge = if ps.private {
            Some("PRIVATE".to_string())
        } else {
            self.pane_env_public(pane_id, cx)
                .and_then(|e| e.is_production.then(|| "PROD".to_string()))
        };
        let next_seq = snap.command_started_seq.saturating_add(1);
        let mode = if multiline {
            crate::ui::fleet_diff::CaptureMode::MultiLine { min_seq: next_seq }
        } else {
            crate::ui::fleet_diff::CaptureMode::ExactSeq {
                target_seq: next_seq,
            }
        };
        let replay = if collect_replay {
            tv.update(cx, |v, _| v.take_replay_fleet_marks())
        } else {
            Vec::new()
        };
        let init = crate::ui::fleet_diff::PaneInit {
            pane_id,
            label,
            host_token,
            env_badge,
            is_private: ps.private,
            session_token: snap.session_token,
            mode,
            target_orphan_seq: snap.orphan_end_seq.saturating_add(1),
            has_integration: snap.integration_seen,
            hidden_at_submit: snap.hidden,
        };
        Some((init, replay))
    }

    fn on_fleet_mark(
        &mut self,
        pane_id: PaneId,
        session_token: u64,
        event: crate::ui::fleet_diff::FleetMarkEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (changed, still_needs_capture) = crate::window_hub::fleet_apply_mark(
            Some(self.window_id),
            pane_id,
            session_token,
            event,
            cx,
        );
        if !still_needs_capture
            && !self.effective_broadcast(cx).contains(pane_id)
            && let Some(tv) = self.ws.pane(pane_id).and_then(|p| p.view.terminal(cx))
        {
            tv.update(cx, |v, _| v.set_fleet_capture_armed(false));
        }
        if changed {
            self.apply_sizes(window, cx);
            cx.notify();
        }
    }

    /// Snapshot `PaneInit`s for `all_panes` across all windows BEFORE writing to receiver PTYs,
    /// using `src_pre_submit` for `src` (which already wrote its submit key when called from
    /// `typed_in`).
    pub(super) fn snapshot_fleet_panes(
        &self,
        src: Option<(PaneId, Option<&crate::view::PreSubmitSnapshot>)>,
        all_panes: &[PaneId],
        multiline: bool,
        force_hidden: bool,
        cx: &mut gpui::App,
    ) -> Vec<(
        crate::ui::fleet_diff::PaneInit,
        Vec<(u64, crate::ui::fleet_diff::FleetMarkEvent)>,
    )> {
        let mut local_inits = std::collections::HashMap::new();
        for &pid in all_panes {
            let pre_ovr = src.and_then(|(s_id, ovr)| (s_id == pid).then_some(ovr).flatten());
            // Local replay marks are collected once in `commit_fleet_round` right after PTY writes
            // so we never double-clone them.
            if let Some((mut init, replay)) =
                self.fleet_pane_init_with_override(pid, pre_ovr, multiline, false, cx)
            {
                if force_hidden {
                    init.hidden_at_submit = true;
                }
                local_inits.insert(pid, (init, replay));
            }
        }
        let mut collected = crate::window_hub::fleet_collect_pane_inits_with_local(
            self.window_id,
            local_inits,
            all_panes,
            multiline,
            cx,
        );
        if force_hidden {
            for (init, _) in &mut collected {
                init.hidden_at_submit = true;
            }
        }
        collected
    }

    /// Open a Fleet Diff round from pre-snapshotted pane inits and collect freshly arrived
    /// buffered marks from local panes (for fast local shells).
    pub(super) fn commit_fleet_round(
        &mut self,
        source_pane: PaneId,
        scope: broadcast::Scope,
        command_hint: &str,
        mut panes_with_replay: Vec<(
            crate::ui::fleet_diff::PaneInit,
            Vec<(u64, crate::ui::fleet_diff::FleetMarkEvent)>,
        )>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if panes_with_replay.len() < 2 {
            return;
        }
        // Pull any marks that arrived on local panes right after writing to their PTYs.
        for (init, replay) in &mut panes_with_replay {
            if let Some(tv) = self.ws.pane(init.pane_id).and_then(|p| p.view.terminal(cx)) {
                *replay = tv.update(cx, |v, _| v.take_replay_fleet_marks());
            }
        }
        let started_ms = crate::stats::now_ns() / 1_000_000;
        crate::window_hub::fleet_open_round_with_local(
            self.window_id,
            source_pane,
            scope,
            command_hint,
            started_ms,
            panes_with_replay,
            cx,
        );
        self.derive_broadcast_flags(cx);
        self.apply_sizes(window, cx);
        cx.notify();
    }

    fn select(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if idx >= self.ws.tabs.len() {
            return;
        }
        self.cancel_pane_drag(window, cx);
        let was = self.ws.active;
        self.ws.active = idx;
        self.sync_pane_visibility(cx);
        if was != idx
            && let Some(prev) = self.ws.tabs.get(was)
        {
            prev.for_each_pane(|id| {
                if let Some(v) = self.ws.pane(id).and_then(|p| p.view.terminal(cx)) {
                    v.update(cx, |v, cx| v.evict_cached_shapes(cx));
                }
            });
        }
        self.broadcast_reconcile(true, cx);
        if was != idx && self.preview.is_some() {
            // A theme preview belongs to the tab it was shown on.
            self.preview = None;
            self.note_preview_dropped(cx);
            self.refresh_palette(window, cx);
        }
        self.apply_to_panes(window, cx);
        // Ask for the new tab's keyboard handle; `sync_focus` (inside refresh_titles) grants
        // it only if no dialog, palette, menu or prompt owns the keyboard.
        self.intent = Some(Intent::ActivePane);
        self.refresh_titles(window, cx);
    }

    fn request_close_tab(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.ws.tabs.get(idx) else {
            return;
        };
        let (title, panes, tab_id) = (t.title.clone(), t.all_panes(), t.id);
        // Titles of the panes whose session is still running (already sanitised at the boundary).
        let live: Vec<String> = self
            .ws
            .panes_of(idx)
            .iter()
            .filter(|(_, p)| p.view.needs_close_question(cx))
            .map(|(_, p)| p.title.clone())
            .collect();
        let mut panes_for_transfers = panes.clone();
        if self.ws.tabs.len() == 1 {
            panes_for_transfers.extend(self.docks.iter().map(|d| d.id));
        }
        let transfers = self.transfers_note(&panes_for_transfers, cx);
        if (self.settings.confirm_on_close && !live.is_empty()) || transfers.is_some() {
            let this = cx.entity();
            let n = panes.len();
            let (mut message, details) = if n == 1 {
                (
                    format!("\"{title}\" still has a running session. Closing the tab ends it."),
                    Vec::new(),
                )
            } else if live.len() == 1 {
                (
                    format!(
                        "\"{title}\" has {n} panes; 1 session is still running. Closing the tab ends it."
                    ),
                    live.clone(),
                )
            } else {
                (
                    format!(
                        "\"{title}\" has {n} panes; {} sessions are still running. Closing the tab ends them.",
                        live.len()
                    ),
                    live.clone(),
                )
            };
            if let Some(note) = &transfers {
                message = format!("{message} {note}");
            }
            let spec = app::ConfirmSpec {
                title: "Close this tab?".into(),
                message,
                confirm_label: "Close tab".into(),
                danger: true,
                starts_on_confirm: transfers.is_none(),
                // The dialog remembers the tab's identity, not its position: it closes every pane
                // the tab has when the answer comes (one that was split off meanwhile included,
                // one that closed meanwhile is simply gone). One dialog covers every pane.
                unattended: false,
                quiet_period: false,
                alt: None,
                details: details
                    .into_iter()
                    .take(8)
                    .map(|t| crate::binding_trust::DetailLine {
                        label: "Running".into(),
                        text: t,
                        danger: false,
                    })
                    .collect(),
                require_phrase: None,
                then: std::rc::Rc::new(move |window, cx| {
                    this.update(cx, |r, cx| {
                        if let Some(i) = r.ws.tab_index_by_id(tab_id) {
                            r.close_tab(i, window, cx);
                        }
                    })
                }),
            };
            self.open_dialog(DialogKind::Confirm(spec), window, cx);
        } else {
            self.close_tab(idx, window, cx);
        }
    }

    /// Close one pane, asking first when its session is running (with "confirm on close" on).
    /// The last pane of a tab is the tab: that goes through the tab's own question.
    fn request_close_pane(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        self.request_close_pane_back_to(id, None, window, cx);
    }

    /// `request_close_pane`, and once the pane is really going to close (after the answer, when
    /// there is a question) the keyboard goes to `back_to` first and the zoom ends with a resize.
    /// Nothing changes before the answer, so Cancel leaves everything as it was.
    fn request_close_pane_back_to(
        &mut self,
        id: PaneId,
        back_to: Option<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.ws.tab_index_of(id) else {
            return;
        };
        if self.ws.tabs[tab].pane_count() < 2 {
            self.request_close_tab(tab, window, cx);
            return;
        }
        let Some(ps) = self.ws.pane(id) else { return };
        let (title, live) = (ps.title.clone(), ps.view.needs_close_question(cx));
        let transfers = self.transfers_note(&[id], cx);
        if (self.settings.confirm_on_close && live) || transfers.is_some() {
            let this = cx.entity();
            let spec = app::ConfirmSpec {
                title: "Close this pane?".into(),
                message: match &transfers {
                    Some(note) => format!("\"{title}\": {note}"),
                    None => format!(
                        "\"{title}\" still has a running session. Closing the pane ends it."
                    ),
                },
                confirm_label: "Close pane".into(),
                danger: true,
                starts_on_confirm: transfers.is_none(),
                unattended: false,
                quiet_period: false,
                alt: None,
                details: Vec::new(),
                require_phrase: None,
                then: std::rc::Rc::new(move |window, cx| {
                    this.update(cx, |r, cx| r.close_pane_back_to(id, back_to, window, cx))
                }),
            };
            self.open_dialog(DialogKind::Confirm(spec), window, cx);
        } else {
            self.close_pane_back_to(id, back_to, window, cx);
        }
    }

    /// Make `id` the active pane of its tab (switching to that tab if needed), update zoom sizes,
    /// titles, window look, and keyboard focus. Returns false if `id` does not exist.
    pub(super) fn focus_pane(
        &mut self,
        id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(tab) = self.ws.tab_index_of(id) else {
            return false;
        };
        let prev_zoom = self.ws.tabs[tab].zoomed;
        let prev_pane = self.ws.active_pane_id();
        let tab_changed = tab != self.ws.active;
        if self.ws.activate_pane(id).is_none() {
            return false;
        }
        self.sync_pane_visibility(cx);
        if prev_zoom.is_some() && self.ws.tabs[tab].zoomed.is_none() {
            self.apply_sizes(window, cx);
        }
        if tab_changed {
            self.select(tab, window, cx);
        } else if prev_pane != Some(id) {
            self.intent = Some(Intent::ActivePane);
            self.refresh_titles(window, cx);
            match look::follow(self.sync_window_effect(window, cx)) {
                look::Follow::AllPanes => self.apply_to_panes(window, cx),
                look::Follow::ImagesOnly => self.ensure_images(window, cx),
            }
        } else {
            let state = self.focus_state(window, cx);
            let owner = state.owner();
            if !state.keyboard_in_panes() || self.focus_place(owner, window, cx) != Place::Owner {
                self.intent = Some(Intent::ActivePane);
                self.sync_focus(window, cx);
            }
            cx.notify();
        }
        true
    }

    /// Close a pane after handing the keyboard to `back_to` (when both still exist). Moving the
    /// keyboard ends a zoom, so the sizes are applied too.
    fn close_pane_back_to(
        &mut self,
        id: PaneId,
        back_to: Option<PaneId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tmux_kill_pane(id, cx) {
            return;
        }
        if self.tmux_gateways.contains_key(&id) {
            self.detach_tmux_gateway(id, window, cx);
        }
        if self.ws.pane(id).is_some()
            && let Some(t) = back_to
        {
            self.focus_pane(t, window, cx);
        }
        self.close_pane(id, window, cx);
    }

    pub(crate) fn update_dialog_is_top(&self) -> bool {
        let dialog_id = self
            .update_dialog
            .as_ref()
            .and_then(|d| d.upgrade())
            .map(|d| d.entity_id());
        dialog_id.is_some_and(|id| self.modals.last().is_some_and(|m| m.view.entity_id() == id))
    }

    pub(crate) fn open_update_details_public(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_update_details(window, cx);
    }

    /// Show the details dialog (once: a second request while it is open does nothing).
    fn open_update_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .update_dialog
            .as_ref()
            .is_some_and(|d| d.upgrade().is_some())
        {
            return;
        }
        // From a view in its own window: the dialog, its subscription and `update_dialog` are
        // this window's, so all of it is made there.
        if self.foreign(window) {
            self.in_own_window(true, cx, |r, window, cx| r.open_update_details(window, cx));
            return;
        }
        let ctl = self.update.clone();
        // Capture what had focus before UpdateDialog::new moves focus onto its Later button.
        let prev = self.take_modal_prev(window, cx);
        let d = cx.new(|cx| crate::update::dialog::UpdateDialog::new(ctl, window, cx));
        self.update_dialog = Some(d.downgrade());
        self.push_modal(d, ModalRole::General, prev, window, cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    pub(crate) fn live_session_count(&self, cx: &gpui::App) -> usize {
        self.ws
            .panes()
            .filter(|(_, p)| p.view.needs_close_question(cx))
            .count()
    }

    pub(crate) fn transfer_close_decisions(&self, cx: &gpui::App) -> Vec<board::CloseDecision> {
        let mut out: Vec<board::CloseDecision> = self
            .ws
            .panes()
            .map(|(id, _)| id)
            .chain(self.docks.iter().map(|d| d.id))
            .filter_map(|id| match self.pane_any(id) {
                Some(PaneState {
                    view: Pane::Ssh(v), ..
                }) => Some(v.read(cx).close_decision(cx)),
                _ => None,
            })
            .collect();
        let queued: usize = self.pending_drop_uploads.values().map(Vec::len).sum();
        if queued > 0 {
            out.push(board::CloseDecision::Close.with_extra_queued(queued));
        }
        out
    }

    pub(crate) fn restore_records_public(
        &self,
        cx: &gpui::App,
    ) -> Vec<crate::update::restore::TabRecord> {
        self.restore_records(cx)
    }

    pub(crate) fn open_quit_confirm(
        &mut self,
        title: String,
        message: String,
        confirm_label: String,
        install: bool,
        starts_on_confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let spec = app::ConfirmSpec {
            title,
            message,
            confirm_label,
            danger: true,
            starts_on_confirm,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: std::rc::Rc::new(move |_window, cx| {
                cx.defer(move |cx| {
                    crate::window_hub::quit_now_all(install, cx);
                });
            }),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    /// Close button on this OS window: closing a non-last window only closes this window (asking
    /// confirmation only for running sessions/transfers in THIS window, never quitting the app);
    /// closing the last window runs app-wide quit confirmation across all windows.
    fn request_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing_window || crate::window_hub::is_quitting(cx) {
            return;
        }
        let wid = self.window_id;
        if crate::window_hub::is_last_window(wid, cx) {
            cx.defer(move |cx| {
                crate::window_hub::request_app_quit(false, wid, cx);
            });
            return;
        }
        let live = self.live_session_count(cx);
        let mut all: Vec<PaneId> = self.ws.panes().map(|(id, _)| id).collect();
        all.extend(self.docks.iter().map(|d| d.id));
        let transfers = self.transfers_note(&all, cx);
        if (self.settings.confirm_on_close && live > 0) || transfers.is_some() {
            let this = cx.entity();
            let mut message = match live {
                0 => String::new(),
                1 => "One session is still running in this window. Closing it ends it.".to_string(),
                n => {
                    format!("{n} sessions are still running in this window. Closing it ends them.")
                }
            };
            if let Some(note) = &transfers {
                message = format!("{message} {note}").trim().to_string();
            }
            let spec = app::ConfirmSpec {
                title: "Close this window?".into(),
                message,
                confirm_label: "Close window".into(),
                danger: true,
                starts_on_confirm: transfers.is_none(),
                unattended: false,
                quiet_period: false,
                alt: None,
                details: Vec::new(),
                require_phrase: None,
                then: std::rc::Rc::new(move |window, cx| {
                    this.update(cx, |r, cx| r.close_window_preserving_app(window, cx));
                }),
            };
            self.open_dialog(DialogKind::Confirm(spec), window, cx);
        } else {
            self.close_window_preserving_app(window, cx);
        }
    }

    pub(crate) fn close_window_preserving_app(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing_window {
            return;
        }
        self.closing_window = true;
        self.bounds_save_task = None;
        self.active_menu = None;
        self.tab_drag_hover = None;
        self.active_tab_drag = None;
        self.active_pane_drag = None;
        clear_drag_owner_if_owned(self.window_id, cx);
        crate::window_hub::save_window_main_bounds_now(window, self.bounds_settled, cx);
        let waits = self.begin_window_shutdown(cx);
        crate::window_hub::add_cleanups(waits, cx);
        // Before the OS window goes: on Windows it would take the view windows it owns with it.
        crate::view_window::owner_closing(self.window_id, cx);
        window.remove_window();
        // The closed window drops out of the saved session right away, not at the next change.
        cx.defer(crate::window_hub::schedule_session_save_after_close);
    }

    pub(crate) fn is_workspace_empty(&self) -> bool {
        self.ws.is_empty()
    }

    pub(crate) fn is_accepting_transfer(&self) -> bool {
        !self.closing_window && self.modals.is_empty()
    }

    /// Cancel file transfers and in-band sessions in this window and return their bounded cleanup receivers.
    pub(crate) fn begin_window_shutdown(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Vec<futures::channel::oneshot::Receiver<bool>> {
        self.closing_window = true;
        self.detach_all_tmux_gateways_for_shutdown(cx);
        // Its panes leave the roster; the other windows' chips follow.
        crate::share_chip::forget_window(self.window_id.as_u64(), cx);
        cx.refresh_windows();
        let mut ids: Vec<PaneId> = self.ws.panes().map(|(id, _)| id).collect();
        ids.extend(self.docks.iter().map(|d| d.id));
        let mut waits = std::mem::take(&mut self.cleanups);
        waits.extend(cancel_panes_inband(&self.ws, &ids, cx));
        for id in ids {
            if let Some(f) = self.files_of_id(id, cx) {
                waits.push(f.update(cx, |f, _| f.shutdown(crate::files::SHUTDOWN_BOUND)));
            }
        }
        waits
    }

    // ---------------------------------------------------------------- tab tear-off & transfer

    fn tear_off_tab_by_id(&mut self, tab_id: u64, _window: &mut Window, cx: &mut Context<Self>) {
        if self.ws.tabs.len() <= 1 {
            self.toast(
                ToastLevel::Info,
                "This is the only tab in this window.".into(),
                cx,
            );
            return;
        }
        if !self.can_tear_off_tab(tab_id) {
            return;
        }
        let src = self.window_id;
        cx.defer(move |cx| {
            crate::window_hub::tear_off_tab_to_new_window(src, tab_id, cx);
        });
    }

    pub(crate) fn can_tear_off_tab(&self, tab_id: u64) -> bool {
        !self.closing_window
            && self.modals.is_empty()
            && !self.is_tmux_tab(tab_id)
            && self.ws.tabs.len() > 1
            && self.ws.tab_index_by_id(tab_id).is_some()
    }

    pub(crate) fn tab_layout_and_headers_if_movable(
        &self,
        tab_id: u64,
        cx: &gpui::App,
    ) -> Option<(
        Option<crate::ui::panes::Layout>,
        std::collections::HashMap<PaneId, f32>,
    )> {
        if self.closing_window || !self.modals.is_empty() || self.is_tmux_tab(tab_id) {
            return None;
        }
        let idx = self.ws.tab_index_by_id(tab_id)?;
        let headers = self.tab_dock_headers(tab_id, cx);
        Some((
            crate::ui::dock::effective_source_layout(&self.ws.tabs[idx]),
            headers,
        ))
    }

    pub(crate) fn has_active_docked_transfers_on_last_tab(&self, cx: &gpui::App) -> bool {
        if self.ws.tabs.len() > 1 {
            return false;
        }
        if self.pending_drop_uploads.values().any(|v| !v.is_empty()) {
            return true;
        }
        let decisions: Vec<_> = self
            .docks
            .iter()
            .filter_map(|d| match &d.state.view {
                Pane::Ssh(v) => Some(v.read(cx).close_decision(cx)),
                _ => None,
            })
            .collect();
        !matches!(
            board::CloseDecision::merge(decisions),
            board::CloseDecision::Close
        )
    }

    pub(crate) fn can_accept_transferred_tab(
        &self,
        src_layout: &Option<crate::ui::panes::Layout>,
        src_headers: &std::collections::HashMap<PaneId, f32>,
        dock: Option<(PaneId, crate::ui::tiles::Dir)>,
        window: &Window,
        cx: &gpui::App,
    ) -> bool {
        if self.closing_window || !self.modals.is_empty() {
            return false;
        }
        let Some((target, dir)) = dock else {
            return true;
        };
        let Some(src_layout) = src_layout else {
            return false;
        };
        let Some(to) = self.ws.tab_index_of(target) else {
            return false;
        };
        if self.is_tmux_pane(target) || self.is_tmux_tab(self.ws.tabs[to].id) {
            return false;
        }
        let Some(mut layout) = self.ws.tabs[to].layout.clone() else {
            return false;
        };
        if !layout.insert_beside(target, dir, src_layout.clone()) {
            return false;
        }
        let heads = self.dock_headers(cx);
        let header = |p: PaneId| {
            heads
                .get(&p)
                .or_else(|| src_headers.get(&p))
                .copied()
                .unwrap_or(0.0)
        };
        crate::ui::dock::fits(&layout, self.tile_box(window), &header)
    }

    pub(crate) fn detach_tab_for_transfer(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(crate::window_hub::TabTransferBundle, Option<String>)> {
        if self.closing_window || !self.modals.is_empty() || self.is_tmux_tab(tab_id) {
            return None;
        }
        // Moving a gateway tab to another window detaches its tmux control session cleanly first
        // so its virtual tabs in this window do not become orphaned across windows.
        self.detach_tmux_gateways_in_tab(tab_id, window, cx);
        let old_idx = self.ws.tab_index_by_id(tab_id)?;
        let old_active = self.ws.active;
        let mut detached = self.ws.take_tab(old_idx)?;
        self.sync_share_roster(cx);
        let moved_ids: Vec<PaneId> = detached.tab.all_panes();
        let moved_ssh: Vec<gpui::EntityId> = detached
            .panes
            .iter()
            .filter_map(|(_, st)| match &st.view {
                Pane::Ssh(v) => Some(v.entity_id()),
                _ => None,
            })
            .collect();

        // Clear source window's subscriptions so events stop routing to the old window.
        for (_, state) in &mut detached.panes {
            state._sub = None;
        }

        // Clean up source window per-pane bookkeeping.
        for id in &moved_ids {
            self.pending.drop_pane(*id);
        }
        if self
            .asked_in_window
            .as_ref()
            .is_some_and(|(p, _, _)| moved_ids.contains(p))
        {
            self.asked_in_window = None;
        }
        self.sync_unlock_dialog(window, cx);
        let quick_saves = self.quick_saves.take_entries(&moved_ids);

        let moved_asks = MovedAsks {
            x11: take_moved_asks(&mut self.x11_asks, |(_, weak)| {
                weak.upgrade()
                    .is_some_and(|v| moved_ssh.contains(&v.entity_id()))
            }),
            agent_fwd: take_moved_asks(&mut self.agent_fwd_asks, |(_, weak)| {
                weak.upgrade()
                    .is_some_and(|v| moved_ssh.contains(&v.entity_id()))
            }),
        };

        self.active_menu = None;
        self.tab_drag_hover = None;
        self.active_tab_drag = None;
        self.tab_tear_off_hint.set(false);

        let mut pending_toast = None;
        // A broadcast of this tab ends (the hub owns it and says why); any other keeps going.
        if let Some(ended) = crate::window_hub::broadcast_tab_moved(self.window_id, tab_id, cx) {
            self.derive_broadcast_flags(cx);
            let msg = ended.message().to_string();
            if self.ws.is_empty() {
                pending_toast = Some(msg);
            } else {
                self.toast(ToastLevel::Info, msg, cx);
            }
        } else {
            // Its panes are in no window until the other window adopts them: the hub must not
            // take them for closed (it checks again when the move is done).
            crate::window_hub::broadcast_transfer_begin(&moved_ids, cx);
        }

        if !self.ws.is_empty() {
            self.reap_docks(window, cx);
            if !preview_survives_close(old_idx, old_active) && self.preview.take().is_some() {
                self.note_preview_dropped(cx);
                self.refresh_palette(window, cx);
            }
            self.select(self.ws.active, window, cx);
            self.schedule_session_save(cx);
        } else {
            self.prune_orphaned_pending_drop_uploads(cx);
        }
        cx.notify();
        Some((
            crate::window_hub::TabTransferBundle {
                detached,
                quick_saves,
                asks: moved_asks,
            },
            pending_toast,
        ))
    }

    pub(crate) fn adopt_detached_tab(
        &mut self,
        mut bundle: crate::window_hub::TabTransferBundle,
        slot: Option<usize>,
        dock: Option<(PaneId, crate::ui::tiles::Dir)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<u64, Box<crate::window_hub::TabTransferBundle>> {
        let prev_active = self.ws.active;
        for (id, state) in &mut bundle.detached.panes {
            let sub =
                self.subscribe_pane(*id, &state.view, state.history_target.as_ref(), window, cx);
            state._sub = Some(sub);
        }
        let idx = self.ws.insert_tab(bundle.detached, slot);
        let inserted_tab_id = self.ws.tabs[idx].id;
        if let Some((target, dir)) = dock
            && !self.dock_tab_onto(inserted_tab_id, target, dir, window, cx)
        {
            let mut rolled_back =
                self.ws
                    .take_tab(idx)
                    .unwrap_or_else(|| crate::ui::panes::DetachedTab {
                        tab: crate::ui::panes::Tab {
                            id: inserted_tab_id,
                            title: String::new(),
                            origin: target,
                            name: None,
                            layout: None,
                            floating: Vec::new(),
                            active: target,
                            zoomed: None,
                        },
                        panes: Default::default(),
                    });
            for (_, state) in &mut rolled_back.panes {
                state._sub = None;
            }
            if !self.ws.is_empty() {
                let restore_idx = prev_active.min(self.ws.tabs.len() - 1);
                self.select(restore_idx, window, cx);
            }
            cx.notify();
            return Err(Box::new(crate::window_hub::TabTransferBundle {
                detached: rolled_back,
                quick_saves: bundle.quick_saves,
                asks: bundle.asks,
            }));
        }
        let recheck = self.quick_saves.insert_entries(bundle.quick_saves);
        for id in recheck {
            self.quick_established(id, cx);
        }
        self.x11_asks.extend(bundle.asks.x11);
        self.agent_fwd_asks.extend(bundle.asks.agent_fwd);
        if dock.is_none() {
            self.select(idx, window, cx);
        }
        self.derive_broadcast_flags(cx);
        self.pump_x11_asks(window, cx);
        self.sync_share_roster(cx);
        self.pump_agent_fwd_asks(window, cx);
        if dock.is_none() {
            self.schedule_session_save(cx);
        }
        cx.notify();
        Ok(inserted_tab_id)
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn settings_for_test(&self) -> &AppSettings {
        &self.settings
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn tab_ids_for_test(&self) -> Vec<u64> {
        self.ws.tabs.iter().map(|t| t.id).collect()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn tab_pane_ids_for_test(&self, tab_id: u64) -> Vec<PaneId> {
        self.ws
            .tab_index_by_id(tab_id)
            .and_then(|i| self.ws.tabs.get(i))
            .map(|t| t.all_panes())
            .unwrap_or_default()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn all_panes_subscribed_for_test(&self) -> bool {
        self.ws.panes().all(|(_, p)| p._sub.is_some())
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn pane_broadcast_flag_for_test(&self, id: PaneId, cx: &gpui::App) -> Option<bool> {
        let tv = self.ws.pane(id)?.view.terminal(cx)?;
        Some(tv.read(cx).broadcast_flag())
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn broadcast_seen_by_this_window_is_on_for_test(&self, cx: &gpui::App) -> bool {
        self.effective_broadcast(cx).is_on()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn run_action_for_test(
        &mut self,
        a: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_action(a, window, cx);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn toolbar_live_state_for_test(
        &self,
        cx: &gpui::App,
    ) -> crate::ui::toolbar::ToolbarLiveState {
        self.toolbar_live_state(cx)
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn status_bar_model_for_test(
        &self,
        cx: &gpui::App,
    ) -> Option<crate::status_bar::StatusBarModel> {
        self.status_bar_model(cx)
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn fleet_summary_for_test(
        &self,
        cx: &gpui::App,
    ) -> crate::widgets_panel::FleetSummary {
        self.fleet_summary(cx)
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn run_toolbar_widget_for_test(
        &mut self,
        kind: nekoterm_store::toolbar::ToolbarWidgetKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_toolbar_widget(kind, window, cx);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn run_send_text_for_test(
        &mut self,
        text: String,
        enter: bool,
        shown: bool,
        unattended: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.run_send_text(text, enter, shown, unattended, window, cx);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn known_quick_commands_for_test(&self) -> &std::collections::HashSet<String> {
        &self.known_quick_commands
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn toasts_entity_id_for_test(&self) -> gpui::EntityId {
        self.toasts.entity_id()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn toggle_float_active_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_float_active(window, cx);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn enable_status_bar_for_test(&mut self, on: bool, cx: &mut Context<Self>) {
        let mut s = (*self.settings).clone();
        crate::status_bar::set_enabled(&mut s, on);
        self.settings = Arc::new(s);
        cx.notify();
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn deliver_or_type_for_test(
        &mut self,
        src: PaneId,
        typed: &crate::view::Typed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.typed_in(src, typed, window, cx);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn modal_count_for_test(&self) -> usize {
        self.modals.len()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn dismiss_top_modal_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.modals.last().map(|m| m.id) {
            self.remove_modal(id, window, cx);
        }
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn request_close_window_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_close_window(window, cx);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn tab_bounds_for_test(&self, idx: usize) -> Option<gpui::Bounds<gpui::Pixels>> {
        self.tab_scroll.bounds_for_item(idx)
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn measured_for_test(&self) -> Option<crate::ui::tiles::Rect> {
        self.measured.get()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn tab_tear_off_hint_for_test(&self) -> bool {
        self.tab_tear_off_hint.get()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn tab_osc_for_test(&self, tab_id: u64) -> Option<String> {
        let i = self.ws.tab_index_by_id(tab_id)?;
        let active = self.ws.tabs[i].active;
        Some(self.ws.pane(active)?.osc.clone())
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn add_ssh_tab_for_test(
        &mut self,
        connected: crate::session::Connected,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (u64, Entity<SshView>) {
        let ov = Layers::default();
        let settings = self.term_settings(&ov, cx);
        let tid = self.theme_id_of(&ov, None, true).to_string();
        let theme = self.renderer_theme(&tid, settings.min_contrast);
        let start = crate::ssh_view::SshStart {
            opts: nekoterm_core::ssh::ConnectOptions::new("127.0.0.1", 22, "tester"),
            label: label.clone(),
            post_login: None,
            bookmark_id: None,
            destination: None,
            notices: Vec::new(),
            x11: crate::x11::Plan::QUICK,
            agent_forwarding: crate::agent_fwd::Plan::QUICK,
            files: false,
            private: false,
            pending_history: None,
            typed_user: false,
            degraded_secrets: false,
            force_new_connection: false,
            reuse_lease: None,
        };
        let view = cx.new(|cx| {
            SshView::new_connected_for_test(start, settings, theme, connected, window, cx)
        });
        let id = PaneId::alloc();
        let pane = Pane::Ssh(view.clone());
        let sub = self.subscribe_pane(id, &pane, None, window, cx);
        let meta = LogMeta {
            overrides: Default::default(),
            host: "127.0.0.1".into(),
            kind: "ssh",
            title: label.clone(),
            stopped: false,
        };
        assert!(self.push_tab(
            id,
            pane,
            label,
            None,
            ov,
            meta,
            None,
            sub,
            Placement::NewTab,
            window,
            cx,
        ));
        let tab_id = *self.tab_ids_for_test().last().expect("inserted tab");
        (tab_id, view)
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn active_tab_id_for_test(&self) -> Option<u64> {
        self.ws.tabs.get(self.ws.active).map(|t| t.id)
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn queue_x11_ask_for_test(
        &mut self,
        req: crate::x11::AskRequest,
        pane: gpui::WeakEntity<SshView>,
    ) {
        self.x11_asks.push_back((req, pane));
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn queue_agent_fwd_ask_for_test(
        &mut self,
        req: crate::agent_fwd::AskRequest,
        pane: gpui::WeakEntity<SshView>,
    ) {
        self.agent_fwd_asks.push_back((req, pane));
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn x11_ask_count_for_test(&self) -> usize {
        self.x11_asks.len()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn agent_fwd_ask_count_for_test(&self) -> usize {
        self.agent_fwd_asks.len()
    }

    /// What closing `panes` does to unfinished transfers of their file browsers or in-band
    /// sessions, and to the partly copied files of failed ones, as sentences (None when there is
    /// nothing to say).
    fn transfers_note(&self, panes: &[PaneId], cx: &gpui::App) -> Option<String> {
        let mut all: Vec<board::CloseDecision> = panes
            .iter()
            .filter_map(|id| match self.pane_any(*id) {
                Some(PaneState {
                    view: Pane::Ssh(v), ..
                }) => Some(v.read(cx).close_decision(cx)),
                _ => None,
            })
            .collect();
        let remaining_hosts: Vec<files_toggle::HostKey> = self
            .ws
            .panes()
            .filter(|(id, _)| !panes.contains(id))
            .filter_map(|(_, p)| match &p.view {
                Pane::Ssh(v) => Some(v.read(cx).host_key()),
                _ => None,
            })
            .collect();
        let orphaned_queued =
            queued_uploads_without_remaining_host(&self.pending_drop_uploads, &remaining_hosts);
        if orphaned_queued > 0 {
            all.push(board::CloseDecision::Close.with_extra_queued(orphaned_queued));
        }
        let sftp_note = match board::CloseDecision::merge(all) {
            board::CloseDecision::Close => None,
            ask => Some(ask.describe(crate::files::SHUTDOWN_BOUND.as_secs())),
        };
        let inband_count = count_active_inband_transfers(&self.ws, panes, cx);
        let inband_note = crate::inband_ui::InbandPaneState::close_warning_for_count(inband_count);
        match (sftp_note, inband_note) {
            (Some(s), Some(i)) => Some(format!("{s} {i}")),
            (Some(s), None) => Some(s),
            (None, Some(i)) => Some(i),
            (None, None) => None,
        }
    }
}

fn count_active_inband_transfers(
    ws: &Workspace<PaneState>,
    panes: &[PaneId],
    cx: &gpui::App,
) -> usize {
    panes
        .iter()
        .filter(|id| {
            ws.pane(**id)
                .and_then(|p| p.view.terminal(cx))
                .is_some_and(|t| t.read(cx).has_active_inband_transfer())
        })
        .count()
}

fn cancel_panes_inband(
    ws: &Workspace<PaneState>,
    ids: &[PaneId],
    cx: &mut gpui::App,
) -> Vec<futures::channel::oneshot::Receiver<bool>> {
    let mut waits = Vec::new();
    for id in ids {
        if let Some(tv) = ws.pane(*id).and_then(|p| p.view.terminal(cx))
            && let Some(rx) = tv.update(cx, |tv, cx| tv.cancel_inband_for_close(cx))
        {
            waits.push(rx);
        }
    }
    waits
}

impl Root {
    /// A closed file browser's transfers were cancelled: remember the clean-up so that quitting
    /// waits for it (bounded).
    fn track_cleanup(&mut self, view: &Pane, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(term_view) = view.terminal(cx) {
            let rx = term_view.update(cx, |v, cx| {
                let rx = v.cancel_inband_for_close(cx);
                v.drop_gpu_images(window);
                rx
            });
            if let Some(rx) = rx {
                self.cleanups
                    .retain_mut(|r| matches!(r.try_recv(), Ok(None)));
                self.cleanups.push(rx);
            }
        }
        if let Pane::RemoteDesktop(v) = view {
            v.update(cx, |v, cx| v.teardown(Some(window), cx));
        }
        if let Pane::Ssh(s) = view {
            s.update(cx, |s, _| s.drop_retired_files_images(window));
        }
        if let Some(f) = view.files(cx) {
            if let Some(hk) = f.read(cx).host_key().map(str::to_string) {
                let closing_eid = f.entity_id();
                let another_open = self
                    .ws
                    .panes()
                    .filter_map(|(pid, _)| self.files_of_id(pid, cx))
                    .chain(self.docks.iter().filter_map(|d| self.files_of_id(d.id, cx)))
                    .any(|other| {
                        other.entity_id() != closing_eid
                            && other.read(cx).host_key() == Some(hk.as_str())
                    });
                if !another_open {
                    self.pending_ledger_resumes.clear_host(&hk);
                }
            }
            // Its open dialogs die with it: they must not stay behind with no owner.
            for eid in f.read(cx).open_dialog_entities() {
                self.handle_request(AppRequest::CloseDialogOf(eid), None, window, cx);
            }
            let places = f.read(cx).leftover_places();
            let rx = f.update(cx, |f, _| {
                f.drop_gpu_images(window);
                f.shutdown(crate::files::SHUTDOWN_BOUND)
            });
            // Told when the clean-up did not finish in time: what may be left, and where.
            let (tx, forwarded) = futures::channel::oneshot::channel();
            cx.spawn(async move |this, cx| {
                let ok = rx.await.unwrap_or(true);
                if !ok {
                    let _ = this.update(cx, |r, cx| {
                        let text = if places.is_empty() {
                            "Some partly copied files could not be removed in time. They are hidden files named .NAME.(16 letters and digits).nekopart.".to_string()
                        } else {
                            format!(
                                "Some partly copied files could not be removed in time and may be left in: {}. They are hidden files named .NAME.(16 letters and digits).nekopart.",
                                places.join(", ")
                            )
                        };
                        r.toast(ToastLevel::Warning, text, cx);
                    });
                }
                let _ = tx.send(ok);
            })
            .detach();
            self.cleanups
                .retain_mut(|rx| matches!(rx.try_recv(), Ok(None)));
            self.cleanups.push(forwarded);
        }
    }

    /// Close a tab: each of its panes closes, and the last one takes the tab with it.
    fn close_tab(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        // One batch: the tab and all its panes leave the workspace together (nothing is re-laid-out
        // or resized on the way out), their sessions end when the states drop, and sizes, titles
        // and focus are settled once, for what is left.
        let Some(tab_id) = self.ws.tabs.get(idx).map(|t| t.id) else {
            return;
        };
        if self.prepare_close_tab_for_tmux(tab_id, window, cx) {
            return;
        }
        // Re-resolve index by `tab_id` because detaching a gateway tab closed its virtual tabs first.
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return;
        };
        self.tmux_virtual_tabs.remove(&tab_id);
        self.cancel_pane_drag(window, cx);
        let old_active = self.ws.active;
        let typing_in = (idx == old_active)
            .then(|| self.ws.active_pane_id())
            .flatten();
        let removed = self.ws.close_tab(idx);
        if removed.is_empty() {
            return;
        }
        let ids: Vec<(PaneId, bool)> = removed.iter().map(|(id, st)| (*id, st.private)).collect();
        for &(id, _) in &ids {
            self.tmux_virtual_panes.remove(&id);
        }
        for (_, st) in &removed {
            self.track_cleanup(&st.view, window, cx);
        }
        drop(removed);
        for &(id, was_private) in &ids {
            crate::window_hub::fleet_pane_ended(Some(self.window_id), id, was_private, cx);
        }
        if let Some(a) = typing_in {
            self.broadcast_active_closed(a, cx);
        }
        self.broadcast_reconcile(false, cx);
        for (id, _) in ids {
            self.pending.drop_pane(id);
        }
        self.prune_marks();
        self.prune_quick_saves();
        self.sync_unlock_dialog(window, cx);
        if !self.ws.is_empty() {
            self.reap_docks(window, cx);
        }
        self.after_tab_removed(idx, old_active, window, cx);
        self.schedule_session_save(cx);
    }

    /// The tab at `tab` is gone (its last pane closed, or it was closed as a batch): quit when it was
    /// the last tab, else pick the tab that is shown now.
    fn after_tab_removed(
        &mut self,
        tab: usize,
        old_active: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_share_roster(cx);
        if self.ws.is_empty() {
            if crate::window_hub::is_last_window(self.window_id, cx) {
                cx.defer(move |cx| {
                    crate::window_hub::quit_now_all(false, cx);
                });
            } else {
                self.close_window_preserving_app(window, cx);
            }
            return;
        }
        // A theme preview belongs to the tab it was shown on: when that tab is the one that
        // closed, another tab moving into its index must not inherit it (`select` compares
        // indexes, and they are equal here).
        if !preview_survives_close(tab, old_active) && self.preview.take().is_some() {
            self.note_preview_dropped(cx);
            self.refresh_palette(window, cx);
        }
        self.select(self.ws.active, window, cx);
    }

    /// The primitive for closing a session. Dropping the pane's state drops its view and
    /// terminal, which ends the session. A pane that is already gone is a no-op, so a late
    /// callback cannot close anything else. Closing a tab's last pane closes the tab.
    fn close_pane(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let closing_dragged = self.float_drag.is_some_and(|s| s.pane_id == id)
            || self.active_pane_drag == Some(id)
            || self.snap_preview.is_some_and(|(p, _)| p == id)
            || matches!(
                self.pane_drag_hover,
                Some(tab_menu::PaneDragHover::Tab { pane, .. })
                    | Some(tab_menu::PaneDragHover::NewTab { pane })
                    if pane == id
            )
            || matches!(
                self.pane_drag_hover,
                Some(tab_menu::PaneDragHover::Pane { src, dst, .. })
                    if src == id || dst == id
            );
        if closing_dragged {
            self.cancel_pane_drag(window, cx);
        }
        // The pane's transfers go with it: the Transfers views and the rail badge read again once
        // this is done (the refresh is deferred).
        self.notify_transfers_changed(cx);
        let old_active = self.ws.active;
        let was_active = self.ws.is_active(id);
        let Some((state, fate)) = self.ws.close_pane(id) else {
            return;
        };
        self.tmux_virtual_panes.remove(&id);
        if let TabFate::Removed { tab_id, .. } = fate {
            self.tmux_virtual_tabs.remove(&tab_id);
        }
        let was_private = state.private;
        // The tree, the map, the active pane and the zoom were updated together by the
        // workspace; dropping the state ends the session and releases the view. A file browser's
        // transfers are cancelled first (its clean-up is remembered for a quit that follows).
        self.track_cleanup(&state.view, window, cx);
        drop(state);
        crate::window_hub::fleet_pane_ended(Some(self.window_id), id, was_private, cx);
        if was_active {
            self.broadcast_active_closed(id, cx);
        }
        self.broadcast_reconcile(false, cx);
        self.pending.drop_pane(id);
        self.prune_marks();
        self.prune_quick_saves();
        self.sync_unlock_dialog(window, cx);
        if !self.ws.is_empty() {
            self.reap_docks(window, cx);
        }
        match fate {
            TabFate::Removed { tab, .. } => self.after_tab_removed(tab, old_active, window, cx),
            TabFate::Kept { tab, .. } => {
                // Only the pane that held the keyboard hands it on (to the neighbour the
                // workspace chose); a pane that was not active closing takes nothing from the user.
                if tab == self.ws.active && was_active {
                    self.intent = Some(Intent::ActivePane);
                }
                self.sync_pane_visibility(cx);
                // The survivors take the freed space.
                self.apply_sizes(window, cx);
                self.refresh_titles(window, cx);
                // The panes left decide the window's look and which pictures are still wanted.
                match look::follow(self.sync_window_effect(window, cx)) {
                    look::Follow::AllPanes => self.apply_to_panes(window, cx),
                    look::Follow::ImagesOnly => self.ensure_images(window, cx),
                }
            }
        }
        self.schedule_session_save(cx);
    }

    fn cycle(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.ws.tabs.len();
        if n > 1 {
            let next = next_tab(self.ws.active, n, delta);
            self.select(next, window, cx);
        }
    }

    // ------------------------------------------------------------ focus
    //
    // See `ui/focus.rs` for the invariant. `sync_focus` is the only function that moves focus
    // between layers and tabs; everything else sets state (or an `Intent`) and calls it.

    fn ai_panel_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.ai_panel_visible
            && self
                .ai_panel
                .read(cx)
                .focus_handles(cx)
                .iter()
                .any(|h| h.contains_focused(window, cx))
    }

    fn any_ai_panel_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.ai_panel
            .read(cx)
            .focus_handles(cx)
            .iter()
            .any(|h| h.contains_focused(window, cx))
    }

    fn widgets_panel_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.widgets_panel_visible
            && self
                .widgets_panel
                .read(cx)
                .focus_handles(cx)
                .iter()
                .any(|h| h.contains_focused(window, cx))
    }

    fn any_widgets_panel_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.widgets_panel
            .read(cx)
            .focus_handles(cx)
            .iter()
            .any(|h| h.contains_focused(window, cx))
    }

    fn fleet_diff_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.fleet_diff_visible
            && self
                .fleet_diff_panel
                .read(cx)
                .focus_handles()
                .iter()
                .any(|h| h.contains_focused(window, cx))
    }

    fn any_fleet_diff_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.fleet_diff_panel
            .read(cx)
            .focus_handles()
            .iter()
            .any(|h| h.contains_focused(window, cx))
    }

    /// Is any docked view that can hold the keyboard drawn (bookmark/Recent list, Quick Commands
    /// drawer, History/Transfers panel, or a Files browser), on any dock side?
    fn left_target_shown(&self) -> bool {
        let (local, remote) = self.dock_shown_sides();
        self.sidebar_visible
            && (self.sidebar_view_shown()
                || self.quick_drawer_shown()
                || self.transfers_shown()
                || local
                || remote)
    }

    /// The stored keyboard home, as far as its panel is drawn (a hidden panel cannot hold it).
    fn shown_key_home(&self) -> Home {
        home_when_shown(
            self.key_home,
            self.left_target_shown(),
            self.ai_panel_visible,
            self.widgets_panel_visible,
            self.fleet_diff_visible,
        )
    }

    /// The one function that records where the user put the keyboard. Called by every press and
    /// drop in a region, and by the keyboard moves that carry it between layers
    /// (`apply_intent`). Gpui focus is moved to follow it by `sync_focus`, which the caller
    /// runs (or defers, from inside an event handler that has not finished yet).
    fn set_key_home(&mut self, home: Home) -> bool {
        let changed = self.key_home != home;
        self.key_home = home;
        changed
    }

    /// The user pressed, or dropped something, in `region`. The keyboard follows the pointer, also
    /// when nothing in the region takes gpui focus (a divider, a label, a scroll bar, a float
    /// header). The focus move is deferred to the end of the event, after the pressed view has
    /// taken the focus it wants itself (a Files row, a search field).
    fn pointer_in(&mut self, region: Region, window: &mut Window, cx: &mut Context<Self>) {
        let blocks = self.focus_state(window, cx).pointer_blocks_panes();
        let next = home_after_pointer(self.key_home, region, blocks);
        if self.set_key_home(next) {
            cx.notify();
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| r.sync_focus(window, cx))
            });
        }
    }

    /// A drag was released in `region`. Only a drag of Files rows or OS files moves the keyboard
    /// there (it is what the regions accept); a tab or float drag released over a panel leaves
    /// the home alone.
    fn drop_in(&mut self, region: Region, window: &mut Window, cx: &mut Context<Self>) {
        let files = std::mem::take(&mut self.files_drag);
        if crate::ui::focus::drop_accepted(files, cx.has_active_drag()) {
            self.pointer_in(region, window, cx);
        }
    }

    /// The home a saved place goes back to: its layer, or the panes when that layer is gone.
    fn restore_home(&self, place: &crate::ui::focus::SavedPlace<FocusHandle>) -> Home {
        home_when_shown(
            place.home,
            self.left_target_shown(),
            self.ai_panel_visible,
            self.widgets_panel_visible,
            self.fleet_diff_visible,
        )
    }

    /// The place to give the keyboard back to when an overlay that opens now closes: the home
    /// (as far as its panel is drawn) and, of what gpui focus is on, only a handle of that layer.
    /// Is `h` inside the overlay that owns the keyboard now (dialog, palette, toolbar editor,
    /// quick-connect bar, pane question)?
    fn top_overlay_holds(&self, h: &FocusHandle, window: &Window, cx: &gpui::App) -> bool {
        let owner = self.focus_state(window, cx).owner();
        match owner {
            Layer::Modal(_) | Layer::Palette | Layer::ToolbarEditor => self
                .focus_target(owner, cx)
                .is_some_and(|c| c.contains(h, window)),
            Layer::QuickConnect => self.focus_target(owner, cx).is_some_and(|c| c == *h),
            Layer::PaneQuestion => self
                .ws
                .active_pane()
                .is_some_and(|(_, p)| p.view.question_handles(cx).contains(h)),
            _ => false,
        }
    }

    fn saved_place_now(
        &self,
        focused: Option<FocusHandle>,
        window: &Window,
        cx: &gpui::App,
    ) -> crate::ui::focus::SavedPlace<FocusHandle> {
        crate::ui::focus::saved_place(self.shown_key_home(), focused, |h| {
            if self.top_overlay_holds(h, window, cx) {
                crate::ui::focus::HandleSite::TopOverlay
            } else {
                self.home_of_handle(h, window, cx)
                    .map_or(crate::ui::focus::HandleSite::Nowhere, |l| {
                        crate::ui::focus::HandleSite::Layer(l)
                    })
            }
        })
    }

    /// The handle a layer takes the keyboard with when nothing finer is known.
    fn home_handle(&self, home: Home, cx: &gpui::App) -> Option<FocusHandle> {
        match home {
            Home::Panes => self.ws.active_pane().map(|(_, p)| p.view.focus_handle(cx)),
            Home::Sidebar => {
                if self.quick_drawer_shown() {
                    Some(self.quick_drawer.read(cx).focus_handle(cx))
                } else if self.sidebar_view_shown() {
                    Some(self.sidebar.read(cx).focus_handle(cx))
                } else if self.transfers_shown() {
                    self.transfers_panel
                        .as_ref()
                        .map(|p| p.read(cx).focus_handle(cx))
                } else {
                    self.first_dock_browser_handle(cx)
                }
            }
            Home::AiPanel => self
                .ai_panel_visible
                .then(|| self.ai_panel.read(cx).primary_focus_handle(cx)),
            Home::WidgetsPanel => self
                .widgets_panel_visible
                .then(|| self.widgets_panel.read(cx).primary_focus_handle(cx)),
            Home::FleetDiff => self
                .fleet_diff_visible
                .then(|| self.fleet_diff_panel.read(cx).primary_focus_handle()),
        }
    }

    /// The home the layer of a focus handle stands for, when it is one of the content layers.
    fn home_of_handle(&self, h: &FocusHandle, window: &Window, cx: &gpui::App) -> Option<Home> {
        if self
            .ws
            .active_pane()
            .is_some_and(|(_, p)| p.view.handles(cx).contains(h))
        {
            Some(Home::Panes)
        } else if self.sidebar_layer_owns_handle(h, window, cx) {
            Some(Home::Sidebar)
        } else if self.ai_panel_visible && self.ai_panel.read(cx).focus_handles(cx).contains(h) {
            Some(Home::AiPanel)
        } else if self.widgets_panel_visible
            && self.widgets_panel.read(cx).focus_handles(cx).contains(h)
        {
            Some(Home::WidgetsPanel)
        } else if self.fleet_diff_visible
            && self.fleet_diff_panel.read(cx).focus_handles().contains(h)
        {
            Some(Home::FleetDiff)
        } else {
            None
        }
    }

    fn focus_state(&self, window: &Window, cx: &gpui::App) -> FocusState {
        let mut st = FocusState {
            menu_open: self.sidebar.read(cx).menu_open() || self.active_menu.is_some(),
            palette_open: self.palette_view.is_some(),
            modals: self.modals.iter().map(|m| m.id).collect(),
            pane_question: self.window_question(window, cx).is_some(),
            toolbar_editor_open: self.toolbar_editor.is_some(),
            ssh_prompt_in_active_tab: self
                .ws
                .active_pane()
                .is_some_and(|(_, p)| p.view.has_prompt(cx)),
            quick_connect_open: self.quick.is_some(),
            sidebar_active: false,
            sidebar_visible: self.left_target_shown(),
            ai_panel_active: false,
            ai_panel_visible: self.ai_panel_visible,
            widgets_panel_active: false,
            widgets_panel_visible: self.widgets_panel_visible,
            fleet_diff_active: false,
            fleet_diff_visible: self.fleet_diff_visible,
        };
        st.set_home(self.shown_key_home());
        st
    }

    /// The handle `owner` should have focused (None: nothing to move, e.g. a context menu).
    fn focus_target(&self, owner: Layer, cx: &gpui::App) -> Option<FocusHandle> {
        match owner {
            Layer::Menu => None,
            Layer::Palette => self
                .palette_view
                .as_ref()
                .map(|(p, _)| p.read(cx).focus_handle(cx)),
            Layer::Modal(id) => self
                .modals
                .iter()
                .find(|m| m.id == id)
                .map(|m| m.focus.clone()),
            Layer::ToolbarEditor => self
                .toolbar_editor
                .as_ref()
                .map(|(e, _)| e.read(cx).focus_handle(cx)),
            Layer::SshPrompt | Layer::Terminal => {
                self.ws.active_pane().map(|(_, p)| p.view.focus_handle(cx))
            }
            Layer::QuickConnect => self
                .quick
                .as_ref()
                .map(|(q, _)| q.read(cx).focus_handle(cx)),
            Layer::Sidebar => self.home_handle(Home::Sidebar, cx),
            Layer::AiPanel => Some(self.ai_panel.read(cx).focus_handle(cx)),
            Layer::WidgetsPanel => Some(self.widgets_panel.read(cx).focus_handle(cx)),
            Layer::FleetDiff => Some(self.fleet_diff_panel.read(cx).focus_handle(cx)),
            Layer::PaneQuestion => self
                .ws
                .active_pane()
                .and_then(|(_, p)| p.view.question_focus(cx)),
        }
    }

    /// Where gpui's focus is, relative to `owner`.
    fn focus_place(&self, owner: Layer, window: &Window, cx: &gpui::App) -> Place {
        let Some(cur) = window.focused(cx) else {
            return Place::Nothing;
        };
        let inside = |h: &FocusHandle| h.contains_focused(window, cx);
        let active_handles = self
            .ws
            .active_pane()
            .map(|(_, p)| p.view.handles(cx))
            .unwrap_or_default();
        let sidebar_has = self.left_has_focus(window, cx);
        let ai_has = self.ai_panel_has_focus(window, cx);
        let widgets_has = self.widgets_panel_has_focus(window, cx);
        let fleet_diff_has = self.fleet_diff_has_focus(window, cx);
        // The pane that holds gpui's focus, when it is one (any of its handles).
        let holder = self
            .ws
            .panes()
            .find(|(_, p)| p.view.handles(cx).contains(&cur))
            .map(|(id, _)| id);
        let quick_inside = self
            .quick
            .as_ref()
            .is_some_and(|(q, _)| inside(&q.read(cx).focus_handle(cx)));
        let palette_inside = self
            .palette_view
            .as_ref()
            .is_some_and(|(p, _)| inside(&p.read(cx).focus_handle(cx)));
        let toolbar_editor_inside = self
            .toolbar_editor
            .as_ref()
            .is_some_and(|(e, _)| inside(&e.read(cx).focus_handle(cx)));
        let owner_has = match owner {
            Layer::Menu => true,
            Layer::Palette => palette_inside,
            Layer::ToolbarEditor => toolbar_editor_inside,
            Layer::Modal(id) => self
                .modals
                .iter()
                .find(|m| m.id == id)
                .is_some_and(|m| inside(&m.focus)),
            Layer::SshPrompt => active_handles.contains(&cur),
            Layer::PaneQuestion => self
                .ws
                .active_pane()
                .is_some_and(|(_, p)| p.view.question_handles(cx).contains(&cur)),
            Layer::Terminal => active_handles.contains(&cur) || cur == self.split_focus,
            Layer::QuickConnect => quick_inside,
            Layer::Sidebar => sidebar_has,
            Layer::AiPanel => ai_has,
            Layer::WidgetsPanel => widgets_has,
            Layer::FleetDiff => fleet_diff_has,
        };
        if owner_has {
            return Place::Owner;
        }
        // A pane that is not the active pane of the active tab: a sibling in the shown tab is its
        // own place (a click moves the keyboard to it through `pane_clicked`, anything else
        // is stray); a pane of another tab is simply "other".
        let active_id = self.ws.active_pane_id();
        if let Some(h) = holder.filter(|h| Some(*h) != active_id) {
            return if self.ws.tab_index_of(h) == Some(self.ws.active) {
                Place::Pane(h)
            } else {
                Place::Other
            };
        }
        let active_pane_not_owner =
            !matches!(owner, Layer::Terminal | Layer::SshPrompt) && active_handles.contains(&cur);
        let other = active_pane_not_owner
            || self.any_left_has_focus(window, cx)
            || (owner != Layer::AiPanel && self.any_ai_panel_has_focus(window, cx))
            || (owner != Layer::WidgetsPanel && self.any_widgets_panel_has_focus(window, cx))
            || (owner != Layer::FleetDiff && self.any_fleet_diff_has_focus(window, cx))
            || (owner != Layer::QuickConnect && quick_inside)
            || (owner != Layer::Palette && palette_inside)
            || (owner != Layer::ToolbarEditor && toolbar_editor_inside)
            || self.modals.iter().any(|m| inside(&m.focus));
        if other { Place::Other } else { Place::Unknown }
    }

    /// The single place that moves gpui focus between layers and tabs.
    fn apply_focus(&mut self, window: &mut Window, h: &FocusHandle) {
        window.focus(h);
    }

    /// Move gpui focus to whoever owns the keyboard, if it is not there already.
    pub(crate) fn sync_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.follow_terminal_check(cx);
        self.sync_focus_with(false, window, cx);
    }

    fn active_container_for(&self, owner: Layer, cx: &gpui::App) -> Option<FocusHandle> {
        match owner {
            Layer::Palette | Layer::Modal(_) | Layer::QuickConnect | Layer::ToolbarEditor => {
                self.focus_target(owner, cx)
            }
            Layer::AiPanel => Some(self.ai_panel.read(cx).focus_handle(cx)),
            Layer::WidgetsPanel => Some(self.widgets_panel.read(cx).focus_handle(cx)),
            Layer::FleetDiff => Some(self.fleet_diff_panel.read(cx).focus_handle(cx)),
            // Tab stays inside the question's dialog.
            Layer::PaneQuestion => self
                .ws
                .active_pane()
                .and_then(|(_, p)| p.view.dialog_focus(cx)),
            _ => None,
        }
    }

    /// Is a dialog (a modal) open in this window?
    pub(crate) fn has_modal(&self) -> bool {
        !self.modals.is_empty()
    }

    /// Is `window` another OS window than this root's own: a view in its own window, whose
    /// listeners run with that window? Whatever lives in this root's window (dialogs, menus,
    /// subscriptions, focus) must then be made in it ([`Root::in_own_window`]): bound to the
    /// view window it would be drawn in the wrong place and die with that window.
    pub(crate) fn foreign(&self, window: &Window) -> bool {
        window.window_handle().window_id() != self.window_id
    }

    /// Run `f` in this root's own window once the current update is over. `raise`: bring that
    /// window up as well (it is about to show a dialog or a menu).
    pub(crate) fn in_own_window(
        &self,
        raise: bool,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Root, &mut Window, &mut Context<Root>) + 'static,
    ) {
        let (me, id) = (cx.entity().downgrade(), self.window_id);
        cx.defer(move |cx| {
            let Some(h) = crate::window_hub::handle_of(id, cx) else {
                return;
            };
            let _ = h.update(cx, |_, window, cx| {
                if raise {
                    window.activate_window();
                }
                if let Some(me) = me.upgrade() {
                    me.update(cx, |r, cx| f(r, window, cx));
                }
            });
        });
    }

    /// A point `at` in the view window `window` (this root's own window: returned as it is),
    /// for a menu that opens in this root's window: the place on screen, inside it.
    pub(crate) fn point_in_own_window(
        at: gpui::Point<gpui::Pixels>,
        from: Option<crate::view_window::Rect>,
        window: &Window,
    ) -> gpui::Point<gpui::Pixels> {
        let Some(from) = from else {
            return at;
        };
        let b = window.bounds();
        let to = crate::view_window::Rect {
            x: f32::from(b.origin.x),
            y: f32::from(b.origin.y),
            w: f32::from(b.size.width),
            h: f32::from(b.size.height),
        };
        let (x, y) = crate::view_window::map_point((f32::from(at.x), f32::from(at.y)), from, to);
        gpui::point(px(x), px(y))
    }

    /// `settled`: a frame has been drawn since the last state change, so a focused handle that
    /// is still outside the owner really is stray (see [`needs_move`]).
    fn sync_focus_with(&mut self, settled: bool, window: &mut Window, cx: &mut Context<Self>) {
        // Called from a view in its own window (its listeners run with that window): the focus
        // rules are this window's, so they run again in it, once the current update is over.
        if self.foreign(window) {
            self.in_own_window(false, cx, move |r, window, cx| {
                r.sync_focus_with(settled, window, cx)
            });
            return;
        }
        // A zoom never hides a prompt (host key, password, login): it ends here, whichever path
        // brought the prompt or the tab.
        self.end_zoom_over_prompt(self.ws.active, window, cx);
        // A panel that is no longer drawn cannot keep the keyboard (instead of getting it back
        // when it reappears).
        self.key_home = self.shown_key_home();
        // Bookkeeping that used to run in render: the window question and the Files side the
        // toolbar acts on.
        self.track_window_question(window, cx);
        self.follow_files_focus(window, cx);
        let owner = self.focus_state(window, cx).owner();
        self.publish_gate(window, cx);
        if let Some(intent) = self.intent.take()
            && self.apply_intent(intent, owner, window, cx)
        {
            self.publish_gate(window, cx);
            return;
        }
        let Some(target) = self.focus_target(owner, cx) else {
            return;
        };
        let place = self.focus_place(owner, window, cx);
        if needs_move(place, settled) {
            self.apply_focus(window, &target);
        }
    }

    /// Carry out a one-shot request if the current owner allows it. True when focus was moved.
    fn apply_intent(
        &mut self,
        intent: Intent,
        owner: Layer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let content_owner = matches!(
            owner,
            Layer::Terminal
                | Layer::SshPrompt
                | Layer::Sidebar
                | Layer::AiPanel
                | Layer::WidgetsPanel
                | Layer::FleetDiff
        );
        // Where the keyboard lives once this request is carried out (None: it keeps its home).
        let new_home = match &intent {
            Intent::ActivePane => Some(Home::Panes),
            Intent::Sidebar | Intent::Dock(_) => Some(Home::Sidebar),
            Intent::AiPanel => Some(Home::AiPanel),
            Intent::WidgetsPanel => Some(Home::WidgetsPanel),
            Intent::FleetDiff => Some(Home::FleetDiff),
            Intent::Restore(place) if content_owner => Some(self.restore_home(place)),
            Intent::Restore(_) => None,
        };
        let target = match intent {
            Intent::ActivePane if content_owner => {
                self.ws.active_pane().map(|(_, p)| p.view.focus_handle(cx))
            }
            Intent::ActivePane if owner == Layer::PaneQuestion => self
                .ws
                .active_pane()
                .and_then(|(_, p)| p.view.question_focus(cx)),
            Intent::Sidebar if content_owner => self.home_handle(Home::Sidebar, cx),
            Intent::AiPanel if self.ai_panel_visible && content_owner => {
                Some(self.ai_panel.read(cx).primary_focus_handle(cx))
            }
            Intent::WidgetsPanel if self.widgets_panel_visible && content_owner => {
                Some(self.widgets_panel.read(cx).primary_focus_handle(cx))
            }
            Intent::FleetDiff if self.fleet_diff_visible && content_owner => {
                Some(self.fleet_diff_panel.read(cx).primary_focus_handle())
            }
            Intent::Dock(h) if content_owner && self.sidebar_layer_owns_handle(&h, window, cx) => {
                Some(h)
            }
            Intent::Restore(place) => {
                if content_owner {
                    // No overlay above: the keyboard goes to the layer it was in (its handle when
                    // it is one of that layer's, else the layer's own), as far as that layer is
                    // still drawn.
                    let home = self.restore_home(&place);
                    place
                        .handle
                        .filter(|h| self.home_of_handle(h, window, cx) == Some(home))
                        .or_else(|| self.home_handle(home, cx))
                } else {
                    // A dialog below the one that closed (or the palette, the quick-connect bar,
                    // the question) still has the keyboard: back into it, never past it.
                    place.handle.filter(|h| match owner {
                        Layer::Modal(_) | Layer::Palette | Layer::ToolbarEditor => self
                            .focus_target(owner, cx)
                            .is_some_and(|c| c.contains(h, window)),
                        Layer::QuickConnect => {
                            self.focus_target(owner, cx).is_some_and(|c| c == *h)
                        }
                        Layer::PaneQuestion => self
                            .ws
                            .active_pane()
                            .is_some_and(|(_, p)| p.view.question_handles(cx).contains(h)),
                        _ => false,
                    })
                }
            }
            _ => None,
        };
        match target {
            Some(h) => {
                if let Some(home) = new_home {
                    self.set_key_home(home);
                }
                self.apply_focus(window, &h);
                true
            }
            None => false,
        }
    }

    /// Cheap check used by `render`: is the focus somewhere the owner does not accept, or does
    /// this window's published gate differ from what its state says? Render only *detects*; the
    /// fix is made by `sync_focus_with` from the deferred callback, never by render itself.
    fn focus_needs_attention(&self, window: &Window, cx: &gpui::App) -> bool {
        let owner = self.focus_state(window, cx).owner();
        let layers = self.layers_open(cx);
        let modals_open = !self.modals.is_empty();
        let gate_stale = crate::ui::focus::WindowGates::read(window, cx, |g| {
            g.is_none_or(|g| {
                g.owner != Some(owner)
                    || g.dialog_open != (layers > 0)
                    || g.modals_open != modals_open
            })
        });
        gate_stale
            || (self.focus_target(owner, cx).is_some()
                && self.focus_place(owner, window, cx) != Place::Owner)
    }

    /// The user did something (key, click, scroll, mouse move, window activation).
    fn touch(&mut self, cx: &mut Context<Self>) {
        crate::window_hub::touch_activity(cx);
    }

    // -------------------------------------------------------- vault lock

    /// Everything that held decrypted secrets lets go (the vault was locked): offers in tabs and
    /// the secrets held by open dialogs. Queued connects stay: they wait for the unlock.
    fn on_vault_locked(&mut self, cx: &mut Context<Self>) {
        if let Some(svc) = app::services(cx) {
            svc.ssh_pool().detach_all();
        }
        for (_, p) in self.ws.panes() {
            match &p.view {
                Pane::Ssh(v) => v.update(cx, |v, cx| v.clear_secrets(cx)),
                Pane::RemoteDesktop(v) => v.update(cx, |v, cx| v.clear_secrets(cx)),
                Pane::Stream(v) => v.update(cx, |v, cx| v.cancel_auto_reconnect(cx)),
                Pane::Local(_) | Pane::Notice(_) => {}
            }
        }
        for d in &self.docks {
            match &d.state.view {
                Pane::Ssh(v) => v.update(cx, |v, cx| v.clear_secrets(cx)),
                Pane::RemoteDesktop(v) => v.update(cx, |v, cx| v.clear_secrets(cx)),
                Pane::Stream(v) => v.update(cx, |v, cx| v.cancel_auto_reconnect(cx)),
                Pane::Local(_) | Pane::Notice(_) => {}
            }
        }
        let fs: Vec<_> = self
            .modals
            .iter()
            .filter_map(|m| m.on_lock.clone())
            .collect();
        for f in fs {
            f(cx);
        }
    }

    // -------------------------------------------------------- sync auto-check

    pub(crate) fn is_temporary_session(&self, cx: &gpui::App) -> bool {
        self.temporary
            || app::is_temporary(cx)
            || app::services(cx).is_some_and(|s| crate::sync_ui::state_dir_for(&s).is_none())
    }

    fn schedule_sync_check(&mut self, cx: &mut Context<Self>) {
        self.sync_check_gen = self.sync_check_gen.wrapping_add(1);
        self.sync_check_task = None;
        if matches!(self.phase, Phase::Ready)
            && !self.is_temporary_session(cx)
            && (!crate::sync_ui::sync_auto_check_of(&self.settings)
                || crate::sync_ui::sync_auto_sync_of(&self.settings)
                || crate::sync_ui::sync_path_of(&self.settings).is_empty())
        {
            // No check will run: a status left from an earlier one would never be corrected.
            crate::sync_auto::update_waiting(cx, |w| w.forget());
        }
        if !matches!(self.phase, Phase::Ready)
            || self.is_temporary_session(cx)
            || !crate::sync_ui::sync_auto_check_of(&self.settings)
            || crate::sync_ui::sync_auto_sync_of(&self.settings)
        {
            return;
        }
        let path_str = crate::sync_ui::sync_path_of(&self.settings);
        if path_str.is_empty() {
            return;
        }
        let Some(svc) = app::services(cx) else {
            return;
        };
        let Some(state_dir) = crate::sync_ui::state_dir_for(&svc) else {
            return;
        };
        let check_gen = self.sync_check_gen;
        let path = std::path::PathBuf::from(path_str);
        self.sync_check_task = Some(cx.spawn(async move |this, cx| {
            // Brief startup delay so initial window setup finishes first.
            cx.background_executor().timer(Duration::from_secs(2)).await;
            loop {
                let p = path.clone();
                let sd = state_dir.clone();
                let res = cx
                    .background_spawn(async move {
                        nekoterm_store::sync::check_remote_update(&p, &sd)
                    })
                    .await;
                let keep_going = this
                    .update(cx, |root, cx| {
                        if root.sync_check_gen != check_gen {
                            return false;
                        }
                        match res {
                            Ok(Some(notice)) => {
                                // Kept for every window until applied or dismissed; the toast is
                                // only for a file nobody was told about yet.
                                let stamp = (notice.revision, notice.sha256);
                                if crate::sync_auto::update_waiting(cx, |w| w.note(stamp)) {
                                    root.toast(
                                        ToastLevel::Info,
                                        format!(
                                            "Sync updates available (revision {}). Open Sync to review.",
                                            notice.revision
                                        ),
                                        cx,
                                    );
                                }
                            }
                            // Nothing newer than what this computer applied.
                            Ok(None) => crate::sync_auto::update_waiting(cx, |w| w.clear()),
                            // The file could not be read now: what was known stays.
                            Err(_) => {}
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    return;
                }
                cx.background_executor()
                    .timer(Duration::from_secs(300))
                    .await;
            }
        }));
    }

    // -------------------------------------------------------- requests

    /// `source`: the modal that sent the request (None: the sidebar, the palette, the quick bar).
    fn handle_request(
        &mut self,
        req: AppRequest,
        source: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match req {
            AppRequest::CloseDialog => {
                // Dialogs close themselves; the sidebar's custom dialogs ask on their behalf.
                if self.palette_view.is_some() {
                    self.close_palette(window, cx);
                } else if let Some(id) = self.modals.last().map(|m| m.id) {
                    self.remove_modal(id, window, cx);
                }
            }
            AppRequest::CloseDialogOf(eid) => {
                if let Some(id) = self
                    .modals
                    .iter()
                    .find(|m| m.view.entity_id() == eid)
                    .map(|m| m.id)
                {
                    self.remove_modal(id, window, cx);
                }
            }
            AppRequest::Open(k) => self.open_dialog(k, window, cx),
            AppRequest::Connect {
                bookmark_id,
                new_tab,
            } => {
                if self.quick.is_some() {
                    self.close_quick_connect(window, cx);
                }
                self.connect_bookmark(
                    bookmark_id,
                    if new_tab {
                        Dest::NewTab
                    } else {
                        Dest::ActiveIfDead
                    },
                    window,
                    cx,
                );
            }
            AppRequest::ConnectFresh { bookmark_id } => {
                if self.quick.is_some() {
                    self.close_quick_connect(window, cx);
                }
                self.connect_bookmark(bookmark_id, Dest::NewTabFresh, window, cx);
            }
            AppRequest::Toast(l, t) => self.toast(l, t, cx),
            AppRequest::RevokeX11Host(fp) => self.revoke_x11_host(fp, cx),
            AppRequest::RevokeAgentFwdHost(fp) => self.revoke_agent_fwd_host(fp, cx),
            AppRequest::BookmarksChanged => {
                self.on_bookmarks_changed(window, cx);
                cx.defer(|cx| {
                    crate::window_hub::broadcast_bookmarks_changed(cx);
                });
            }
            AppRequest::QuickCommandsChanged => {
                self.on_quick_commands_changed(cx);
                let wid = self.window_id;
                cx.defer(move |cx| {
                    crate::window_hub::broadcast_quick_commands_changed(Some(wid), cx);
                });
            }
            AppRequest::CustomizeToolbar(cfg) => {
                self.open_toolbar_editor(Some(cfg), window, cx);
            }
            AppRequest::OpenQuickCommands { create } => {
                self.open_dialog(
                    if create {
                        DialogKind::SettingsQuickNew
                    } else {
                        DialogKind::Settings(SettingsSection::QuickCommands)
                    },
                    window,
                    cx,
                );
            }
            AppRequest::LayoutsChanged => {
                self.on_layouts_changed(cx);
                let wid = self.window_id;
                cx.defer(move |cx| {
                    crate::window_hub::broadcast_layouts_changed(Some(wid), cx);
                });
            }
            AppRequest::ThemesChanged => {
                cx.defer(|cx| {
                    crate::window_hub::reload_all(true, None, cx);
                });
            }
            AppRequest::ThemePreview(id) => self.set_preview(id, window, cx),
            AppRequest::ThemeEdits(t) => self.set_theme_edits(t, window, cx),
            AppRequest::Run(a) => self.run_action(a, window, cx),
            AppRequest::OpenFiles { bookmark_id } => self.open_files(Some(bookmark_id), window, cx),
            AppRequest::VaultUnlocked => {
                let wid = self.window_id;
                cx.defer(move |cx| {
                    crate::window_hub::broadcast_vault_unlocked(wid, cx);
                });
                let fs: Vec<_> = self
                    .modals
                    .iter()
                    .filter(|m| !matches!(m.role, ModalRole::UnlockQueue(_)))
                    .filter_map(|m| m.on_unlock.clone())
                    .collect();
                for f in fs {
                    window.defer(cx, move |w, cx| f(w, cx));
                }
                // Queued connects start only when the Unlock dialog opened *for them* succeeded;
                // an unlock done for another purpose (Settings, the secrets manager) starts nothing.
                if source.is_some() && source == self.unlock_queue_modal().map(|(id, _)| id) {
                    self.start_pending(window, cx);
                }
            }
            AppRequest::VaultLocked => {
                self.on_vault_locked(cx);
                cx.defer(|cx| {
                    crate::window_hub::broadcast_vault_locked(None, cx);
                });
            }
            AppRequest::SaveQuickAsBookmark(text) => self.save_quick_as_bookmark(text, window, cx),
            AppRequest::ConnectQuick(text) => {
                if let Some(id) = source {
                    self.remove_modal(id, window, cx);
                }
                self.connect_recent(text, window, cx);
            }
            AppRequest::AttachContainer(target) => self.attach_container(target, window, cx),
            AppRequest::OpenDiscoveredLocal { title, connect } => {
                if let Some(id) = source {
                    self.remove_modal(id, window, cx);
                }
                self.open_discovered_local(title, connect, window, cx);
            }
            AppRequest::OpenShellProfile(profile) => {
                self.new_local_tab_with_profile(&profile, window, cx)
            }
            AppRequest::SelectTab(tab_id) => {
                if let Some(i) = self.ws.tab_index_by_id(tab_id) {
                    self.select(i, window, cx);
                    self.tab_reveal = TAB_REVEAL_FRAMES;
                }
            }
        }
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn shortcut_is_pending(&self, key: &str) -> bool {
        shortcut_is_pending(
            &self.shortcut_lookups,
            self.modals.iter().map(|m| &m.role),
            key,
        )
    }

    fn unlock_queue_modal(&self) -> Option<(u64, Entity<crate::secrets_ui::UnlockDialog>)> {
        self.modals.iter().find_map(|m| match &m.role {
            ModalRole::UnlockQueue(d) => Some((m.id, d.clone())),
            _ => None,
        })
    }

    fn set_modal_role(&mut self, id: u64, role: ModalRole) {
        if let Some(m) = self.modals.iter_mut().find(|m| m.id == id) {
            if matches!(role, ModalRole::UnlockQueue(_)) {
                // `UnlockQueue` is closed explicitly by `start_pending()` (on its own
                // `VaultUnlocked` or `on_vault_unlocked_elsewhere`); keeping the generic
                // `DialogKind::Unlock` `on_unlock` close handler would cause an unrelated
                // same-window `VaultUnlocked` to close the modal and cancel queued connects.
                m.on_unlock = None;
            }
            m.role = role;
        }
    }

    fn has_port_forwards_modal(&self) -> bool {
        self.modals
            .iter()
            .any(|m| matches!(m.role, ModalRole::PortForwards))
    }

    /// Tell Settings which theme the active tab really uses when that is not the saved one.
    fn publish_tab_theme(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.owns_window_globals(window, cx) {
            return;
        }
        let name = self.ws.active_pane().and_then(|(_, ps)| {
            let id = self.theme_id_of(&ps.layers.clone(), None, true);
            appearance::tab_theme_override(&self.settings.theme_id, &id)
                .map(|id| appearance::find_theme(&self.themes, &id).name.clone())
        });
        if cx
            .try_global::<crate::app::TabThemeOverride>()
            .map(|g| &g.0)
            != Some(&name)
        {
            cx.set_global(crate::app::TabThemeOverride(name));
        }
    }

    /// The root ended a theme preview by itself (the active tab changed or closed): the Settings
    /// dialog, which keeps the theme the user clicked as "chosen", is told so it drops that too.
    fn note_preview_dropped(&mut self, cx: &mut Context<Self>) {
        cx.set_global(crate::app::PreviewDropped);
    }

    /// Show a theme without saving it (`None`: back to the saved one).
    fn set_preview(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.preview == id {
            return;
        }
        self.preview = id;
        self.apply_to_panes(window, cx);
    }

    /// Show a custom theme's colours as they are being edited (`None`: its stored colours).
    fn set_theme_edits(
        &mut self,
        t: Option<Box<nekoterm_store::Theme>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.theme_edits == t {
            return;
        }
        self.theme_edits = t;
        self.edits_cache.clear();
        self.apply_to_panes(window, cx);
    }

    /// Take a dialog off the stack. Hands the keyboard back to what had it before the dialog
    /// opened (if that still belongs to the new owner), drops a theme preview when the last
    /// dialog is gone, and cancels the queued connects if it was the Unlock dialog they waited for.
    fn remove_modal(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pos) = self.modals.iter().position(|m| m.id == id) else {
            return;
        };
        self.quick_editor_closed(id, window, cx);
        let entry = self.modals.remove(pos);
        let closed_role = entry.role.clone();
        match &closed_role {
            ModalRole::Link => self.link_modal_closed(window, cx),
            ModalRole::UnlockQueue(_) => self.cancel_pending(cx),
            ModalRole::Settings => self.refresh_toolbar_refs(cx),
            ModalRole::Sync => crate::window_hub::on_sync_dialog_closed(self.window_id, cx),
            ModalRole::General
            | ModalRole::X11Trust
            | ModalRole::AgentFwdTrust
            | ModalRole::PortForwards
            | ModalRole::ShortcutTrust(_) => {}
        }
        // By id: the top dialog gives the keyboard back to what it saved; one closed below the top
        // hands what it saved to the dialog over it (ui/focus.rs `SavedFocus`).
        if let Some(place) = self.modal_focus.close(id) {
            self.intent = Some(Intent::Restore(place));
        }
        drop(entry);
        if should_drop_preview(&closed_role, self.modals.iter().map(|m| &m.role)) {
            // Unsaved colour edits go with Settings, like a theme only being tried.
            if self.preview.is_some() {
                self.set_preview(None, window, cx);
            }
            if self.theme_edits.is_some() {
                self.set_theme_edits(None, window, cx);
            }
        }
        self.sync_focus(window, cx);
        cx.notify();
        // Whatever dialog just went, the next waiting X11 or agent-forwarding question may now be asked.
        if self.modals.is_empty() {
            self.pump_x11_asks(window, cx);
            self.pump_agent_fwd_asks(window, cx);
        }
    }

    // ------------------------------------------------------ trusted X11 questions

    /// A connection wants trusted X11 forwarding for a host key. Order, written down because
    /// several things can wait at once: an unlock and the "this bookmark changed" question come
    /// before any connection exists, so they are always answered first; the host key question of
    /// a connection (in its pane) comes before this one; among trusted questions the oldest
    /// request goes first, one dialog at a time, and none opens while any other dialog is open
    /// (it opens when the last one closes). A host key allowed by an earlier answer in the queue
    /// is not asked about again.
    fn x11_ask(
        &mut self,
        req: crate::x11::AskRequest,
        pane: gpui::WeakEntity<SshView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.x11_asks.push_back((req, pane));
        self.pump_x11_asks(window, cx);
    }

    /// Work through the queue of trusted questions. The decisions are `x11::next_step`'s (a pure
    /// function with the tests); this only carries them out. The remembered list is read from the
    /// settings this root holds at each decision, so a revoke or an earlier answer is seen at once.
    fn pump_x11_asks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // It reads the id of the dialog it opens (`None` means "refused", and the ask is dropped),
        // so it runs in this root's own window or not at all: a deferred open has no id yet.
        if self.foreign(window) {
            self.in_own_window(true, cx, |r, window, cx| r.pump_x11_asks(window, cx));
            return;
        }
        let Some(svc) = app::services(cx) else {
            return;
        };
        loop {
            let step = {
                let recs = crate::x11::records(&self.settings, svc.trust_key());
                let pending: Vec<crate::x11::Pending<'_>> = self
                    .x11_asks
                    .iter()
                    .map(|(a, _)| crate::x11::Pending {
                        key: &a.key,
                        gone: a.reply.is_gone(),
                    })
                    .collect();
                crate::x11::next_step(
                    &pending,
                    &|k| crate::x11::is_remembered(&recs, k),
                    !self.modals.is_empty(),
                )
            };
            use crate::x11::Step;
            match step {
                Step::Idle | Step::Wait => break,
                // Its connection is gone (pane closed, attempt cancelled).
                Step::Drop(i) => {
                    self.x11_asks.remove(i);
                }
                Step::Remembered(i) => {
                    if let Some((ask, _)) = self.x11_asks.remove(i) {
                        eprintln!("nekoterm: x11 trusted answered from the remembered list");
                        ask.reply.send(crate::x11::Answer::TrustedRemembered);
                    }
                }
                Step::Show(i) => {
                    let Some((ask, _)) = self.x11_asks.remove(i) else {
                        break;
                    };
                    let this = cx.entity();
                    let rec = crate::x11::record(svc.trust_key(), &ask.key, &ask.label);
                    let spec = app::X11TrustSpec {
                        ask,
                        allow: std::rc::Rc::new(move |_window, cx| {
                            let rec = rec.clone();
                            this.update(cx, |r, cx| r.remember_x11_host(rec, cx))
                        }),
                    };
                    if self
                        .open_dialog_id(DialogKind::X11Trust(spec), window, cx)
                        .is_some()
                    {
                        eprintln!("nekoterm: x11 trust question shown");
                        break;
                    }
                    // The dialog could not be opened (storage not ready): its request was dropped
                    // with it, which answers "cancel"; try the next one.
                }
            }
        }
        // Whatever is still queued waits for the open dialog: its pane says so.
        for (ask, pane) in &self.x11_asks {
            if !ask.reply.is_gone() {
                let _ = pane.update(cx, |v, cx| v.set_x11_waiting(true, cx));
            }
        }
    }

    /// Remember a host key as allowed for trusted forwarding: in memory at once, on disk next.
    fn remember_x11_host(&mut self, record: String, cx: &mut Context<Self>) {
        crate::x11::remember(std::sync::Arc::make_mut(&mut self.settings), &record);
        crate::window_hub::update_settings_optimistic(self.settings.clone(), cx);
        app::with_store(
            cx,
            move |s| {
                s.store()
                    .update_settings(|st| {
                        crate::x11::remember(st, &record);
                    })
                    .ok()
            },
            |_, _, _| {},
        );
    }

    /// Settings, Secrets: forget a trusted host. Takes effect in this root's copy of the list at
    /// once, as `remember_x11_host` does, so a question that arrives next is asked, not waved
    /// through; the store is written after. When that write fails the revoke still holds for this
    /// run and the toast says it was not saved.
    fn revoke_x11_host(&mut self, fingerprint: String, cx: &mut Context<Self>) {
        crate::x11::revoke(std::sync::Arc::make_mut(&mut self.settings), &fingerprint);
        crate::window_hub::update_settings_optimistic(self.settings.clone(), cx);
        app::with_store(
            cx,
            move |s| {
                s.store()
                    .update_settings(|st| {
                        crate::x11::revoke(st, &fingerprint);
                    })
                    .map(|_| ())
            },
            |this, r, cx| {
                if let Some(Err(e)) = r {
                    this.toast(
                        ToastLevel::Error,
                        format!(
                            "Revoked for now, but it could not be saved ({}). It may come back after a restart.",
                            app::describe_store_error(&e)
                        ),
                        cx,
                    );
                }
            },
        );
    }

    /// Dismiss any open command palette and return the focus handle that should be restored when
    /// the newly-opened modal closes (never the doomed palette's own focus handle).
    fn take_modal_prev(&mut self, window: &Window, cx: &gpui::App) -> Option<FocusHandle> {
        if self.palette_view.take().is_some() {
            self.palette_prev.take()
        } else {
            self.palette_prev = None;
            window.focused(cx)
        }
    }

    // ------------------------------------------------------ SSH agent forwarding questions

    fn agent_fwd_ask(
        &mut self,
        req: crate::agent_fwd::AskRequest,
        pane: gpui::WeakEntity<SshView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agent_fwd_asks.push_back((req, pane));
        self.pump_agent_fwd_asks(window, cx);
    }

    fn pump_agent_fwd_asks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // As `pump_x11_asks`: it needs the id of the dialog it opens.
        if self.foreign(window) {
            self.in_own_window(true, cx, |r, window, cx| r.pump_agent_fwd_asks(window, cx));
            return;
        }
        let Some(svc) = app::services(cx) else {
            return;
        };
        loop {
            let step = {
                let recs = crate::agent_fwd::records(&self.settings, svc.trust_key());
                let pending: Vec<crate::agent_fwd::Pending<'_>> = self
                    .agent_fwd_asks
                    .iter()
                    .map(|(a, _)| crate::agent_fwd::Pending {
                        key: &a.key,
                        gone: a.reply.is_gone(),
                    })
                    .collect();
                crate::agent_fwd::next_step(
                    &pending,
                    &|k| crate::agent_fwd::is_remembered(&recs, k),
                    !self.modals.is_empty(),
                )
            };
            use crate::agent_fwd::Step;
            match step {
                Step::Idle | Step::Wait => break,
                Step::Drop(i) => {
                    self.agent_fwd_asks.remove(i);
                }
                Step::Remembered(i) => {
                    if let Some((ask, _)) = self.agent_fwd_asks.remove(i) {
                        eprintln!("nekoterm: agent forwarding answered from the remembered list");
                        ask.reply.send(crate::agent_fwd::Answer::Remembered);
                    }
                }
                Step::Show(i) => {
                    let Some((ask, _)) = self.agent_fwd_asks.remove(i) else {
                        break;
                    };
                    let this = cx.entity();
                    let rec = crate::agent_fwd::record(svc.trust_key(), &ask.key, &ask.label);
                    let spec = app::AgentFwdTrustSpec {
                        ask,
                        allow: std::rc::Rc::new(move |_window, cx| {
                            let rec = rec.clone();
                            this.update(cx, |r, cx| r.remember_agent_fwd_host(rec, cx))
                        }),
                    };
                    if self
                        .open_dialog_id(DialogKind::AgentFwdTrust(spec), window, cx)
                        .is_some()
                    {
                        eprintln!("nekoterm: agent forwarding trust question shown");
                        break;
                    }
                }
            }
        }
        for (ask, pane) in &self.agent_fwd_asks {
            if !ask.reply.is_gone() {
                let _ = pane.update(cx, |v, cx| v.set_agent_fwd_waiting(true, cx));
            }
        }
    }

    fn remember_agent_fwd_host(&mut self, record: String, cx: &mut Context<Self>) {
        crate::agent_fwd::remember(std::sync::Arc::make_mut(&mut self.settings), &record);
        crate::window_hub::update_settings_optimistic(self.settings.clone(), cx);
        app::with_store(
            cx,
            move |s| {
                s.store()
                    .update_settings(|st| {
                        crate::agent_fwd::remember(st, &record);
                    })
                    .ok()
            },
            |_, _, _| {},
        );
    }

    fn revoke_agent_fwd_host(&mut self, fingerprint: String, cx: &mut Context<Self>) {
        crate::agent_fwd::revoke(std::sync::Arc::make_mut(&mut self.settings), &fingerprint);
        crate::window_hub::update_settings_optimistic(self.settings.clone(), cx);
        app::with_store(
            cx,
            move |s| {
                s.store()
                    .update_settings(|st| {
                        crate::agent_fwd::revoke(st, &fingerprint);
                    })
                    .map(|_| ())
            },
            |this, r, cx| {
                if let Some(Err(e)) = r {
                    this.toast(
                        ToastLevel::Error,
                        format!(
                            "Revoked for now, but it could not be saved ({}). It may come back after a restart.",
                            app::describe_store_error(&e)
                        ),
                        cx,
                    );
                }
            },
        );
    }
    fn open_dialog(&mut self, kind: DialogKind, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.open_dialog_id(kind, window, cx);
    }

    fn open_dialog_id(
        &mut self,
        kind: DialogKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        // Asked for from a view in its own window: the dialog is this window's (drawn here, its
        // close subscription bound here), and this window comes up to show it.
        if self.foreign(window) {
            self.in_own_window(true, cx, move |r, window, cx| {
                let _ = r.open_dialog_id(kind, window, cx);
            });
            return None;
        }
        let temp = self.is_temporary_session(cx);
        if !crate::dialogs::can_open(&kind, self.services_ready(), temp) {
            if temp && matches!(kind, DialogKind::Sync) {
                self.toast(
                    ToastLevel::Info,
                    "Sync is disabled in temporary sessions.".to_string(),
                    cx,
                );
            }
            return None;
        }
        let prev = self.take_modal_prev(window, cx);
        let before = self.modals.len();
        crate::dialogs::open(self, kind, prev, window, cx);
        let pushed = (self.modals.len() > before)
            .then(|| self.modals.last().map(|m| m.id))
            .flatten();
        self.sync_focus(window, cx);
        cx.notify();
        pushed
    }

    fn open_dialog_with_role(
        &mut self,
        kind: DialogKind,
        role: ModalRole,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        if self.foreign(window) {
            self.in_own_window(true, cx, move |r, window, cx| {
                let _ = r.open_dialog_with_role(kind, role, window, cx);
            });
            return None;
        }
        let id = self.open_dialog_id(kind, window, cx)?;
        self.set_modal_role(id, role);
        Some(id)
    }

    pub(crate) fn on_quick_commands_changed(&mut self, cx: &mut Context<Self>) {
        self.quick_drawer.update(cx, |q, cx| q.reload(cx));
        self.refresh_toolbar_refs(cx);
        cx.notify();
    }

    /// Whether this window owns the currently active GPUI drag.
    ///
    /// GPUI stores `active_drag` globally on `App`, so `cx.stop_active_drag(window)` from a
    /// non-owning background window would abort an active drag in another window.
    fn owns_active_drag(&self, window: &Window, cx: &gpui::App) -> bool {
        if !cx.has_active_drag() {
            return false;
        }
        if let Some(tracker) = cx.try_global::<ActiveDragOwner>() {
            if let Some(owner) = tracker.owner {
                return owner == self.window_id;
            }
            if let Some(pending) = tracker.pending_mouse_down {
                return pending == self.window_id;
            }
        }
        if let Some(drag) = &self.active_tab_drag {
            return drag.source_window == self.window_id;
        }
        if self.float_drag.is_some()
            || self.active_pane_drag.is_some()
            || self.pane_drag_hover.is_some()
            || self.rail_drag.is_some()
            || self.rail_grip
            || self.files_drag
        {
            return true;
        }
        window.is_window_active()
    }

    fn cancel_all_drags(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owns_drag = self.owns_active_drag(window, cx);
        self.cancel_pane_drag(window, cx);
        self.active_tab_drag = None;
        self.tab_drag_hover = None;
        self.tab_tear_off_hint.set(false);
        if owns_drag && cx.has_active_drag() {
            cx.stop_active_drag(window);
            clear_drag_owner_if_owned(self.window_id, cx);
        }
    }

    /// Show `dialog` as the topmost modal (called by `dialogs::open`). Returns its id: everything
    /// attached to the dialog afterwards (callbacks, backdrop) is attached by that id.
    pub(crate) fn push_modal<T>(
        &mut self,
        dialog: Entity<T>,
        role: ModalRole,
        prev: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64
    where
        T: Render + Focusable + EventEmitter<AppRequest>,
    {
        self.cancel_all_drags(window, cx);
        // Every modal is this root's window's (a subscription bound to a view window would die
        // with it, leaving the terminal stuck behind the modal). The id returned here is what the
        // caller attaches its callbacks to, so a push cannot be deferred: a request from a view
        // window is moved to this window at the entry points (`open_dialog_id`,
        // `open_dialog_with_role`, `open_update_details`), before the dialog and its callbacks
        // are made.
        debug_assert!(
            !self.foreign(window),
            "push_modal runs in the root's own window; the entry point defers a foreign one"
        );
        // Asked for while a view window is in front (a browser there emits its request through a
        // subscription bound to this window): this window comes up so the question is seen and
        // the keyboard goes to it, not to the view window, whose content is blocked while a modal
        // is open (`view_window_content`). The caller runs `sync_focus` once its callbacks are
        // attached.
        if crate::view_window::view_window_active(cx) {
            window.activate_window();
        }
        let id = self.next_modal;
        self.next_modal += 1;
        let focus = dialog.read(cx).focus_handle(cx);
        let sub = cx.subscribe_in(
            &dialog,
            window,
            move |this, _d, req: &AppRequest, window, cx| match req {
                // Only the entry's own dialog may close itself, whatever is on top by now.
                AppRequest::CloseDialog => this.remove_modal(id, window, cx),
                other => this.handle_request(other.clone(), Some(id), window, cx),
            },
        );
        let place = self.saved_place_now(prev, window, cx);
        self.modal_focus.push(id, Some(place));
        self.modals.push(ModalEntry {
            id,
            role,
            view: dialog.into(),
            focus,
            on_lock: None,
            on_unlock: None,
            dismiss: None,
            _sub: Some(sub),
        });
        id
    }

    fn modal_mut(&mut self, id: u64) -> Option<&mut ModalEntry> {
        self.modals.iter_mut().find(|m| m.id == id)
    }

    /// Register what dialog `id` does when the vault gets unlocked.
    pub(crate) fn on_unlock_for(
        &mut self,
        id: u64,
        f: std::rc::Rc<dyn Fn(&mut Window, &mut gpui::App)>,
    ) {
        if let Some(m) = self.modal_mut(id) {
            m.on_unlock = Some(f);
        }
    }

    /// Register what dialog `id` does when the vault gets locked (drop revealed secrets).
    pub(crate) fn on_lock_for(&mut self, id: u64, f: std::rc::Rc<dyn Fn(&mut gpui::App)>) {
        if let Some(m) = self.modal_mut(id) {
            m.on_lock = Some(f);
        }
    }

    /// Register what happens when the dimmed backdrop outside dialog `id` is clicked.
    pub(crate) fn on_backdrop_dismiss_for(
        &mut self,
        id: u64,
        f: std::rc::Rc<dyn Fn(&mut Window, &mut gpui::App)>,
    ) {
        if let Some(m) = self.modal_mut(id) {
            m.dismiss = Some(f);
        }
    }

    /// Allow clicking the dimmed backdrop outside dialog `id` to close it.
    pub(crate) fn allow_backdrop_dismiss_for(&mut self, id: u64, cx: &mut Context<Self>) {
        let me = cx.entity();
        self.on_backdrop_dismiss_for(
            id,
            std::rc::Rc::new(move |window, cx| {
                me.update(cx, |r, cx| r.remove_modal(id, window, cx));
            }),
        );
    }

    /// A type-erased dialog (its owner sends its requests, see `DialogKind::Custom`).
    pub(crate) fn push_custom_modal(
        &mut self,
        view: AnyView,
        focus: FocusHandle,
        prev: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.cancel_all_drags(window, cx);
        let id = self.next_modal;
        self.next_modal += 1;
        let place = self.saved_place_now(prev, window, cx);
        self.modal_focus.push(id, Some(place));
        self.modals.push(ModalEntry {
            id,
            role: ModalRole::General,
            view,
            focus,
            on_lock: None,
            on_unlock: None,
            dismiss: None,
            _sub: None,
        });
        id
    }

    /// What the About dialog shows, read now.
    pub(crate) fn about_info(&self, cx: &gpui::App) -> crate::discover::AboutInfo {
        let u = self.update.read(cx);
        crate::discover::AboutInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
            commit: option_env!("NEKOTERM_GIT_COMMIT")
                .filter(|c| !c.is_empty())
                .map(str::to_string),
            channel: u.channel(),
            choice: self.settings.update_channel,
            last_check: u.last_check(),
            auto_checks: u.auto_checks_on(cx),
            now: crate::update::now_secs(),
        }
    }

    /// The update controller (the Settings dialog shows the update mark and "Check now" from it).
    pub(crate) fn update_controller(&self) -> Entity<crate::update::UpdateController> {
        self.update.clone()
    }

    pub(crate) fn services_ready(&self) -> bool {
        matches!(self.phase, Phase::Ready)
    }

    /// A connect needs the vault unlocked: queue it and make sure one Unlock dialog is open.
    fn queue_unlock(
        &mut self,
        bookmark_id: String,
        dest: Dest,
        expect: Option<String>,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending.push(PendingConnect {
            bookmark_id,
            dest,
            label: title.clone(),
            expect,
        });
        let title = crate::ui::display::title_text(&title, "this bookmark");
        self.open_unlock(
            format!("Unlock the password vault to use the saved password for \"{title}\"."),
            window,
            cx,
        );
    }

    /// Make sure one Unlock dialog is open for the queue (the queue's items start when it succeeds).
    /// Returns whether the dialog is open afterwards. When it could not be opened the queue is
    /// dropped (offers go back to plain offers), so callers must not mark anything as waiting.
    fn open_unlock(&mut self, reason: String, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // It marks the dialog as the unlock queue's by its id, and drops the queue when none was
        // opened. From a view window the whole call moves to this window (the queue stays and the
        // dialog will be there: true), instead of reading a deferred open as a refusal.
        if self.foreign(window) {
            self.in_own_window(true, cx, move |r, window, cx| {
                r.open_unlock(reason, window, cx);
            });
            return true;
        }
        if self.unlock_queue_modal().is_some() {
            self.sync_unlock_dialog(window, cx);
            return true;
        }
        if let Some(id) = self.open_dialog_id(DialogKind::Unlock { reason }, window, cx)
            && let Some(dialog) = self.modals.iter().find(|m| m.id == id).and_then(|m| {
                m.view
                    .clone()
                    .downcast::<crate::secrets_ui::UnlockDialog>()
                    .ok()
            })
        {
            self.set_modal_role(id, ModalRole::UnlockQueue(dialog));
            self.sync_unlock_dialog(window, cx);
            true
        } else {
            self.cancel_pending(cx);
            false
        }
    }

    /// Keep the Unlock dialog opened for the queue in step with the queue: it says what waits for
    /// it, and when nothing waits any more (the offer was dismissed, its tab closed, the vault
    /// locked under it) it closes itself.
    fn sync_unlock_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((id, d)) = self.unlock_queue_modal() else {
            return;
        };
        if self.pending.is_empty() {
            self.remove_modal(id, window, cx);
        } else {
            let purposes = self.pending.purposes();
            d.update(cx, |d, cx| d.set_purposes(purposes, cx));
        }
    }

    /// Everything waiting for an unlock is dropped; offers go back to being plain offers, and
    /// queued docked-browser opens release their `dock_opening` slot.
    fn cancel_pending(&mut self, cx: &mut Context<Self>) {
        for p in self.pending.take_all() {
            self.pending_ledger_resumes.clear_bookmark(&p.bookmark_id);
            match p.dest {
                Dest::SaveOffer(pane) => {
                    self.tell_offer(pane, OfferResult::UnlockCancelled, cx);
                }
                Dest::Files(Placement::Dock) => {
                    self.cancel_dock_opening(&files_toggle::HostKey::Bookmark(p.bookmark_id), cx);
                }
                Dest::Pane { id: pane, .. } => {
                    self.cancel_pane_drop_uploads(pane, cx);
                    self.abort_auto_reconnect(pane, cx);
                }
                Dest::Replace(id) | Dest::ReplaceInPlace(id) => {
                    self.end_reconnect(id, cx);
                }
                _ => {}
            }
        }
    }

    /// The Unlock dialog opened for the queue succeeded: run what was waiting.
    fn start_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.pending.take_all();
        if let Some((id, _)) = self.unlock_queue_modal() {
            self.remove_modal(id, window, cx);
        }
        for p in items {
            match p.dest {
                Dest::SaveOffer(pane) => {
                    if let Some(PaneState {
                        view: Pane::Ssh(v), ..
                    }) = self.pane_any(pane)
                    {
                        let v = v.clone();
                        v.update(cx, |v, cx| v.accept_offer(cx));
                    }
                }
                _ => self.connect_bookmark_expect(p.bookmark_id, p.dest, p.expect, window, cx),
            }
        }
    }

    /// An action that does something beyond the window (opens a bookmark), run from a key. A
    /// binding the user has not confirmed (one that came from an imported file) asks first; the
    /// confirmation is kept per chord, action and the fingerprint of what the bookmark resolves to,
    /// jump hosts included (`binding_trust`). It fails closed: with no storage, no bookmark or no
    /// bookmark id the action is not run, and the user is told. What runs is what was confirmed:
    /// the fingerprint goes into the connection, which refuses a bookmark that changed meanwhile.
    fn run_bound_external(
        &mut self,
        chord: Chord,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = action.validate() {
            self.toast(
                ToastLevel::Error,
                format!("\"{}\" was not run: {e}.", action.text()),
                cx,
            );
            return;
        }
        if action.quick_command_id().is_some() {
            return self.run_bound_quick_command(chord, action, window, cx);
        }
        if matches!(action, Action::SendText { .. }) {
            return self.run_bound_send_text(chord, action, window, cx);
        }
        if action.layout_id().is_some() {
            return self.run_bound_layout(chord, action, window, cx);
        }
        // An action that opens nothing (starting broadcast typing): the record carries a keyed
        // fingerprint of its fixed word; without the record it asks, saying what it does.
        if let Some(word) = action.fixed_fingerprint() {
            let rec = app::services(cx).map(|svc| {
                let fp = svc.trust_key().fixed_fingerprint(word);
                binding_trust::record(&chord, &action, &fp)
            });
            if rec
                .as_ref()
                .is_some_and(|r| binding_trust::records(&self.settings).contains(r))
            {
                return self.run_action(action, window, cx);
            }
            let pending_key = format!("{} {}", chord.to_string_canonical(), action.text());
            if self.shortcut_is_pending(&pending_key) {
                return;
            }
            let this = cx.entity();
            let spec = app::ConfirmSpec {
                title: "Run this keyboard shortcut?".into(),
                message: format!(
                    "{} is bound to start broadcast typing: what you type will also be sent to the other panes ({}). This shortcut has not been confirmed yet (it is a new default, or it came from imported or edited settings rather than the Settings dialog). Run it now and allow this shortcut?",
                    chord.pretty(),
                    match &action {
                        Action::ToggleBroadcast {
                            scope: broadcast::Scope::All,
                        } => "in every tab",
                        _ => "in this tab",
                    },
                ),
                confirm_label: "Run and allow".into(),
                danger: true,
                starts_on_confirm: false,
                unattended: true,
                quiet_period: false,
                alt: None,
                details: Vec::new(),
                require_phrase: None,
                then: std::rc::Rc::new(move |window, cx| {
                    let (rec, action) = (rec.clone(), action.clone());
                    this.update(cx, |r, cx| {
                        if let Some(rec) = rec {
                            r.remember_binding(rec, cx);
                        }
                        r.run_action(action, window, cx);
                    })
                }),
            };
            self.open_dialog_with_role(
                DialogKind::Confirm(spec),
                ModalRole::ShortcutTrust(pending_key),
                window,
                cx,
            );
            return;
        }
        let Some(id) = action.bookmark_id().map(str::to_string) else {
            self.toast(
                ToastLevel::Error,
                format!(
                    "\"{}\" was not run: it needs your confirmation and there is nothing to show for it.",
                    action.text()
                ),
                cx,
            );
            return;
        };
        let Some(svc) = app::services(cx) else {
            self.toast(
                ToastLevel::Error,
                "Storage is not available, so this shortcut was not run.".into(),
                cx,
            );
            return;
        };
        let pending_key = format!("{} {}", chord.to_string_canonical(), action.text());
        if self.shortcut_is_pending(&pending_key) {
            return;
        }
        self.shortcut_lookups.insert(pending_key.clone());
        let records = binding_trust::records(&self.settings);
        let lookup_id = id.clone();
        app::bg_in(
            window,
            cx,
            move || {
                let store = svc.store();
                let b = store.get_bookmark(&lookup_id).ok()?;
                let r = binding_trust::resolve(&b, &|i| store.get_bookmark(i).ok());
                Some(binding_trust::Trust::of(svc.trust_key(), &r))
            },
            move |root: &mut Root, trust, window, cx| {
                root.shortcut_lookups.remove(&pending_key);
                let Some(trust) = trust else {
                    root.toast(
                        ToastLevel::Error,
                        format!(
                            "\"{}\" was not run: that bookmark does not exist (any more).",
                            action.text()
                        ),
                        cx,
                    );
                    return;
                };
                let fp = trust.fingerprint.clone();
                let rec = binding_trust::record(&chord, &action, &fp);
                if records.contains(&rec) {
                    return root.connect_bookmark_expect(
                        id,
                        Dest::ActiveIfDead,
                        Some(fp),
                        window,
                        cx,
                    );
                }
                let this = cx.entity();
                let spec = app::ConfirmSpec {
                    title: "Run this keyboard shortcut?".into(),
                    message: format!(
                        "{} is bound to open the bookmark \"{}\". The binding came from imported or edited settings, not from the Settings dialog. Opening it does the following. Run it now and allow this shortcut?",
                        chord.pretty(),
                        crate::ui::display::display_text(&trust.title, 60),
                    ),
                    confirm_label: "Run and allow".into(),
                    danger: true,
                    starts_on_confirm: false,
                    unattended: true,
                    quiet_period: false,
                    alt: None,
                    details: trust.lines.clone(),
                    require_phrase: None,
                    then: std::rc::Rc::new(move |window, cx| {
                        let (rec, id, fp) = (rec.clone(), id.clone(), fp.clone());
                        this.update(cx, |r, cx| {
                            r.remember_binding(rec, cx);
                            r.connect_bookmark_expect(id, Dest::ActiveIfDead, Some(fp), window, cx);
                        })
                    }),
                };
                root.open_dialog_with_role(
                    DialogKind::Confirm(spec),
                    ModalRole::ShortcutTrust(pending_key),
                    window,
                    cx,
                );
            },
        );
    }

    fn remember_binding(&self, record: String, cx: &mut Context<Self>) {
        app::with_store(
            cx,
            move |s| {
                s.store()
                    .update_settings(|st| {
                        binding_trust::apply(st, std::slice::from_ref(&record));
                    })
                    .ok()
            },
            |_, _, _| {},
        );
    }

    fn find_in_focused_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dock_has_focus(window, cx) {
            if let Some(side) = self.focused_dock_side(window, cx) {
                self.files_active = side;
                self.bar_act_on(side, crate::files::BarAction::Filter, window, cx);
            }
            return;
        }
        if let Some(files) = self.ws.active_pane().and_then(|(_, p)| p.view.files(cx)) {
            files.update(cx, |v, cx| {
                v.bar(crate::files::BarAction::Filter, window, cx)
            });
            return;
        }
        match self.active_view(cx) {
            Some(v) => v.update(cx, |v, cx| v.open_find(window, cx)),
            None => self.toast(
                ToastLevel::Info,
                "There is no terminal text to search in this pane yet.".into(),
                cx,
            ),
        }
    }

    fn run_action(&mut self, a: Action, window: &mut Window, cx: &mut Context<Self>) {
        // From a view in its own window (a button there): actions are this window's (tabs,
        // dialogs, menus, the keyboard), so they run in it, brought up.
        if self.foreign(window) {
            self.in_own_window(true, cx, move |r, window, cx| r.run_action(a, window, cx));
            return;
        }
        // Arguments can come from an imported settings file: check them again before running.
        if let Err(e) = a.validate() {
            self.toast(
                ToastLevel::Error,
                format!("\"{}\" was not run: {e}.", a.text()),
                cx,
            );
            return;
        }
        match a {
            Action::NewTab => self.new_local_tab(window, cx),
            Action::NewWindow => {
                cx.defer(|cx| {
                    crate::window_hub::open_new_window(Vec::new(), cx);
                });
            }
            Action::MoveTabToNewWindow => {
                if let Some(t) = self.ws.tabs.get(self.ws.active) {
                    let id = t.id;
                    self.tear_off_tab_by_id(id, window, cx);
                }
            }
            Action::NewTabWithShell => {
                let anchor = gpui::point(
                    (window.viewport_size().width - px(220.0)).max(px(16.0)),
                    px(TAB_BAR_HEIGHT),
                );
                self.open_shell_menu(anchor, window, cx);
            }
            Action::CloseTab => self.request_close_tab(self.ws.active, window, cx),
            Action::MoveTab { direction } => {
                self.move_active_tab(direction == TabMove::Right, window, cx)
            }
            Action::CycleTab { direction } => self.cycle(
                if direction == TabDirection::Next {
                    1
                } else {
                    -1
                },
                window,
                cx,
            ),
            // A position with no tab does nothing (`select` ignores it).
            Action::SwitchToTab { index } => {
                if let Some(i) = crate::ui::tab_number::target(index, self.ws.tabs.len()) {
                    self.select(i, window, cx)
                }
            }
            Action::OpenBookmark { id } => {
                self.connect_bookmark(id, Dest::ActiveIfDead, window, cx)
            }
            Action::SplitPane { direction } => {
                self.split_active(direction, SplitMode::Plain, window, cx)
            }
            Action::SplitPaneLocal { direction } => {
                self.split_active(direction, SplitMode::Local, window, cx)
            }
            Action::RenameTab => self.rename_tab_prompt(self.ws.active, window, cx),
            Action::OpenFiles => self.open_files(None, window, cx),
            Action::PortForwards => self.open_port_forwards(window, cx),
            Action::FilesArrangement => self.toggle_arrangement(window, cx),
            Action::FilesFollowTerminal => self.toggle_follow_terminal(cx),
            Action::FilesGoTerminalFolder => self.go_terminal_folder(cx),
            Action::ClosePane => {
                if let Some(id) = self.ws.active_pane_id() {
                    self.request_close_pane(id, window, cx);
                }
            }
            Action::DetachPane => self.detach_active_pane(window, cx),
            Action::FocusPane { target } => self.focus_pane_move(target, window, cx),
            Action::ResizePane { direction, step } => {
                self.resize_active(direction, step, window, cx)
            }
            Action::ToggleZoom => self.toggle_zoom(window, cx),
            Action::ToggleFloatPane => self.toggle_float_active(window, cx),
            Action::Arrange { mode } => self.arrange_tab(self.ws.active, mode, window, cx),
            Action::SnapPane { zone } => self.snap_active(zone, window, cx),
            Action::ToggleBroadcast { scope } => self.toggle_broadcast(scope, window, cx),
            Action::StopBroadcast => self.stop_broadcast(window, cx),
            Action::PreviousPrompt => self.jump_prompt(true, cx),
            Action::NextPrompt => self.jump_prompt(false, cx),
            Action::FindInTerminal => self.find_in_focused_target(window, cx),
            Action::CopyLastOutput => self.copy_last_output(cx),
            Action::ShowShellIntegration => self.open_dialog(DialogKind::ShellSetup, window, cx),
            // Run from the palette or Settings: the user's own request. A bound key goes through
            // `run_bound_quick_command` instead (`run_bound_external`).
            Action::RunQuickCommand { id } => self.run_quick_command(id, None, false, window, cx),
            Action::SendText { text, enter } => {
                self.run_send_text(text, enter, false, false, window, cx)
            }
            Action::CustomizeToolbar => self.open_toolbar_editor(None, window, cx),
            Action::ToggleToolbar => self.toggle_toolbar(window, cx),
            Action::SaveLayout => self.save_tab_as_layout(None, window, cx),
            Action::OpenLayout { id } => self.open_layout_by_id(id, window, cx),
            Action::CheckForUpdates => self.update.update(cx, |u, cx| u.manual_check(cx)),
            Action::ReportProblem => self.open_dialog(DialogKind::ReportProblem, window, cx),
            Action::ShowShortcuts => self.open_dialog(DialogKind::Shortcuts, window, cx),
            Action::ShowAbout => self.open_dialog(DialogKind::About, window, cx),
            Action::ManageTriggers => self.open_dialog(DialogKind::Triggers, window, cx),
            Action::GenerateSshKey => self.open_dialog(DialogKind::Keygen, window, cx),
            Action::Containers => self.open_dialog(DialogKind::Containers, window, cx),
            Action::DiscoverHosts => self.open_dialog(DialogKind::HostDiscovery, window, cx),
            Action::ToggleAiAssistant => self.toggle_ai_panel(window, cx),
            Action::ToggleWidgets => self.toggle_widgets_panel(window, cx),
            Action::ToggleFleetDiff => self.toggle_fleet_diff_panel(window, cx),
            Action::ManageMcpServers => self.open_dialog(DialogKind::McpServers, window, cx),
            Action::InbandSendFile => {
                self.open_inband_picker(nekoterm_core::inband::Direction::Upload, cx)
            }
            Action::InbandReceiveFile => {
                self.open_inband_picker(nekoterm_core::inband::Direction::Download, cx)
            }
            Action::ToggleTransfers => self.toggle_transfers_view(window, cx),
            Action::FocusPanel { target } => self.focus_panel_action(target, window, cx),
            Action::CyclePanelTab { direction } => {
                self.cycle_panel_tab_action(direction, window, cx)
            }
            Action::ToggleObserveMode => self.toggle_observe_active(window, cx),
            Action::QuickConnect => self.open_quick_connect(None, window, cx),
            Action::ToggleSidebar => self.set_sidebar_visible(!self.sidebar_visible, window, cx),
            Action::ToggleQuickCommands => self.toggle_quick_commands(window, cx),
            Action::FocusSidebar => {
                self.ensure_bookmarks_visible(window, cx);
                self.set_sidebar_visible(true, window, cx);
                self.intent = Some(Intent::Sidebar);
                self.sync_focus(window, cx);
            }
            Action::FocusSearch => {
                self.ensure_bookmarks_visible(window, cx);
                self.set_sidebar_visible(true, window, cx);
                // The shortcut puts the keyboard in the sidebar: store the home, or the owner
                // stays the terminal and the next key is dropped and focus sent back to the pane.
                let owner = self.focus_state(window, cx).owner();
                let home =
                    crate::ui::focus::home_after_shortcut(self.key_home, Home::Sidebar, owner);
                if home == Home::Sidebar {
                    self.set_key_home(home);
                    self.sidebar.update(cx, |s, cx| s.focus_search(window, cx));
                    self.sync_focus(window, cx);
                }
            }
            Action::NewBookmark => self.open_dialog(
                DialogKind::Editor(EditTarget::New {
                    group_id: None,
                    prefill: None,
                }),
                window,
                cx,
            ),
            Action::NewGroup => self
                .sidebar
                .update(cx, |s, cx| s.new_group_prompt(None, cx)),
            Action::Settings => self.open_dialog(
                DialogKind::Settings(SettingsSection::Appearance),
                window,
                cx,
            ),
            Action::OpenProfiles => {
                self.open_dialog(DialogKind::Settings(SettingsSection::Profiles), window, cx)
            }
            Action::Themes => self.open_dialog(
                DialogKind::Settings(SettingsSection::Appearance),
                window,
                cx,
            ),
            Action::CommandPalette => self.open_palette(window, cx),
            Action::ChangeFontSize { change } => {
                if let Some(tv) = self.active_view(cx) {
                    tv.update(cx, |v, cx| v.zoom(change, window, cx));
                }
            }
            Action::ImportExport => self.open_dialog(DialogKind::ImportExport, window, cx),
            Action::SyncNow => self.open_dialog(DialogKind::Sync, window, cx),
            Action::ImportSshConfig => {
                self.open_dialog(DialogKind::SshConfigImport { preselect: None }, window, cx)
            }
            Action::Secrets => self.open_dialog(DialogKind::SecretsManager, window, cx),
            Action::ManageKnownHosts => self.open_dialog(DialogKind::KnownHosts, window, cx),
            Action::LockVault => {
                cx.defer(|cx| {
                    crate::window_hub::lock_vault_global(false, cx);
                });
            }
            Action::CancelKeychainWait => self.cancel_keychain_wait(cx),
            Action::ToggleLogging => self.toggle_logging(cx),
            Action::OpenLogFolder => self.open_log_folder(cx),
            Action::ToggleAsciinemaRecord => self.toggle_asciinema_record(window, cx),
            Action::ExportAsciinema => self.export_asciinema(window, cx),
            Action::SerialToggleDtr => self.with_stream(cx, |v, cx| v.toggle_dtr(cx)),
            Action::SerialToggleRts => self.with_stream(cx, |v, cx| v.toggle_rts(cx)),
            Action::SerialSendBreak => self.with_stream(cx, |v, cx| v.send_break(cx)),
            Action::SerialBaudUp => self.with_stream(cx, |v, cx| v.step_baud(1, cx)),
            Action::SerialBaudDown => self.with_stream(cx, |v, cx| v.step_baud(-1, cx)),
            Action::TelnetDetails => self.with_stream(cx, |v, cx| v.toggle_details(cx)),
            Action::DismissNotices => self.with_stream(cx, |v, cx| v.dismiss_notices(cx)),
            Action::NoticeHistory => self.with_stream(cx, |v, cx| v.toggle_notice_history(cx)),
            Action::Quit => {
                let wid = self.window_id;
                cx.defer(move |cx| {
                    crate::window_hub::request_app_quit(false, wid, cx);
                });
            }
            Action::Reconnect => {
                let target = self
                    .ws
                    .active_pane()
                    .filter(|(_, p)| {
                        matches!(
                            p.view,
                            Pane::Ssh(_) | Pane::Stream(_) | Pane::RemoteDesktop(_)
                        )
                    })
                    .map(|(id, p)| (id, p.title.clone(), p.view.is_live(cx)));
                if let Some((id, title, live)) = target {
                    // Reconnecting a live session ends it: ask first, like closing the tab does.
                    if reconnect_asks(live) {
                        let this = cx.entity();
                        let spec = app::ConfirmSpec {
                            title: "Reconnect?".into(),
                            message: format!(
                                "\"{title}\" still has a running session. Reconnecting ends it and starts a new one."
                            ),
                            confirm_label: "Reconnect".into(),
                            danger: true,
                            starts_on_confirm: true,
                            unattended: false,
                            quiet_period: false,
                            alt: None,
                            details: Vec::new(),
                            require_phrase: None,
                            then: std::rc::Rc::new(move |window, cx| {
                                this.update(cx, |r, cx| r.connect_pane_again(id, false, window, cx))
                            }),
                        };
                        self.open_dialog(DialogKind::Confirm(spec), window, cx);
                    } else {
                        self.connect_pane_again(id, false, window, cx);
                    }
                }
            }
            Action::ReconnectFresh => {
                let target = self
                    .ws
                    .active_pane()
                    .filter(|(_, p)| matches!(p.view, Pane::Ssh(_)))
                    .map(|(id, p)| (id, p.title.clone(), p.view.is_live(cx)));
                if let Some((id, title, live)) = target {
                    if reconnect_asks(live) {
                        let this = cx.entity();
                        let spec = app::ConfirmSpec {
                            title: "Reconnect with a new connection?".into(),
                            message: format!(
                                "\"{title}\" still has a running session. Reconnecting ends this pane's session and opens a fresh independent SSH connection (sibling shared panes stay running)."
                            ),
                            confirm_label: "Reconnect".into(),
                            danger: true,
                            starts_on_confirm: true,
                            unattended: false,
                            quiet_period: false,
                            alt: None,
                            details: Vec::new(),
                            require_phrase: None,
                            then: std::rc::Rc::new(move |window, cx| {
                                this.update(cx, |r, cx| r.connect_pane_again_fresh(id, window, cx))
                            }),
                        };
                        self.open_dialog(DialogKind::Confirm(spec), window, cx);
                    } else {
                        self.connect_pane_again_fresh(id, window, cx);
                    }
                }
            }
        }
    }

    fn open_inband_picker(
        &mut self,
        direction: nekoterm_core::inband::Direction,
        cx: &mut Context<Self>,
    ) {
        let Some(v) = self.active_view(cx) else {
            self.toast(
                ToastLevel::Info,
                "There is no live terminal session in this pane.".into(),
                cx,
            );
            return;
        };
        let res = v.update(cx, |tv, cx| tv.open_inband_picker(direction, cx));
        if let Err(msg) = res {
            self.toast(ToastLevel::Info, msg.into(), cx);
        }
    }

    // ------------------------------------------------------------ panes
    //
    // The tree, the pane map, the tab's active pane and its zoom change together, inside
    // `Workspace` (ui/panes.rs); these functions only decide what to ask of it, then size the
    // panes once (`apply_sizes`) and let `sync_focus` hand the keyboard on.

    /// Split the active pane. A plain split of an SSH, telnet or serial pane opens another session
    /// to the same host (its bookmark, or its quick-connect address, through the ordinary flow:
    /// trust prompts, secrets, unlock); a Private pane, a local pane and a Files pane get a local
    /// shell with the default profile. `Local` is always a local shell. Ends the tab's zoom.
    ///
    /// A Private pane saved nothing (no bookmark, no address), so there is nothing to connect to
    /// again, and a second private connection is the person's to ask for: the split is a local
    /// shell and a toast says why.
    fn split_active(
        &mut self,
        direction: SplitDirection,
        mode: SplitMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::tab_label::{SplitTarget, split_target};
        let Some((target, ps)) = self.ws.active_pane() else {
            return;
        };
        let choice = match mode {
            SplitMode::Local => SplitTarget::LocalShell,
            SplitMode::Plain => split_target(&ps.split_source(cx), false),
        };
        let Some(tab) = self.ws.tab_index_of(target) else {
            return;
        };
        // A split is of the tiled layout: zoom ends first.
        if self.ws.end_zoom(tab) {
            self.sync_pane_visibility(cx);
            self.apply_sizes(window, cx);
            cx.notify();
        }
        let area = self.tile_box(window);
        let Some(rect) = self.ws.tabs[tab]
            .layout
            .as_ref()
            .and_then(|l| l.rect_of(area, target))
        else {
            if self.ws.tabs[tab].is_floating(target) {
                self.toast(
                    ToastLevel::Info,
                    "Dock a floating pane before splitting it.".into(),
                    cx,
                );
            }
            return;
        };
        let axis = direction.axis(rect);
        if self.tmux_split_pane(target, axis, cx) {
            return;
        }
        if let Some(why) = split_refusal(rect, axis) {
            self.toast(ToastLevel::Info, why.message().into(), cx);
            return;
        }
        let at = Placement::Split { target, axis };
        match choice {
            SplitTarget::Bookmark(b) => {
                self.connect_bookmark(b, Dest::Split { target, axis }, window, cx)
            }
            SplitTarget::Quick(text) => {
                if let Err(r) = self.connect_quick_text_at(&text, false, false, at, window, cx) {
                    self.toast(ToastLevel::Warning, r.message, cx);
                }
            }
            SplitTarget::LocalShell
            | SplitTarget::PrivateLocalShell
            | SplitTarget::EditedLocalShell => {
                let why = match choice {
                    SplitTarget::PrivateLocalShell => Some(
                        "This is a private connection, so the split opened a local shell. Use Quick connect with Private to open another private session.",
                    ),
                    SplitTarget::EditedLocalShell => Some(
                        "This tab was reconnected to an edited address, so the split opened a local shell. Use Split with a local shell to skip this message.",
                    ),
                    _ => None,
                };
                if let Some(text) = why {
                    self.toast(ToastLevel::Info, text.into(), cx);
                }
                let start_dir = self.start_dir_for_new_shell(cx);
                self.new_local_at(
                    None,
                    None,
                    Layers::default(),
                    None,
                    None,
                    start_dir,
                    at,
                    window,
                    cx,
                );
            }
        }
    }

    /// Scroll the active pane to the previous or next prompt.
    fn jump_prompt(&mut self, back: bool, cx: &mut Context<Self>) {
        let Some(v) = self.active_view(cx) else {
            return;
        };
        if !v.update(cx, |v, cx| v.jump_prompt(back, cx)) {
            self.toast(
                ToastLevel::Info,
                "No prompt mark that way. Marks come from shell integration (palette: Show shell integration setup).".into(),
                cx,
            );
        }
    }

    /// Copy the output of the active pane's last finished command.
    fn copy_last_output(&mut self, cx: &mut Context<Self>) {
        let Some(v) = self.active_view(cx) else {
            return;
        };
        let (text, level) = match v.update(cx, |v, cx| v.copy_last_output(cx)) {
            Some(false) => ("Copied the output of the last command.", ToastLevel::Info),
            Some(true) => (
                "Copied the output of the last command, cut at 1 MiB.",
                ToastLevel::Info,
            ),
            None => (
                "No finished command output to copy. It needs shell integration (palette: Show shell integration setup).",
                ToastLevel::Info,
            ),
        };
        self.toast(level, text.into(), cx);
    }

    fn toggle_ai_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ai_panel_visible = !self.ai_panel_visible;
        if self.ai_panel_visible {
            if f32::from(window.viewport_size().height) < 600.0 {
                self.widgets_panel_visible = false;
            }
            self.intent = Some(Intent::AiPanel);
        } else if self.any_ai_panel_has_focus(window, cx) {
            self.intent = Some(Intent::ActivePane);
        }
        self.resize_all(window, cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn toggle_widgets_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.widgets_panel_visible = !self.widgets_panel_visible;
        if self.widgets_panel_visible {
            if f32::from(window.viewport_size().height) < 600.0 {
                self.ai_panel_visible = false;
            }
            self.intent = Some(Intent::WidgetsPanel);
        } else if self.any_widgets_panel_has_focus(window, cx) {
            self.intent = Some(Intent::ActivePane);
        }
        self.resize_all(window, cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn toggle_fleet_diff_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fleet_diff_visible = !self.fleet_diff_visible;
        if self.fleet_diff_visible {
            self.intent = Some(Intent::FleetDiff);
        } else if self.any_fleet_diff_has_focus(window, cx) {
            self.intent = Some(Intent::ActivePane);
        }
        self.resize_all(window, cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn open_fleet_diff_for_pane(
        &mut self,
        pane_id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fleet_diff_panel
            .update(cx, |p, cx| p.select_latest_pane(pane_id, cx));
        if !self.fleet_diff_visible {
            self.fleet_diff_visible = true;
            self.resize_all(window, cx);
        }
        self.intent = Some(Intent::FleetDiff);
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn on_fleet_diff_panel_event(
        &mut self,
        ev: crate::fleet_diff_panel::FleetDiffPanelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::fleet_diff_panel::FleetDiffPanelEvent;
        match ev {
            FleetDiffPanelEvent::Close => {
                self.fleet_diff_visible = false;
                self.intent = Some(Intent::ActivePane);
                self.resize_all(window, cx);
                self.sync_focus(window, cx);
                cx.notify();
            }
            FleetDiffPanelEvent::FocusPane(pid) => {
                if !self.focus_pane(pid, window, cx)
                    && !crate::window_hub::focus_pane_across_windows(self.window_id, pid, cx)
                {
                    self.toast(ToastLevel::Info, "That pane is no longer open.".into(), cx);
                }
            }
            FleetDiffPanelEvent::OpenShellSetup => {
                self.open_dialog(DialogKind::ShellSetup, window, cx);
            }
            FleetDiffPanelEvent::StateChanged => {
                self.derive_broadcast_flags(cx);
                self.apply_sizes(window, cx);
                cx.notify();
            }
            FleetDiffPanelEvent::Toast(level, msg) => self.toast(level, msg, cx),
        }
    }

    fn active_pane_is_private(&self, _cx: &gpui::App) -> bool {
        self.ws
            .tabs
            .get(self.ws.active)
            .is_some_and(|t| self.tab_is_private(t))
    }

    fn active_pane_context(&self, cx: &gpui::App) -> crate::ai_panel::ActivePaneContext {
        let is_private = self.active_pane_is_private(cx);
        let input_hidden = self.ws.active_pane().is_some_and(|(_, p)| {
            p.view.has_prompt(cx)
                || p.view
                    .terminal(cx)
                    .is_some_and(|t| t.read(cx).input_hidden())
        });
        let context_text = if !is_private && !input_hidden && self.ai_panel.read(cx).attach_wanted()
        {
            self.active_view(cx).and_then(|v| {
                let tv = v.read(cx);
                tv.last_command_output()
                    .map(|(s, _)| s)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        let vis = tv.visible_context_text(8 * 1024);
                        (!vis.trim().is_empty()).then_some(vis)
                    })
            })
        } else {
            None
        };
        crate::ai_panel::ActivePaneContext {
            is_private,
            input_hidden,
            context_text,
        }
    }

    fn on_ai_panel_event(
        &mut self,
        ev: crate::ai_panel::AiPanelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ai_panel::AiPanelEvent;
        match ev {
            AiPanelEvent::Close => {
                self.ai_panel_visible = false;
                self.intent = Some(Intent::ActivePane);
                self.resize_all(window, cx);
                self.sync_focus(window, cx);
                cx.notify();
            }
            AiPanelEvent::SubmitPrompt => {
                let ctx = self.active_pane_context(cx);
                self.ai_panel
                    .update(cx, |panel, cx| panel.execute_send(ctx, cx));
            }
            AiPanelEvent::InsertCommand(cmd) => self.ai_insert_command(cmd, window, cx),
            AiPanelEvent::RunCommand(cmd) => self.ai_run_command(cmd, window, cx),
            AiPanelEvent::OpenSettings(sec) => {
                self.open_dialog(DialogKind::Settings(sec), window, cx)
            }
            AiPanelEvent::ManageMcp => self.open_dialog(DialogKind::McpServers, window, cx),
            AiPanelEvent::OpenDialog(kind) => self.open_dialog(kind, window, cx),
            AiPanelEvent::Toast(level, msg) => self.toast(level, msg, cx),
        }
    }

    fn on_widgets_panel_event(
        &mut self,
        ev: crate::widgets_panel::WidgetsPanelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::widgets_panel::WidgetsPanelEvent;
        match ev {
            WidgetsPanelEvent::Close => {
                self.widgets_panel_visible = false;
                self.intent = Some(Intent::ActivePane);
                self.resize_all(window, cx);
                self.sync_focus(window, cx);
                cx.notify();
            }
            WidgetsPanelEvent::Toast(level, msg) => self.toast(level, msg, cx),
        }
    }

    fn ai_insert_command(&mut self, cmd: String, window: &mut Window, cx: &mut Context<Self>) {
        let clean = crate::view::quick_text_bytes(&cmd);
        if clean.trim().is_empty() {
            return;
        }
        let Some(src) = self.ws.active_pane_id() else {
            self.toast(
                ToastLevel::Info,
                "There is no active terminal pane to insert into.".into(),
                cx,
            );
            return;
        };
        let gate = self.quick_gate(src, cx);
        if let Some(r) = crate::quick_run::gate_refusal(gate) {
            self.toast(
                ToastLevel::Info,
                crate::quick_run::refusal_message("AI command", r),
                cx,
            );
            return;
        }
        let is_private = self.active_pane_is_private(cx);
        let fw_hit = if crate::prod_shield::firewall_enabled(&self.settings)
            && nekoterm_store::quick_commands::has_line_break(&clean)
            && self.pane_env_label(src, cx).is_production
        {
            let custom = crate::prod_shield::custom_rules(&self.settings);
            crate::prod_shield::inspect_multiline(&clean, &custom)
        } else {
            None
        };
        if fw_hit.is_none() && !ai_insert_needs_confirm(is_private, &cmd, &clean) {
            if let Some(t) = self.ws.pane(src).and_then(|p| p.view.terminal(cx))
                && t.update(cx, |v, cx| v.paste_text(&clean, cx))
            {
                self.toast(
                    ToastLevel::Info,
                    "Inserted command into active terminal (Enter not pressed).".into(),
                    cx,
                );
            }
            return;
        }
        let session = self.quick_session(src, cx);
        let this = cx.entity();
        let clean_send = clean.clone();
        let mut details = Vec::new();
        let (title, message) = if let Some(hit) = fw_hit {
            details.push(binding_trust::DetailLine {
                label: "Prod Shield rule".into(),
                text: crate::ui::display::display_text(&hit.detail, 200),
                danger: true,
            });
            (
                "PROD SHIELD: Insert multi-line command into Production?".to_string(),
                format!(
                    "Multi-line command targets a Production pane and matched a destructive rule ({}). {}",
                    crate::ui::display::display_text(&hit.detail, 160),
                    ai_insert_warning_message(is_private, &cmd, &clean)
                ),
            )
        } else {
            (
                "Insert command into terminal?".to_string(),
                ai_insert_warning_message(is_private, &cmd, &clean),
            )
        };
        details.extend(crate::quick_review::detail_rows(&clean, false));
        let spec = app::ConfirmSpec {
            title,
            message,
            confirm_label: "Insert (no Enter)".into(),
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details,
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let text = clean_send.clone();
                this.update(cx, |r, cx| {
                    if r.ws.active_pane_id() != Some(src) || r.quick_session(src, cx) != session {
                        r.toast(
                            ToastLevel::Info,
                            "Active pane or session changed: command was not inserted.".into(),
                            cx,
                        );
                        return;
                    }
                    if let Some(refusal) = crate::quick_run::gate_refusal(r.quick_gate(src, cx)) {
                        r.toast(
                            ToastLevel::Info,
                            crate::quick_run::refusal_message("AI command", refusal),
                            cx,
                        );
                        return;
                    }
                    if let Some(t) = r.ws.pane(src).and_then(|p| p.view.terminal(cx)) {
                        let _ = t.update(cx, |v, cx| v.paste_text(&text, cx));
                    }
                });
            }),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    fn ai_run_command(&mut self, cmd: String, window: &mut Window, cx: &mut Context<Self>) {
        let clean = crate::view::quick_text_bytes(&cmd);
        if clean.trim().is_empty() {
            return;
        }
        let Some(src) = self.ws.active_pane_id() else {
            self.toast(
                ToastLevel::Info,
                "There is no active terminal pane to run this command in.".into(),
                cx,
            );
            return;
        };
        let gate = self.quick_gate(src, cx);
        if let Some(r) = crate::quick_run::gate_refusal(gate) {
            self.toast(
                ToastLevel::Info,
                crate::quick_run::refusal_message("AI command", r),
                cx,
            );
            return;
        }
        let session = self.quick_session(src, cx);
        let this = cx.entity();
        let clean_send = clean.clone();
        let fw_hit = if crate::prod_shield::firewall_enabled(&self.settings)
            && self.pane_env_label(src, cx).is_production
        {
            let custom = crate::prod_shield::custom_rules(&self.settings);
            crate::prod_shield::inspect_multiline(&clean, &custom)
        } else {
            None
        };
        let mut details = Vec::new();
        let (title, message, confirm_label) = if let Some(hit) = fw_hit {
            details.push(binding_trust::DetailLine {
                label: "Prod Shield rule".into(),
                text: crate::ui::display::display_text(&hit.detail, 200),
                danger: true,
            });
            (
                "PROD SHIELD: Run destructive AI command on Production?".to_string(),
                format!(
                    "This AI-suggested command targets a Production pane and matched a destructive rule ({}). Review every line first ({}).",
                    crate::ui::display::display_text(&hit.detail, 160),
                    crate::quick_review::summary(&clean)
                ),
                "Run anyway".to_string(),
            )
        } else {
            (
                "Run AI-suggested command in terminal?".to_string(),
                format!(
                    "The text below will be sent to the active terminal and Enter will be pressed. Review every line first ({}).",
                    crate::quick_review::summary(&clean)
                ),
                "Run in terminal".to_string(),
            )
        };
        details.extend(crate::quick_review::detail_rows(&clean, true));
        let spec = app::ConfirmSpec {
            title,
            message,
            confirm_label,
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details,
            require_phrase: None,
            then: Rc::new(move |_w, cx| {
                let text = clean_send.clone();
                this.update(cx, |r, cx| {
                    if r.ws.active_pane_id() != Some(src) || r.quick_session(src, cx) != session {
                        r.toast(
                            ToastLevel::Info,
                            "Active pane or session changed: command was not run.".into(),
                            cx,
                        );
                        return;
                    }
                    if let Some(refusal) = crate::quick_run::gate_refusal(r.quick_gate(src, cx)) {
                        r.toast(
                            ToastLevel::Info,
                            crate::quick_run::refusal_message("AI command", refusal),
                            cx,
                        );
                        return;
                    }
                    if let Some(t) = r.ws.pane(src).and_then(|p| p.view.terminal(cx)) {
                        t.update(cx, |v, cx| v.run_text(&text, true, cx));
                    }
                });
            }),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    fn fleet_summary(&self, cx: &gpui::App) -> crate::widgets_panel::FleetSummary {
        let mut out = crate::widgets_panel::FleetSummary {
            tabs: self.ws.tabs.len(),
            broadcast_label: match self.effective_broadcast(cx).scope() {
                None => "Off".into(),
                Some(broadcast::Scope::Tab) => "This tab".into(),
                Some(broadcast::Scope::All) => "All tabs".into(),
            },
            ..Default::default()
        };
        for (_, ps) in self.ws.panes() {
            match &ps.view {
                Pane::Local(_) => out.local_panes += 1,
                Pane::Ssh(v) => {
                    if v.read(cx).files_view().is_some() {
                        out.files_panes += 1;
                    } else {
                        out.ssh_panes += 1;
                    }
                }
                Pane::Stream(v) => match v.read(cx).stream_kind() {
                    crate::streams::plan::StreamKind::Telnet => out.telnet_panes += 1,
                    crate::streams::plan::StreamKind::Serial => out.serial_panes += 1,
                },
                Pane::RemoteDesktop(_) => out.remote_desktop_panes += 1,
                Pane::Notice(_) => {}
            }
        }
        out.active_transfers = crate::window_hub::active_transfers_across_windows_with_local(
            Some((self.window_id, self.unified_active_transfers(cx))),
            cx,
        );
        out
    }

    pub(crate) fn collect_all_live_transfers(
        &self,
        cx: &gpui::App,
    ) -> Vec<crate::transfers_view::UnifiedTransferRow> {
        let local = self.collect_live_transfers(cx);
        crate::window_hub::collect_live_transfers_across_windows_with_local(
            Some((self.window_id, local)),
            cx,
        )
    }

    pub(crate) fn refresh_transfers_from_other_window(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.transfers_panel.clone() {
            cx.defer(move |cx| panel.update(cx, |p, cx| p.refresh_live(cx)));
        }
        self.refresh_strips(cx);
        // The status bar, the Widgets panel and the rail's badge show the running count.
        cx.notify();
    }

    pub(super) fn notify_transfers_changed(&mut self, cx: &mut Context<Self>) {
        self.refresh_transfers_from_other_window(cx);
        let win = self.window_id;
        cx.defer(move |cx| {
            crate::window_hub::broadcast_transfers_changed(Some(win), cx);
        });
    }

    pub(crate) fn unified_active_transfers_public(&self, cx: &gpui::App) -> usize {
        self.unified_active_transfers(cx)
    }

    fn unified_active_transfers(&self, cx: &gpui::App) -> usize {
        let mut active = 0usize;
        for (id, ps) in self.ws.panes() {
            if let Some(f) = self.files_of_id(id, cx) {
                active += f.read(cx).unfinished_transfers();
            }
            if let Some(tv) = ps.view.terminal(cx)
                && tv.read(cx).has_active_inband_transfer()
            {
                active += 1;
            }
        }
        for d in &self.docks {
            if let Some(f) = self.files_of_id(d.id, cx) {
                active += f.read(cx).unfinished_transfers();
            }
        }
        active
    }

    pub(crate) fn collect_live_transfers(
        &self,
        cx: &gpui::App,
    ) -> Vec<crate::transfers_view::UnifiedTransferRow> {
        let now = nekoterm_store::util::now_ms();
        let mut rows = Vec::new();
        for (id, ps) in self.ws.panes() {
            if let Some(f) = self.files_of_id(id, cx) {
                let weak = f.downgrade();
                for snap in f.read(cx).live_transfer_snapshots() {
                    rows.push(crate::transfers_view::row_from_sftp(
                        &snap,
                        weak.clone(),
                        now,
                    ));
                }
            }
            if let Some(tv) = ps.view.terminal(cx)
                && let Some(snap) = tv.read(cx).active_inband_snapshot()
            {
                rows.push(crate::transfers_view::row_from_inband(
                    &snap,
                    tv.downgrade(),
                    now,
                ));
            }
        }
        for d in &self.docks {
            if let Some(f) = self.files_of_id(d.id, cx) {
                let weak = f.downgrade();
                for snap in f.read(cx).live_transfer_snapshots() {
                    rows.push(crate::transfers_view::row_from_sftp(
                        &snap,
                        weak.clone(),
                        now,
                    ));
                }
            }
        }
        rows
    }

    /// Ledger ids this window is waiting to resume.
    pub(crate) fn pending_resume_ids(&self) -> Vec<String> {
        self.pending_ledger_resumes.ids()
    }

    /// Clear the finished transfers of every window's browsers (the Transfers views clear the
    /// ledger, which is shared; a finished row of another window's browser is cleared there).
    pub(crate) fn clear_clean_finished_live_transfers(&mut self, cx: &mut Context<Self>) {
        self.clear_finished_here(cx);
        let win = self.window_id;
        cx.defer(move |cx| crate::window_hub::clear_finished_in_other_windows(win, cx));
    }

    pub(crate) fn clear_finished_here(&mut self, cx: &mut Context<Self>) {
        let mut views = Vec::new();
        for (id, _) in self.ws.panes() {
            if let Some(f) = self.files_of_id(id, cx) {
                views.push(f);
            }
        }
        for d in &self.docks {
            if let Some(f) = self.files_of_id(d.id, cx) {
                views.push(f);
            }
        }
        for f in views {
            f.update(cx, |f, cx| f.clear_clean_finished_rows(cx));
        }
        self.notify_transfers_changed(cx);
    }

    fn find_files_view_for_host_key(&self, host_key: &str, cx: &gpui::App) -> Option<FoundFiles> {
        if host_key.is_empty() {
            return None;
        }
        let mut connecting: Option<FoundFiles> = None;
        let mut offline: Option<FoundFiles> = None;
        for (id, ps) in self.ws.panes() {
            if let Pane::Ssh(v) = &ps.view
                && let Some(f) = v.read(cx).files_view()
            {
                let fr = f.read(cx);
                if !fr.is_private() && fr.host_key() == Some(host_key) {
                    let dest = v
                        .read(cx)
                        .files_destination()
                        .unwrap_or_else(|| v.read(cx).current_destination());
                    let route = v.read(cx).files_route();
                    match fr.link_state() {
                        crate::files::Link::Up => return Some(FoundFiles::Connected(f)),
                        crate::files::Link::Connecting if connecting.is_none() => {
                            connecting = Some(FoundFiles::Connecting(dest, route));
                        }
                        crate::files::Link::Down(_) if offline.is_none() => {
                            offline = Some(FoundFiles::Offline {
                                pane_id: id,
                                is_dock: false,
                                dest,
                                route,
                            });
                        }
                        _ => {}
                    }
                }
            }
        }
        for d in &self.docks {
            if let Pane::Ssh(v) = &d.state.view
                && let Some(f) = v.read(cx).files_view()
            {
                let fr = f.read(cx);
                if !fr.is_private() && fr.host_key() == Some(host_key) {
                    let dest = v
                        .read(cx)
                        .files_destination()
                        .unwrap_or_else(|| v.read(cx).current_destination());
                    let route = v.read(cx).files_route();
                    match fr.link_state() {
                        crate::files::Link::Up => return Some(FoundFiles::Connected(f)),
                        crate::files::Link::Connecting if connecting.is_none() => {
                            connecting = Some(FoundFiles::Connecting(dest, route));
                        }
                        crate::files::Link::Down(_) if offline.is_none() => {
                            offline = Some(FoundFiles::Offline {
                                pane_id: d.id,
                                is_dock: true,
                                dest,
                                route,
                            });
                        }
                        _ => {}
                    }
                }
            }
        }
        connecting.or(offline)
    }

    /// Standalone tab placement used when resuming a persisted SFTP transfer for a bookmark that
    /// has no open `FilesView` yet (e.g. after an app restart): immediately visible, never
    /// rejected by `install_dock`'s `host_still_open` guard, and never reaped by `reap_docks`.
    fn resume_bookmark_placement() -> Placement {
        Placement::NewTab
    }

    pub(crate) fn resume_ledger_sftp(
        &mut self,
        entry: nekoterm_store::TransferLedgerEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let safe_name = crate::ui::display::display_text(&entry.name, 80);
        // Another window may already be waiting to resume this one (the queues are per window).
        let elsewhere = crate::window_hub::pending_resume_ids_in_other_windows(self.window_id, cx)
            .contains(&entry.id);
        if elsewhere || self.pending_ledger_resumes.contains_entry_id(&entry.id) {
            self.toast(
                ToastLevel::Info,
                format!("Already waiting to resume \"{safe_name}\"."),
                cx,
            );
            return;
        }
        if let Some(found) = self.find_files_view_for_host_key(&entry.host_key, cx) {
            match found {
                FoundFiles::Connected(f) => {
                    let res = f.update(cx, |f, cx| f.resume_from_ledger(entry, cx));
                    match res {
                        Ok(()) => {
                            self.toast(ToastLevel::Info, format!("Resuming \"{safe_name}\"."), cx)
                        }
                        Err(msg) => self.toast(ToastLevel::Warning, msg, cx),
                    }
                    self.notify_transfers_changed(cx);
                }
                FoundFiles::Connecting(dest, route) => {
                    let host_key = entry.host_key.clone();
                    if self
                        .pending_ledger_resumes
                        .queue_routed(host_key, entry, dest, route)
                    {
                        self.toast(
                            ToastLevel::Info,
                            format!("Waiting for connection to resume \"{safe_name}\"..."),
                            cx,
                        );
                    }
                }
                FoundFiles::Offline {
                    pane_id,
                    is_dock,
                    dest,
                    route,
                } => {
                    let host_key = entry.host_key.clone();
                    if self
                        .pending_ledger_resumes
                        .queue_routed(host_key, entry, dest, route)
                    {
                        if is_dock {
                            self.reconnect_dock(pane_id, false, window, cx);
                        } else {
                            self.connect_pane_again(pane_id, false, window, cx);
                        }
                        self.toast(
                            ToastLevel::Info,
                            format!("Reconnecting to resume \"{safe_name}\"..."),
                            cx,
                        );
                    }
                }
            }
            return;
        }
        if let Some(bid) = nekoterm_store::pinned_paths::bookmark_id_from_host_key(&entry.host_key)
        {
            if !self.pending_ledger_resumes.mark_in_flight(&entry.id) {
                self.toast(
                    ToastLevel::Info,
                    format!("Already waiting to resume \"{safe_name}\"."),
                    cx,
                );
                return;
            }
            let bid = bid.to_string();
            let bid_bg = bid.clone();
            let entry_clone = entry.clone();
            let svc = app::services(cx);
            app::bg_in(
                window,
                cx,
                move || {
                    svc.and_then(|s| s.store().get_bookmark(&bid_bg).ok())
                        .and_then(|b| match b.session {
                            nekoterm_store::Session::Ssh(ssh) => {
                                let (h, p, u) = crate::connect::resolved_destination(
                                    &ssh.host,
                                    ssh.port,
                                    &ssh.username,
                                );
                                Some(nekoterm_store::Destination::new(&h, p, &u))
                            }
                            _ => None,
                        })
                },
                move |this, expected_dest, window, cx| {
                    this.pending_ledger_resumes.clear_in_flight(&entry_clone.id);
                    let Some(expected_dest) = expected_dest else {
                        this.toast(
                            ToastLevel::Warning,
                            "Cannot resume: SSH bookmark no longer exists. Connect to the host first."
                                .into(),
                            cx,
                        );
                        return;
                    };
                    let host_key = entry_clone.host_key.clone();
                    let safe_name = crate::ui::display::display_text(&entry_clone.name, 80);
                    if this
                        .pending_ledger_resumes
                        .queue(host_key, entry_clone, expected_dest)
                    {
                        this.connect_bookmark(
                            bid,
                            Dest::Files(Self::resume_bookmark_placement()),
                            window,
                            cx,
                        );
                        this.toast(
                            ToastLevel::Info,
                            format!("Connecting to resume \"{safe_name}\"..."),
                            cx,
                        );
                    }
                },
            );
            return;
        }
        // Check if an open non-private SSH terminal pane matches this host key.
        let matching_ssh = self.ws.panes().into_iter().find_map(|(_, ps)| {
            if let Pane::Ssh(v) = &ps.view {
                let vr = v.read(cx);
                if !vr.is_private()
                    && vr.current_pin_host_key().as_deref() == Some(entry.host_key.as_str())
                {
                    return Some((v.clone(), ps.layers.clone(), vr.current_destination()));
                }
            }
            None
        });
        if let Some((view, overrides, expected_dest)) = matching_ssh {
            let host_key = entry.host_key.clone();
            if self
                .pending_ledger_resumes
                .queue(host_key.clone(), entry, expected_dest)
            {
                let start = view
                    .read(cx)
                    .start_for_files(self.settings.ssh_connection_sharing);
                if self
                    .open_ssh_at(
                        start,
                        SavedSecrets::default(),
                        overrides,
                        None,
                        Placement::Dock,
                        window,
                        cx,
                    )
                    .is_some()
                {
                    self.toast(
                        ToastLevel::Info,
                        format!("Opening SFTP to resume \"{safe_name}\"..."),
                        cx,
                    );
                } else {
                    self.pending_ledger_resumes.clear_host(&host_key);
                }
            }
            return;
        }
        let safe_host = crate::ui::display::display_text(&entry.host_label, 80);
        let host = if safe_host.is_empty() {
            "that host"
        } else {
            safe_host.as_str()
        };
        self.toast(
            ToastLevel::Warning,
            format!(
                "Host \"{host}\" is not connected. Connect and open Files to resume \"{safe_name}\".",
            ),
            cx,
        );
    }

    pub(super) fn drain_pending_ledger_resumes(
        &mut self,
        files: &Entity<crate::files::FilesView>,
        actual_dest: Option<nekoterm_store::Destination>,
        actual_route: Option<crate::route_identity::RouteIdentity>,
        cx: &mut Context<Self>,
    ) {
        let Some(host_key) = files.read(cx).host_key().map(str::to_string) else {
            return;
        };
        let Drained {
            matched,
            retargeted,
            rerouted,
        } = self.pending_ledger_resumes.drain_verified(
            &host_key,
            actual_dest.as_ref(),
            actual_route.as_ref(),
        );
        for entry in retargeted {
            let safe_name = crate::ui::display::display_text(&entry.name, 80);
            self.toast(
                ToastLevel::Warning,
                format!("Skipped resuming \"{safe_name}\": destination host changed."),
                cx,
            );
        }
        for entry in rerouted {
            let safe_name = crate::ui::display::display_text(&entry.name, 80);
            self.toast(
                ToastLevel::Warning,
                format!(
                    "Skipped resuming \"{safe_name}\": the connection route changed (jump hosts, proxy or host key). Resume it again if that is what you want."
                ),
                cx,
            );
        }
        if matched.is_empty() {
            return;
        }
        for entry in matched {
            let safe_name = crate::ui::display::display_text(&entry.name, 80);
            let res = files.update(cx, |f, cx| f.resume_from_ledger(entry, cx));
            if let Err(msg) = res {
                self.toast(
                    ToastLevel::Warning,
                    format!("\"{safe_name}\" could not be resumed: {msg}"),
                    cx,
                );
            }
        }
        self.notify_transfers_changed(cx);
    }

    /// Open the live port-forwards dialog for the active SSH pane (or explain why it cannot open).
    fn open_port_forwards(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ssh_view = self.ws.active_pane().and_then(|(_, ps)| match &ps.view {
            Pane::Ssh(v) => Some(v.clone()),
            _ => None,
        });
        match ssh_view {
            Some(v) => self.open_port_forwards_for(&v, window, cx),
            None => self.toast(
                ToastLevel::Info,
                "Port forwards are available on a running SSH pane.".into(),
                cx,
            ),
        }
    }

    /// Open the live port-forwards dialog for a specific SSH pane.
    pub(super) fn open_port_forwards_for(
        &mut self,
        view: &Entity<SshView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_port_forwards_modal() || self.focus_state(window, cx).blocks_content() {
            return;
        }
        let Some(backend) = view.read(cx).forwards_backend() else {
            self.toast(
                ToastLevel::Info,
                "Port forwards are available once the SSH session is connected.".into(),
                cx,
            );
            return;
        };
        let weak = view.downgrade();
        let spec = app::PortForwardsSpec {
            backend,
            on_change: Some(std::rc::Rc::new(move |cx| {
                let _ = weak.update(cx, |_, cx| cx.notify());
            })),
        };
        self.open_dialog(DialogKind::PortForwards(spec), window, cx);
    }

    /// Open the file browser (a Files pane). With a bookmark (from the sidebar's menu) it goes
    /// next to the active SSH pane, or in a tab of its own when the active pane is not SSH. Without
    /// one (the action) it is for the active SSH pane's own host and needs that pane; any other
    /// pane is told to use a bookmark. The browser makes its own connection through the ordinary
    /// flow (trust, unlock and password prompts). A toggle per tab and host
    /// (`files_toggle::decide`): an existing Files pane for the host is focused, or closed when
    /// the keyboard is in it (the bookmark menu never closes).
    fn open_files(
        &mut self,
        bookmark: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The key pressed with the keyboard in the docked Files view leaves it, whatever the tab is.
        if bookmark.is_none() && self.dock_has_focus(window, cx) {
            self.leave_dock(window, cx);
            return;
        }
        let active = self.ws.active_pane().map(|(id, ps)| {
            let ssh_view = match &ps.view {
                Pane::Ssh(v) => Some(v.clone()),
                _ => None,
            };
            let pane_bookmark = ssh_view
                .as_ref()
                .and_then(|v| v.read(cx).bookmark_id().map(str::to_string));
            (
                id,
                ssh_view.is_some(),
                pane_bookmark,
                ps.layers.clone(),
                ssh_view,
            )
        });
        let Some((target, is_ssh, pane_bookmark, overrides, view)) = active else {
            return;
        };
        if bookmark.is_none() && !is_ssh {
            self.toast(
                ToastLevel::Info,
                "Files open for an SSH pane. Use \"Open files\" in a bookmark's menu in the sidebar to pick a host."
                    .into(),
                cx,
            );
            self.set_sidebar_visible(true, window, cx);
            return;
        }
        // Toggle: a Files pane for this host in this tab is focused, or closed when the keyboard
        // is already in it. The host is the bookmark's (the sidebar menu: it never closes, the
        // keyboard did not come through the pane) or the active SSH pane's own.
        let host = match (&bookmark, &view) {
            (Some(b), _) => Some(files_toggle::HostKey::Bookmark(b.clone())),
            (None, Some(v)) => Some(v.read(cx).host_key()),
            (None, None) => None,
        };
        if let Some(host) = host {
            let facts: Vec<files_toggle::PaneFacts> = self
                .ws
                .tab_index_of(target)
                .map(|tab| {
                    self.ws
                        .panes_of(tab)
                        .into_iter()
                        .map(|(id, ps)| match &ps.view {
                            Pane::Ssh(v) => {
                                let v = v.read(cx);
                                files_toggle::PaneFacts {
                                    id,
                                    files: v.is_files(),
                                    host: Some(v.host_key()),
                                    ended: v.is_failed_or_ended(),
                                }
                            }
                            _ => files_toggle::PaneFacts {
                                id,
                                files: false,
                                host: None,
                                ended: false,
                            },
                        })
                        .collect()
                })
                .unwrap_or_default();
            // With the Files view in the left panel on screen the key may belong to it (see
            // `left_panel::files_key`); a Files pane of this host in the tab keeps it.
            let pane_for_host = !matches!(
                files_toggle::decide(&facts, &host, Some(target), false),
                files_toggle::FilesToggle::Open
            );
            if bookmark.is_none() && self.files_key_in_panel(pane_for_host, window, cx) {
                return;
            }
            // Closing needs the keyboard to have come through the panes (not the sidebar, the
            // quick-connect bar, the palette or a dialog) and not the bookmark menu.
            let owner = self.focus_state(window, cx).owner();
            let allow_close = files_toggle::may_close(owner, bookmark.is_some());
            match files_toggle::decide(&facts, &host, Some(target), allow_close) {
                files_toggle::FilesToggle::Open => {}
                files_toggle::FilesToggle::Focus(f) => {
                    if files_toggle::focus_ends_zoom(f, target)
                        && let Some(tab) = self.ws.tab_index_of(f)
                        && self.ws.end_zoom(tab)
                    {
                        self.sync_pane_visibility(cx);
                        self.apply_sizes(window, cx);
                    }
                    self.focus_pane(f, window, cx);
                    return;
                }
                files_toggle::FilesToggle::Close { files, back_to } => {
                    // Nothing changes until the question (if any) is answered: the keyboard moves
                    // to `back_to` inside the close.
                    self.request_close_pane_back_to(files, back_to, window, cx);
                    return;
                }
            }
        }
        // Beside the active SSH pane when it fits; else in a tab.
        let mut at = Placement::NewTab;
        if is_ssh && let Some(tab) = self.ws.tab_index_of(target) {
            if self.ws.end_zoom(tab) {
                self.sync_pane_visibility(cx);
                self.apply_sizes(window, cx);
                cx.notify();
            }
            let area = self.tile_box(window);
            if let Some(rect) = self.ws.tabs[tab]
                .layout
                .as_ref()
                .and_then(|l| l.rect_of(area, target))
            {
                let axis = SplitDirection::Auto.axis(rect);
                if tiles::can_split(rect, axis) {
                    at = Placement::Split { target, axis };
                } else if bookmark.is_none() {
                    self.toast(
                        ToastLevel::Info,
                        "There is not enough room to split this pane.".into(),
                        cx,
                    );
                    return;
                }
            }
        }
        match bookmark.or(pane_bookmark) {
            Some(b) => self.connect_bookmark(b, Dest::Files(at), window, cx),
            None => {
                // A quick-connect pane has no bookmark: its own options (no saved secrets) again.
                let Some(v) = view else { return };
                let start = v
                    .read(cx)
                    .start_for_files(self.settings.ssh_connection_sharing);
                self.open_ssh_at(
                    start,
                    SavedSecrets::default(),
                    overrides,
                    None,
                    at,
                    window,
                    cx,
                );
            }
        }
    }

    /// Move the keyboard to another pane of the active tab (ends the zoom first, so the move is
    /// made across all panes in the tab). At the edge nothing moves.
    fn focus_pane_move(
        &mut self,
        to: tiles::FocusTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(from) = self.ws.active_pane_id() else {
            return;
        };
        let Some(tab) = self.ws.tab_index_of(from) else {
            return;
        };
        if self.ws.end_zoom(tab) {
            self.sync_pane_visibility(cx);
            self.apply_sizes(window, cx);
            cx.notify();
        }
        let area = self.tile_box(window);
        let t = &self.ws.tabs[tab];
        let target = if !t.is_floating(from)
            && let Some(l) = t.layout.as_ref()
            && let Some(next) = l.pick_focus(area, from, to)
            && t.floating.is_empty()
        {
            Some(next)
        } else {
            let all = t.all_panes();
            match to {
                tiles::FocusTarget::Next if all.len() > 1 => {
                    let pos = all.iter().position(|p| *p == from).unwrap_or(0);
                    Some(all[(pos + 1) % all.len()])
                }
                tiles::FocusTarget::Previous if all.len() > 1 => {
                    let pos = all.iter().position(|p| *p == from).unwrap_or(0);
                    Some(all[(pos + all.len() - 1) % all.len()])
                }
                tiles::FocusTarget::Toward(dir) => {
                    let rects = t.pane_rects(area);
                    tiles::neighbour(&rects, from, dir)
                }
                _ => None,
            }
        };
        if let Some(target) = target {
            self.focus_pane(target, window, cx);
        }
    }

    /// Move the active pane's edge (ends the zoom first).
    fn resize_active(
        &mut self,
        dir: tiles::Dir,
        step: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.ws.active_pane_id() else {
            return;
        };
        let Some(tab) = self.ws.tab_index_of(id) else {
            return;
        };
        if self.ws.end_zoom(tab) {
            self.sync_pane_visibility(cx);
        }
        let area = self.tile_box(window);
        if let Some(fp) = self.ws.tabs[tab].floating_pane(id).copied() {
            let delta = f32::from(step) / 100.0;
            let rect = crate::ui::floating::resize_floating_step(fp.rect, dir, delta, area);
            self.ws.resize_floating(id, rect, area);
        } else if let Some(layout) = self.ws.tabs[tab].layout.as_mut() {
            layout.resize(area, id, dir, f32::from(step));
        }
        self.apply_sizes(window, cx);
        cx.notify();
    }

    /// The panes of tab `tab` that are showing a prompt.
    fn prompt_panes(&self, tab: usize, cx: &gpui::App) -> Vec<PaneId> {
        self.ws
            .panes_of(tab)
            .into_iter()
            .filter(|(_, p)| p.view.has_prompt(cx))
            .map(|(id, _)| id)
            .collect()
    }

    /// A pane closes itself (Close on its banner, a clean exit). When its question was in the
    /// window's dialog, that Close was the user's answer there: the dialog goes without a toast.
    fn pane_closes_itself(&mut self, pane: PaneId) {
        if self
            .asked_in_window
            .as_ref()
            .is_some_and(|(p, _, _)| *p == pane)
        {
            self.asked_in_window = None;
        }
    }

    /// The question shown in the window's dialog (`pane_question`, rc.5 #2): the focused pane's
    /// (the active pane of the active tab), when the pane is too small for it and the keyboard is
    /// in the panes. While the user types in the quick-connect bar or the sidebar the question
    /// waits as the pane's mark (review F1, the rule of `pane_wants_focus`); going back to the pane
    /// (Esc in the sidebar, a click on the pane or its mark) brings the dialog up.
    fn window_question(
        &self,
        _window: &Window,
        cx: &gpui::App,
    ) -> Option<(PaneId, crate::pane_question::Question)> {
        use crate::pane_question::{Place as QPlace, place_with};
        if !matches!(self.phase, Phase::Ready) {
            return None;
        }
        let (id, ps) = self.ws.active_pane()?;
        let q = ps.view.question(cx)?;
        let in_panes = self.quick.is_none()
            && self.toolbar_editor.is_none()
            && self.shown_key_home() == Home::Panes;
        (place_with(&q, true, in_panes) == QPlace::Window).then_some((id, q))
    }

    /// How the dialog names a pane: "pane 2, user@host", or "tab 3, user@host" for a tab's only pane.
    fn question_pane_name(&self, pane: PaneId, cx: &gpui::App) -> String {
        let Some(tab) = self.ws.tab_index_of(pane) else {
            return "a closed pane".into();
        };
        let leaves = self
            .ws
            .tabs
            .get(tab)
            .map(|t| t.all_panes())
            .unwrap_or_default();
        let index = leaves.iter().position(|l| *l == pane).map_or(1, |i| i + 1);
        let label = self
            .ws
            .pane(pane)
            .map(|p| p.stable_label(cx))
            .unwrap_or_default();
        crate::pane_question::pane_name(tab + 1, index, leaves.len(), &label)
    }

    /// Does the window's question differ from the one `asked_in_window` recorded? (A pure read.)
    fn window_question_changed(&self, window: &Window, cx: &gpui::App) -> bool {
        let now = self.window_question(window, cx).map(|(p, q)| (p, q.id));
        now != self.asked_in_window.as_ref().map(|(p, id, _)| (*p, *id))
    }

    /// Follow what the window's dialog shows: when it closes or shows another question, say why a
    /// question went away by itself (a toast), and give the keyboard to whoever has it now.
    fn track_window_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = self.window_question(window, cx).map(|(p, q)| (p, q.id));
        if now == self.asked_in_window.as_ref().map(|(p, id, _)| (*p, *id)) {
            return;
        }
        if let Some((pane, id, name)) = self.asked_in_window.take() {
            let ps = self.ws.pane(pane);
            let current = ps.and_then(|p| p.view.question(cx)).map(|q| q.id);
            let answered = ps.map(|p| p.view.answered(cx)).unwrap_or_default();
            if let Some(g) = crate::pane_question::closed(id, ps.is_some(), current, answered) {
                let text = g.message(&name);
                let this = cx.entity();
                window.defer(cx, move |_, cx| {
                    this.update(cx, |r, cx| r.toast(ToastLevel::Info, text, cx))
                });
            }
        }
        self.asked_in_window = now.map(|(p, id)| (p, id, self.question_pane_name(p, cx)));
        // The question moved between the pane and the window: its keyboard goes with it, but never
        // away from a layer the user is typing in (the quick-connect bar, the sidebar).
        if !matches!(
            self.focus_state(window, cx).owner(),
            Layer::Sidebar | Layer::QuickConnect | Layer::AiPanel | Layer::WidgetsPanel
        ) {
            self.intent = Some(Intent::ActivePane);
        }
        let this = cx.entity();
        window.defer(cx, move |window, cx| {
            this.update(cx, |r, cx| {
                r.sync_focus(window, cx);
                cx.notify();
            })
        });
    }

    /// The window's dialog for the focused pane's question, and the highlight around its pane.
    fn window_question_layer(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let (pane, q) = self.window_question(window, cx)?;
        let view = self.ws.pane(pane)?.view.clone();
        let title = crate::pane_question::dialog_title(q.kind, &self.question_pane_name(pane, cx));
        let body = view.window_body(q.id, cx)?;
        let focus = view.dialog_focus(cx)?;
        let p = self.palette;
        let id = q.id;
        let frame = crate::ui::modal::modal_frame(&p, window, title, 640.0, body, None);
        let dialog = div()
            .id("pane-question")
            .track_focus(&focus)
            .capture_key_down(move |ev, window, cx| view.window_key(id, ev, window, cx))
            .child(frame);
        // The pane the question belongs to keeps a highlighted border, drawn over the scrim and
        // under the dialog (scrim, ring, dialog: the ring never crosses the dialog).
        let ring = self.measured.get().and_then(|area| {
            let tab = self.ws.tabs.get(self.ws.active)?;
            let boxed = self.tile_box(window);
            let r = match tab.zoomed {
                Some(z) if z == pane => boxed,
                _ => tab
                    .floating_pane(pane)
                    .map(|fp| fp.rect.to_pixels(boxed))
                    .or_else(|| tab.layout.as_ref().and_then(|l| l.rect_of(boxed, pane)))?,
            };
            Some(
                div()
                    .absolute()
                    .left(px(area.x + r.x))
                    .top(px(area.y + r.y))
                    .w(px(r.w))
                    .h(px(r.h))
                    .border_2()
                    .border_color(hsla(p.accent))
                    .into_any_element(),
            )
        });
        Some(crate::ui::modal::backdrop_over(ring, dialog, 0).into_any_element())
    }

    /// End the zoom of `tab` when it hides a prompt. True when it ended.
    fn end_zoom_over_prompt(
        &mut self,
        tab: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(zoomed) = self.ws.tabs.get(tab).and_then(|t| t.zoomed) else {
            return false;
        };
        let prompts = self.prompt_panes(tab, cx);
        if panes::zoom_hides_prompt(Some(zoomed), &prompts) && self.ws.end_zoom(tab) {
            self.sync_pane_visibility(cx);
            self.apply_sizes(window, cx);
            cx.notify();
            return true;
        }
        false
    }

    // ------------------------------------------------------------ broadcast typing
    //
    // `Broadcast` (ui/broadcast.rs) is the one value; `broadcast_reconcile` keeps it in step with
    // the workspace (closed panes leave it, scope Tab follows the shown tab) and runs wherever
    // the workspace changes shape and before every delivery. Who receives is decided at delivery
    // time, key by key, from the panes' state then.

    /// The panes of the shown tab in layout order, with the tab's id.
    fn shown_tab_panes(&self) -> (u64, Vec<PaneId>) {
        self.ws
            .tabs
            .get(self.ws.active)
            .map_or((0, Vec::new()), |t| (t.id, t.all_panes()))
    }

    /// Every pane of the window, tab by tab.
    fn all_panes(&self) -> Vec<PaneId> {
        self.ws.tabs.iter().flat_map(|t| t.all_panes()).collect()
    }

    pub(crate) fn all_panes_public(&self) -> Vec<PaneId> {
        self.all_panes()
    }

    /// The panes that can receive typing now (live, at their terminal, not opted out of broadcast,
    /// and not an active `tmux -CC` gateway whose stdin carries control-mode commands).
    fn eligible_panes(&self, cx: &gpui::App) -> Vec<PaneId> {
        self.ws
            .panes()
            .filter(|(id, p)| {
                !self.tmux_gateways.contains_key(id)
                    && p.view.at_terminal(cx)
                    && !p.broadcast_opt_out
            })
            .map(|(id, _)| id)
            .collect()
    }

    pub(crate) fn eligible_panes_public(&self, cx: &gpui::App) -> Vec<PaneId> {
        self.eligible_panes(cx)
    }

    pub(crate) fn pane_echo_off_public(&self, id: PaneId, cx: &gpui::App) -> Option<bool> {
        let ps = self.ws.pane(id)?;
        Some(
            ps.view
                .terminal(cx)
                .is_some_and(|t| t.read(cx).input_echo_off()),
        )
    }

    pub(crate) fn pane_input_hidden_public(&self, id: PaneId, cx: &gpui::App) -> Option<bool> {
        let ps = self.ws.pane(id)?;
        Some(
            ps.view
                .terminal(cx)
                .is_some_and(|t| t.read(cx).input_hidden()),
        )
    }

    pub(crate) fn quick_gate_public(
        &self,
        id: PaneId,
        cx: &gpui::App,
    ) -> Option<crate::quick_run::Gate> {
        self.ws.pane(id)?;
        Some(self.quick_gate(id, cx))
    }

    pub(crate) fn deliver_typed_to_local(
        &mut self,
        ids: &[PaneId],
        typed: &crate::view::Typed,
        cx: &mut Context<Self>,
    ) {
        for id in ids {
            if let Some(t) = self.ws.pane(*id).and_then(|p| p.view.terminal(cx)) {
                t.update(cx, |v, cx| v.receive_typed(typed, cx));
            }
        }
    }

    pub(crate) fn paste_into_local(
        &mut self,
        ids: &[PaneId],
        text: &str,
        cx: &mut Context<Self>,
    ) -> usize {
        let mut done = 0;
        for id in ids {
            if let Some(t) = self.ws.pane(*id).and_then(|p| p.view.terminal(cx))
                && t.update(cx, |v, cx| v.paste_text(text, cx))
            {
                done += 1;
            }
        }
        done
    }

    pub(crate) fn run_quick_in_local(
        &mut self,
        ids: &[PaneId],
        text: &str,
        enter: bool,
        cx: &mut Context<Self>,
    ) {
        for id in ids {
            if let Some(t) = self.ws.pane(*id).and_then(|p| p.view.terminal(cx)) {
                t.update(cx, |v, cx| v.run_text(text, enter, cx));
            }
        }
    }

    /// Keep the set true to the world (`Broadcast::reconcile`): closed panes are dropped, a member
    /// that is not at its terminal any more leaves for good, and broadcast ends (with a word) when
    /// the set is below two or scope Tab is not the shown tab. `check_tab` is false while the
    /// workspace is between two states (a tab was removed and the active index is not fixed yet).
    fn broadcast_reconcile(&mut self, check_tab: bool, cx: &mut Context<Self>) {
        if !crate::window_hub::global_broadcast(cx).is_on() {
            return;
        }
        let local_all = self.all_panes();
        let local_eligible = self.eligible_panes(cx);
        let shown = if check_tab {
            self.ws.tabs.get(self.ws.active).map(|t| t.id)
        } else {
            None
        };
        self.publish_local_prod_panes(cx);
        let ended = crate::window_hub::reconcile_broadcast(
            Some((self.window_id, &local_all, &local_eligible, shown)),
            cx,
        );
        self.broadcast_ended(ended, cx);
    }

    fn broadcast_active_closed(&mut self, id: PaneId, cx: &mut Context<Self>) {
        if crate::window_hub::global_broadcast(cx).is_on() {
            self.publish_local_prod_panes(cx);
            let ended = crate::window_hub::broadcast_active_closed(Some(self.window_id), id, cx);
            self.broadcast_ended(ended, cx);
        }
    }

    /// Say why broadcast ended by itself.
    fn broadcast_ended(&mut self, ended: Option<broadcast::Ended>, cx: &mut Context<Self>) {
        self.derive_broadcast_flags(cx);
        if let Some(e) = ended {
            self.toast(ToastLevel::Info, e.message().into(), cx);
        }
        cx.notify();
    }

    /// Who receives a keystroke typed in the active pane (the active pane included); empty
    /// means the active pane alone.
    fn broadcast_targets(&self, cx: &gpui::App) -> Vec<PaneId> {
        let Some(active) = self.ws.active_pane_id() else {
            return Vec::new();
        };
        let bc = self.effective_broadcast(cx);
        let (_, shown) = self.shown_tab_panes();
        let local_eligible = self.eligible_panes(cx);
        let eligible = if bc.scope() == Some(broadcast::Scope::All) {
            crate::window_hub::eligible_panes_across_windows_with_local(
                Some((self.window_id, &local_eligible)),
                cx,
            )
        } else {
            local_eligible
        };
        broadcast::targets(&bc, &shown, active, &eligible)
    }

    /// The other receivers of what `src` typed, and what to do with each: when the source's terminal
    /// hides the input (echo off: a password), only receivers whose own terminal hides it now get
    /// it, the others drop it and leave. The prompt-text rule is not asked here: a wrong "yes" would
    /// drop keys from slower panes. Returns the panes to deliver to (still members).
    fn broadcast_receivers(
        &mut self,
        src: PaneId,
        source_hidden: bool,
        targets: &[PaneId],
        cx: &mut Context<Self>,
    ) -> Vec<PaneId> {
        let receivers: Vec<(PaneId, bool)> = targets
            .iter()
            .filter(|id| **id != src)
            .map(|id| {
                let hidden = if let Some(h) = self.pane_echo_off_public(*id, cx) {
                    h
                } else {
                    crate::window_hub::echo_off_for_pane_excluding(Some(self.window_id), *id, cx)
                };
                (*id, hidden)
            })
            .collect();
        let plan = broadcast::plan_delivery(source_hidden, &receivers);
        if !plan.leave.is_empty() {
            self.publish_local_prod_panes(cx);
            let ended = crate::window_hub::broadcast_leave(Some(self.window_id), &plan.leave, cx);
            self.toast(
                ToastLevel::Info,
                "A password was typed: panes that were not asking for one left the broadcast."
                    .into(),
                cx,
            );
            self.broadcast_ended(ended, cx);
        }
        let bc = self.effective_broadcast(cx);
        plan.deliver
            .into_iter()
            .filter(|id| bc.contains(*id))
            .collect()
    }

    /// The pane `src` sent what the user typed; under broadcast the other receivers get it too,
    /// each encoding it with its own terminal modes.
    fn typed_in(
        &mut self,
        src: PaneId,
        typed: &crate::view::Typed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bc = self.effective_broadcast(cx);
        let Some(scope) = bc.scope() else {
            return;
        };
        self.broadcast_reconcile(true, cx);
        // Only what the active pane's own keyboard sent is broadcast.
        if self.ws.active_pane_id() != Some(src) {
            return;
        }
        let targets = self.broadcast_targets(cx);
        if targets.len() < 2 {
            return;
        }
        let receivers = self.broadcast_receivers(src, typed.hidden(), &targets, cx);
        let fleet_submit = match typed {
            crate::view::Typed::Key {
                key,
                mods,
                pre_submit,
                ..
            } if crate::prod_shield::is_submit_key(key, mods.ctrl, mods.alt, mods.shift, false)
                && !receivers.is_empty() =>
            {
                let mut round_panes = Vec::with_capacity(1 + receivers.len());
                round_panes.push(src);
                round_panes.extend_from_slice(&receivers);
                let src_hidden =
                    should_redact_broadcast_submit(typed.hidden(), pre_submit.as_ref());
                let src_private = self.ws.pane(src).is_some_and(|p| p.private);
                let hint = if src_hidden || src_private {
                    String::new()
                } else {
                    pre_submit
                        .as_ref()
                        .and_then(|s| s.command_hint.clone())
                        .unwrap_or_default()
                };
                let snap = self.snapshot_fleet_panes(
                    Some((src, pre_submit.as_ref())),
                    &round_panes,
                    false,
                    src_hidden,
                    cx,
                );
                Some((hint, snap))
            }
            _ => None,
        };
        let mut remote = Vec::new();
        for id in receivers {
            if let Some(t) = self.ws.pane(id).and_then(|p| p.view.terminal(cx)) {
                t.update(cx, |v, cx| v.receive_typed(typed, cx));
            } else {
                remote.push(id);
            }
        }
        if !remote.is_empty() {
            crate::window_hub::deliver_typed_to_panes(Some(self.window_id), &remote, typed, cx);
        }
        if let Some((hint, snap)) = fleet_submit {
            self.commit_fleet_round(src, scope, &hint, snap, window, cx);
        }
    }

    /// The pane `src` asked to paste `text`. Without broadcast it goes to `src`; under broadcast
    /// to every receiver (each applies its own bracketed-paste mode), after one question when it
    /// has a line break and several panes get it, and before a paste of two or more lines into one
    /// pane unless the setting is off (`paste_confirm::plan`). A secret goes only where the receiver's own gate
    /// says hidden, as typed input does. When `broadcast` is false (e.g. a spatially targeted OS
    /// file drop onto a single pane), broadcast siblings are never included.
    fn paste_in(
        &mut self,
        src: PaneId,
        text: String,
        hidden: bool,
        broadcast: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let receivers = if broadcast {
            self.broadcast_reconcile(true, cx);
            let targets = if self.ws.active_pane_id() == Some(src) {
                self.broadcast_targets(cx)
            } else {
                Vec::new()
            };
            if targets.len() >= 2 && targets.contains(&src) {
                // Who leaves the broadcast goes by echo off only; the prompt text is a hint for the
                // question below, not a reason to drop panes.
                let echo_off = self
                    .ws
                    .pane(src)
                    .and_then(|p| p.view.terminal(cx))
                    .is_some_and(|t| t.read(cx).input_echo_off());
                self.broadcast_receivers(src, echo_off, &targets, cx)
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let go = paste_targets_for(src, broadcast, receivers);
        // Prod Shield pre-paste firewall: when pasting text with a line break into any Production
        // pane (and input is NOT hidden — never inspect password pastes), gate destructive commands
        // through a dangerous ConfirmDialog with DANGER_GRACE even if ui.paste_confirm is off.
        if !hidden
            && nekoterm_store::quick_commands::has_line_break(&text)
            && crate::prod_shield::firewall_enabled(&self.settings)
            && self.any_pane_is_prod(&go, cx)
        {
            let custom = crate::prod_shield::custom_rules(&self.settings);
            if let Some(hit) = crate::prod_shield::inspect_multiline(&text, &custom) {
                let was_hidden: Vec<PaneId> = go
                    .iter()
                    .copied()
                    .filter(|id| self.pane_input_hidden(*id, cx))
                    .collect();
                let answer: std::rc::Rc<str> = text.into();
                let this = cx.entity();
                let mut details = vec![binding_trust::DetailLine {
                    label: "Prod Shield rule".into(),
                    text: crate::ui::display::display_text(&hit.detail, 200),
                    danger: true,
                }];
                details.extend(crate::quick_review::detail_rows(&answer, false));
                let spec = app::ConfirmSpec {
                    title: if go.len() > 1 {
                        format!(
                            "PROD SHIELD: Paste destructive command into {} panes?",
                            go.len()
                        )
                    } else {
                        "PROD SHIELD: Paste destructive command into Production?".into()
                    },
                    message: format!(
                        "This multi-line paste targets a Production pane and matched a destructive command rule ({}). Line breaks run commands immediately in most shells.",
                        crate::ui::display::display_text(&hit.detail, 160)
                    ),
                    confirm_label: "Paste anyway".into(),
                    danger: true,
                    starts_on_confirm: false,
                    unattended: false,
                    quiet_period: false,
                    alt: None,
                    details,
                    require_phrase: None,
                    then: std::rc::Rc::new(move |window, cx| {
                        let answer = answer.clone();
                        let go = go.clone();
                        let was_hidden = was_hidden.clone();
                        this.update(cx, |r, cx| {
                            r.finish_paste(&answer, &go, &was_hidden, window, cx);
                        });
                    }),
                };
                self.open_dialog(DialogKind::Confirm(spec), window, cx);
                return;
            }
        }
        let setting_on = crate::paste_confirm::enabled(&self.settings);
        let crate::paste_confirm::Plan::Ask { preview } =
            crate::paste_confirm::plan(&text, hidden, setting_on, go.len())
        else {
            self.paste_into(&go, &text, window, cx);
            return;
        };
        let (lines, bytes, panes) = (crate::paste_confirm::lines(&text), text.len(), go.len());
        // Which panes were already asking for a password when the question was shown: only a pane
        // that starts asking afterwards is skipped on the answer.
        let was_hidden: Vec<PaneId> = go
            .iter()
            .copied()
            .filter(|id| self.pane_input_hidden(*id, cx))
            .collect();
        // The text is shared with the dialog, never copied.
        let text: std::rc::Rc<str> = text.into();
        let this = cx.entity();
        let answer = text.clone();
        let spec = crate::paste_dialog::PasteSpec {
            title: crate::paste_confirm::title(lines, panes),
            question: crate::paste_confirm::question(lines, bytes, panes),
            preview_text: preview.then(|| text.clone()),
            password: !preview,
            offer_dont_ask: panes == 1 && preview,
            then: std::rc::Rc::new(move |dont_ask, window, cx| {
                this.update(cx, |r, cx| {
                    if dont_ask {
                        r.turn_off_paste_question(cx);
                    }
                    r.finish_paste(&answer, &go, &was_hidden, window, cx)
                })
            }),
        };
        self.open_dialog(DialogKind::Paste(spec), window, cx);
    }

    /// Is the pane's input hidden now (a password prompt), locally or in another window?
    fn pane_input_hidden(&self, id: PaneId, cx: &Context<Self>) -> bool {
        if let Some(h) = self.pane_input_hidden_public(id, cx) {
            h
        } else {
            crate::window_hub::pane_input_hidden_any_excluding(Some(self.window_id), id, cx)
        }
    }

    /// "Don't ask again" was ticked: write the setting, and only when that worked apply it here;
    /// when the write fails say so (the question will come back).
    fn turn_off_paste_question(&mut self, cx: &mut Context<Self>) {
        app::with_store(
            cx,
            move |s| {
                s.store()
                    .update_settings(|st| crate::paste_confirm::set_enabled(st, false))
                    .map_err(|e| app::describe_store_error(&e))
            },
            |r, done, cx| match done {
                Some(Ok(_)) => {
                    crate::paste_confirm::set_enabled(
                        std::sync::Arc::make_mut(&mut r.settings),
                        false,
                    );
                    crate::window_hub::update_settings_optimistic(r.settings.clone(), cx);
                }
                Some(Err(why)) => r.toast(
                    ToastLevel::Warning,
                    format!("Could not save \"Don't ask again\": {why} You will be asked again."),
                    cx,
                ),
                None => r.toast(
                    ToastLevel::Warning,
                    "Could not save \"Don't ask again\": the settings are not available.".into(),
                    cx,
                ),
            },
        );
    }

    /// The question was answered "Paste". Things may have changed while it was open: under
    /// broadcast the paste goes only to panes that were promised it AND still receive now, a pane
    /// that started asking for a password meanwhile is skipped, and a pane that closed or ended
    /// gets nothing. Each case says so.
    fn finish_paste(
        &mut self,
        text: &str,
        planned: &[PaneId],
        was_hidden: &[PaneId],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.broadcast_reconcile(true, cx);
        let mut go: Vec<PaneId> = planned.to_vec();
        if planned.len() > 1 {
            let now = self.broadcast_targets(cx);
            go.retain(|p| now.contains(p));
            if go.is_empty() {
                self.toast(
                    ToastLevel::Info,
                    "Broadcast changed while the question was open: nothing was pasted.".into(),
                    cx,
                );
                return;
            }
            if go.len() < planned.len() {
                self.toast(
                    ToastLevel::Info,
                    format!(
                        "Pasted into {} of {} panes: the others stopped receiving meanwhile.",
                        go.len(),
                        planned.len()
                    ),
                    cx,
                );
            }
        }
        let now_hidden: Vec<PaneId> = go
            .iter()
            .copied()
            .filter(|id| self.pane_input_hidden(*id, cx))
            .collect();
        let (go, skipped) = crate::paste_confirm::recheck(&go, was_hidden, &now_hidden);
        if !skipped.is_empty() {
            let many = skipped.len() > 1;
            self.toast(
                ToastLevel::Warning,
                format!(
                    "{} started asking for a password while the question was open: nothing was pasted into {}.",
                    if many { "Some panes" } else { "A pane" },
                    if many { "them" } else { "it" },
                ),
                cx,
            );
        }
        if go.is_empty() {
            return;
        }
        let done = self.paste_into(&go, text, window, cx);
        if done == 0 {
            self.toast(
                ToastLevel::Info,
                "The pane closed: nothing was pasted.".into(),
                cx,
            );
        } else if done < go.len() {
            self.toast(
                ToastLevel::Info,
                format!(
                    "Pasted into {done} of {} panes: the others closed.",
                    go.len()
                ),
                cx,
            );
        }
    }

    /// Paste into each pane that can take it (across windows if needed); how many did.
    fn paste_into(
        &mut self,
        panes: &[PaneId],
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let fleet_submit = if panes.len() >= 2
            && text.contains(['\r', '\n'])
            && let Some(scope) = self.effective_broadcast(cx).scope()
        {
            let src = self
                .ws
                .active_pane_id()
                .filter(|id| panes.contains(id))
                .unwrap_or(panes[0]);
            let any_hidden = panes.iter().any(|id| self.pane_input_hidden(*id, cx));
            let src_private = self.ws.pane(src).is_some_and(|p| p.private);
            let snap = self.snapshot_fleet_panes(None, panes, true, any_hidden, cx);
            let hint = if any_hidden || src_private { "" } else { text };
            Some((src, scope, hint.to_string(), snap))
        } else {
            None
        };
        let mut done = 0;
        let mut remote = Vec::new();
        for id in panes {
            if let Some(t) = self.ws.pane(*id).and_then(|p| p.view.terminal(cx)) {
                if t.update(cx, |v, cx| v.paste_text(text, cx)) {
                    done += 1;
                }
            } else {
                remote.push(*id);
            }
        }
        if !remote.is_empty() {
            done += crate::window_hub::paste_into_panes(Some(self.window_id), &remote, text, cx);
        }
        if done >= 2
            && let Some((src, scope, hint, snap)) = fleet_submit
        {
            self.commit_fleet_round(src, scope, &hint, snap, window, cx);
        }
        done
    }

    fn toggle_broadcast(
        &mut self,
        scope: broadcast::Scope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cur = crate::window_hub::global_broadcast(cx);
        let origin = crate::window_hub::broadcast_origin(cx);
        let is_stopping = cur.scope() == Some(scope)
            && (scope == broadcast::Scope::All || origin == Some(self.window_id));
        if is_stopping {
            self.finish_toggle_broadcast(scope, &[], false, window, cx);
            return;
        }
        let candidates = self.broadcast_candidates(scope, cx);
        if candidates.len() >= 2 {
            let guard = crate::prod_shield::broadcast_guard(&self.settings);
            if guard != crate::prod_shield::BroadcastGuardMode::Off {
                let envs = self.pane_envs_for(&candidates, cx);
                let pairs: Vec<(PaneId, bool)> = candidates
                    .iter()
                    .map(|p| (*p, envs.get(p).is_some_and(|e| e.is_production)))
                    .collect();
                if let crate::prod_shield::BroadcastMix::Mixed {
                    prod_panes,
                    other_panes,
                } = crate::prod_shield::classify_broadcast_mix(&pairs)
                {
                    match guard {
                        crate::prod_shield::BroadcastGuardMode::Off => {}
                        crate::prod_shield::BroadcastGuardMode::Block => {
                            self.toast(
                                ToastLevel::Warning,
                                format!(
                                    "Broadcast blocked: cannot mix {} Production and {} non-Production pane(s) (Prod Shield).",
                                    prod_panes.len(),
                                    other_panes.len()
                                ),
                                cx,
                            );
                            return;
                        }
                        crate::prod_shield::BroadcastGuardMode::Confirm => {
                            let this = cx.entity();
                            let this_alt = cx.entity();
                            let shown_prod = prod_panes.clone();
                            let spec = app::ConfirmSpec {
                                title: "Mix Production and non-Production panes?".into(),
                                message: format!(
                                    "This broadcast targets {} Production pane{} and {} non-Production pane{} at the same time. Every keystroke will be sent to all of them.",
                                    prod_panes.len(),
                                    if prod_panes.len() == 1 { "" } else { "s" },
                                    other_panes.len(),
                                    if other_panes.len() == 1 { "" } else { "s" },
                                ),
                                confirm_label: "Broadcast anyway".into(),
                                danger: true,
                                starts_on_confirm: false,
                                unattended: false,
                                quiet_period: false,
                                alt: Some(app::ConfirmAlt {
                                    label: "Exclude PROD panes".into(),
                                    then: Rc::new(move |window, cx| {
                                        this_alt.update(cx, |r, cx| {
                                            // Recompute live Production panes so panes promoted to
                                            // Production while the dialog was open are also excluded.
                                            let live_candidates = r.broadcast_candidates(scope, cx);
                                            let live_envs = r.pane_envs_for(&live_candidates, cx);
                                            let live_prod: Vec<PaneId> = live_candidates
                                                .iter()
                                                .copied()
                                                .filter(|p| {
                                                    live_envs
                                                        .get(p)
                                                        .is_some_and(|e| e.is_production)
                                                })
                                                .collect();
                                            r.finish_toggle_broadcast(
                                                scope, &live_prod, false, window, cx,
                                            );
                                            r.check_broadcast_prod_mix(cx);
                                        });
                                    }),
                                }),
                                details: Vec::new(),
                                require_phrase: None,
                                then: Rc::new(move |window, cx| {
                                    let shown_prod = shown_prod.clone();
                                    this.update(cx, |r, cx| {
                                        if crate::prod_shield::broadcast_guard(&r.settings)
                                            == crate::prod_shield::BroadcastGuardMode::Block
                                        {
                                            r.toast(
                                                ToastLevel::Warning,
                                                "Broadcast blocked: Prod Shield broadcast guard is set to Block.".into(),
                                                cx,
                                            );
                                            return;
                                        }
                                        let live_candidates = r.broadcast_candidates(scope, cx);
                                        let live_envs = r.pane_envs_for(&live_candidates, cx);
                                        let live_prod: Vec<PaneId> = live_candidates
                                            .iter()
                                            .copied()
                                            .filter(|p| {
                                                live_envs
                                                    .get(p)
                                                    .is_some_and(|e| e.is_production)
                                            })
                                            .collect();
                                        if crate::prod_shield::prod_set_expanded(
                                            &shown_prod,
                                            &live_prod,
                                        ) {
                                            r.toast(
                                                ToastLevel::Warning,
                                                "Production panes changed while the question was open: broadcast was not started. Try again to review the new targets.".into(),
                                                cx,
                                            );
                                            return;
                                        }
                                        r.finish_toggle_broadcast(scope, &[], true, window, cx);
                                    });
                                }),
                            };
                            self.open_dialog(DialogKind::Confirm(spec), window, cx);
                            return;
                        }
                    }
                }
            }
        }
        self.finish_toggle_broadcast(scope, &[], false, window, cx);
    }

    fn broadcast_candidates(&self, scope: broadcast::Scope, cx: &gpui::App) -> Vec<PaneId> {
        let (_tab, shown) = self.shown_tab_panes();
        let local_all = self.all_panes();
        let local_eligible = self.eligible_panes(cx);
        let (scope_panes, eligible) = if scope == broadcast::Scope::All {
            (
                crate::window_hub::all_panes_across_windows_with_local(
                    Some((self.window_id, &local_all)),
                    cx,
                ),
                crate::window_hub::eligible_panes_across_windows_with_local(
                    Some((self.window_id, &local_eligible)),
                    cx,
                ),
            )
        } else {
            (shown, local_eligible)
        };
        scope_panes
            .into_iter()
            .filter(|p| eligible.contains(p))
            .collect()
    }

    fn finish_toggle_broadcast(
        &mut self,
        scope: broadcast::Scope,
        exclude: &[PaneId],
        mixed_prod_approved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (tab, shown) = self.shown_tab_panes();
        let all = self.all_panes();
        let local_eligible = self.eligible_panes(cx);
        self.publish_local_prod_panes(cx);
        let (res, ended) = crate::window_hub::toggle_broadcast_with_exclusions(
            self.window_id,
            scope,
            tab,
            &shown,
            &all,
            &local_eligible,
            exclude,
            mixed_prod_approved,
            cx,
        );
        if res == broadcast::Toggled::NeedsTwoPanes {
            let why = if !exclude.is_empty() {
                "Fewer than two non-Production panes remain; broadcast was not started."
            } else if scope == broadcast::Scope::Tab {
                "Broadcast needs a tab with at least two panes that are at their terminal."
            } else if crate::window_hub::window_count(cx) > 1 {
                "Broadcast needs at least two panes at their terminal across open windows."
            } else {
                "Broadcast needs at least two panes at their terminal in the window."
            };
            self.toast(ToastLevel::Info, why.into(), cx);
        }
        if let Some(e) = ended {
            self.toast(ToastLevel::Info, e.message().into(), cx);
        }
        self.derive_broadcast_flags(cx);
        self.apply_sizes(window, cx);
        cx.notify();
    }

    fn local_pane_envs(&self, cx: &gpui::App) -> HashMap<PaneId, crate::prod_shield::PaneEnv> {
        self.ws
            .panes()
            .map(|(id, ps)| (id, self.pane_state_env_label(id, ps, cx)))
            .collect()
    }

    fn pane_envs_for(
        &self,
        panes: &[PaneId],
        cx: &gpui::App,
    ) -> HashMap<PaneId, crate::prod_shield::PaneEnv> {
        let local = self.local_pane_envs(cx);
        crate::window_hub::pane_env_for_panes_with_local(Some((self.window_id, &local)), panes, cx)
    }

    pub(super) fn any_pane_is_prod(&self, panes: &[PaneId], cx: &gpui::App) -> bool {
        if panes.is_empty() {
            return false;
        }
        let envs = self.pane_envs_for(panes, cx);
        panes
            .iter()
            .any(|p| envs.get(p).is_some_and(|e| e.is_production))
    }

    fn publish_local_prod_panes(&self, cx: &mut Context<Self>) {
        let prod: std::collections::HashSet<PaneId> = self
            .ws
            .panes()
            .filter_map(|(id, ps)| {
                self.pane_state_env_label(id, ps, cx)
                    .is_production
                    .then_some(id)
            })
            .collect();
        crate::window_hub::set_window_prod_panes(self.window_id, prod, cx);
    }

    /// Derive `prod_firewall` on every terminal pane in this window: enabled when the setting is
    /// on AND either the pane itself is Production OR it participates in an active broadcast that
    /// has at least one Production member (across all windows for `Scope::All`).
    fn sync_prod_firewalls(&mut self, cx: &mut Context<Self>) {
        self.sync_prod_firewalls_excluding(None, cx);
    }

    fn sync_prod_firewalls_excluding(
        &mut self,
        busy_window: Option<gpui::WindowId>,
        cx: &mut Context<Self>,
    ) {
        let fw_on = crate::prod_shield::firewall_enabled(&self.settings);
        let custom = Arc::new(crate::prod_shield::custom_rules(&self.settings));
        let local = self.local_pane_envs(cx);
        let prod_ids: std::collections::HashSet<PaneId> = local
            .iter()
            .filter_map(|(&id, env)| env.is_production.then_some(id))
            .collect();
        crate::window_hub::set_window_prod_panes(self.window_id, prod_ids, cx);
        let bc = self.effective_broadcast(cx);
        let broadcast_has_prod = fw_on
            && bc.is_on()
            && crate::window_hub::any_pane_is_prod_excluding(
                Some((self.window_id, &local)),
                busy_window,
                bc.members(),
                cx,
            );
        let updates: Vec<(PaneId, bool)> = self
            .ws
            .panes()
            .map(|(id, ps)| {
                let is_prod = local
                    .get(&id)
                    .map(|e| e.is_production)
                    .unwrap_or_else(|| self.pane_state_env_label(id, ps, cx).is_production);
                let arm = fw_on && (is_prod || (broadcast_has_prod && bc.contains(id)));
                (id, arm)
            })
            .collect();
        for (id, arm) in updates {
            if let Some(ps) = self.ws.pane(id) {
                ps.view.set_prod_firewall(arm, custom.clone(), cx);
            }
        }
    }

    /// Sync SFTP Prod-Lock onto every standalone and docked `FilesView` in this window.
    /// For docked views, Production status is the union of `Dock::state` and every open SSH pane
    /// sharing `Dock::host` (fail-safe).
    pub(super) fn sync_files_prod_locks(&mut self, cx: &mut Context<Self>) {
        let lock_on = crate::prod_shield::sftp_lock_enabled(&self.settings);
        let mut host_is_prod: HashMap<files_toggle::HostKey, bool> = HashMap::new();
        let mut standalone: Vec<(Entity<crate::files::FilesView>, bool)> = Vec::new();
        for (id, ps) in self.ws.panes() {
            let is_prod = self.pane_state_env_label(id, ps, cx).is_production;
            if let Pane::Ssh(v) = &ps.view {
                let host = v.read(cx).host_key();
                if is_prod {
                    host_is_prod.insert(host, true);
                }
                if let Some(f) = v.read(cx).files_view() {
                    standalone.push((f, lock_on && is_prod));
                }
            }
        }
        let mut docked: Vec<(Entity<crate::files::FilesView>, bool)> = Vec::new();
        for d in &self.docks {
            let dock_prod = self.pane_state_env_label(d.id, &d.state, cx).is_production
                || host_is_prod.get(&d.host).copied().unwrap_or(false);
            if let Some(f) = d.state.view.files(cx) {
                docked.push((f, lock_on && dock_prod));
            }
        }
        for (f, locked) in standalone.into_iter().chain(docked) {
            let info = locked.then(|| crate::files::ProdLockInfo {
                label: "Production".into(),
            });
            f.update(cx, |v, cx| v.set_prod_lock(info, cx));
        }
    }

    /// Fail-closed check when bookmark/profile labels or settings change while a broadcast is
    /// already running: if the active set is now a PROD + non-PROD mix and was NOT explicitly
    /// approved as mixed, stop broadcast immediately and explain why.
    fn check_broadcast_prod_mix(&mut self, cx: &mut Context<Self>) {
        let bc = self.effective_broadcast(cx);
        if !bc.is_on() {
            return;
        }
        if crate::prod_shield::broadcast_guard(&self.settings)
            == crate::prod_shield::BroadcastGuardMode::Off
        {
            return;
        }
        if crate::window_hub::broadcast_mixed_prod_approved(cx) {
            return;
        }
        let members = bc.members();
        let envs = self.pane_envs_for(members, cx);
        let pairs: Vec<(PaneId, bool)> = members
            .iter()
            .map(|p| (*p, envs.get(p).is_some_and(|e| e.is_production)))
            .collect();
        if matches!(
            crate::prod_shield::classify_broadcast_mix(&pairs),
            crate::prod_shield::BroadcastMix::Mixed { .. }
        ) && crate::window_hub::stop_broadcast(Some(self.window_id), cx)
        {
            self.derive_broadcast_flags(cx);
            self.toast(
                ToastLevel::Warning,
                "Broadcast stopped: a participating pane became Production while broadcasting (Prod Shield).".into(),
                cx,
            );
            cx.notify();
        }
    }

    /// Inspect the current prompt line of every specified Production pane living in this window.
    /// `TerminalView::current_input_line()` enforces `!observe && !input_hidden() && !ALT_SCREEN`.
    pub(crate) fn inspect_local_prod_receivers(
        &self,
        prod_receivers: &[PaneId],
        custom_rules: &[String],
        cx: &gpui::App,
    ) -> Option<(PaneId, String, crate::prod_shield::FirewallHit)> {
        for &p in prod_receivers {
            let Some(tv) = self.ws.pane(p).and_then(|ps| ps.view.terminal(cx)) else {
                continue;
            };
            if let Some(line) = tv.read(cx).current_input_line()
                && let Some(hit) = crate::prod_shield::inspect_command(&line, custom_rules)
            {
                return Some((p, line, hit));
            }
        }
        None
    }

    /// Inspect every participating Production broadcast receiver before delivering a submit key to
    /// any pane (so a non-Production active pane or one on the alternate screen cannot blindly
    /// execute a destructive command sitting on a Production receiver's prompt).
    fn on_broadcast_submit(
        &mut self,
        src: PaneId,
        submit: crate::view::SubmitKey,
        hidden: bool,
        session_token: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tv) = self.ws.pane(src).and_then(|p| p.view.terminal(cx)) else {
            return;
        };
        if tv.read(cx).session_token() != session_token {
            return;
        }
        let bc_on = self.effective_broadcast(cx).is_on();
        if bc_on && self.ws.active_pane_id() == Some(src) {
            self.broadcast_reconcile(true, cx);
            let targets = self.broadcast_targets(cx);
            if targets.len() >= 2 && crate::prod_shield::firewall_enabled(&self.settings) {
                let receivers = self.broadcast_receivers(src, hidden, &targets, cx);
                let envs = self.pane_envs_for(&receivers, cx);
                let prod_receivers: Vec<PaneId> = receivers
                    .iter()
                    .copied()
                    .filter(|p| envs.get(p).is_some_and(|e| e.is_production))
                    .collect();
                if !prod_receivers.is_empty() {
                    let custom = crate::prod_shield::custom_rules(&self.settings);
                    let hit = self
                        .inspect_local_prod_receivers(&prod_receivers, &custom, cx)
                        .or_else(|| {
                            crate::window_hub::inspect_other_window_prod_receivers(
                                self.window_id,
                                &prod_receivers,
                                &custom,
                                cx,
                            )
                        });
                    if let Some((_hit_pane, line, hit)) = hit {
                        self.on_firewall_blocked(src, line, hit, submit, session_token, window, cx);
                        return;
                    }
                }
            }
        }
        let pre_submit = tv.read(cx).pre_submit_snapshot(true);
        let sent = tv.update(cx, |v, cx| v.send_checked_broadcast_submit(&submit, cx));
        if sent && self.effective_broadcast(cx).is_on() {
            let typed = crate::view::Typed::Key {
                key: submit.key,
                key_char: submit.key_char,
                mods: submit.mods,
                hidden,
                pre_submit,
            };
            self.typed_in(src, &typed, window, cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn on_firewall_blocked(
        &mut self,
        pane: PaneId,
        line: String,
        hit: crate::prod_shield::FirewallHit,
        submit: crate::view::SubmitKey,
        session_token: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sanitized_cmd = crate::ui::display::display_text(&line, 300);
        let sanitized_rule = crate::ui::display::display_text(&hit.detail, 200);
        let bc = self.effective_broadcast(cx);
        let was_broadcasting = bc.is_on() && self.ws.active_pane_id() == Some(pane);
        let bc_targets = if was_broadcasting {
            self.broadcast_targets(cx)
        } else {
            Vec::new()
        };
        let expected_targets = bc_targets.clone();
        let message = if bc_targets.len() > 1 {
            format!(
                "Prod Shield blocked this command before Enter because broadcast typing targets {} panes including Production.",
                bc_targets.len()
            )
        } else {
            "Prod Shield blocked this command before Enter on a Production pane. Review it before running.".into()
        };
        let this = cx.entity();
        let spec = app::ConfirmSpec {
            title: "PROD SHIELD: Run destructive command?".into(),
            message,
            confirm_label: "Run anyway".into(),
            danger: true,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: vec![
                binding_trust::DetailLine {
                    label: "Matched rule".into(),
                    text: sanitized_rule,
                    danger: true,
                },
                binding_trust::DetailLine {
                    label: "Command".into(),
                    text: sanitized_cmd,
                    danger: false,
                },
            ],
            require_phrase: None,
            then: Rc::new(move |window, cx| {
                let submit = submit.clone();
                let expected_targets = expected_targets.clone();
                this.update(cx, |r, cx| {
                    // TOCTOU re-checks: pane still alive & active, session token unchanged, not
                    // in Observe mode, input not hidden, and broadcast has not started or gained
                    // new targets while the dialog was open.
                    if r.ws.active_pane_id() != Some(pane) {
                        r.toast(
                            ToastLevel::Info,
                            "Active pane changed while the question was open: command was not submitted.".into(),
                            cx,
                        );
                        return;
                    }
                    let Some(tv) = r.ws.pane(pane).and_then(|p| p.view.terminal(cx)) else {
                        return;
                    };
                    let (tok, obs, hidden) = {
                        let t = tv.read(cx);
                        (t.session_token(), t.is_observe(), t.input_hidden())
                    };
                    if tok != session_token || obs || hidden {
                        r.toast(
                            ToastLevel::Info,
                            "Pane state changed while the question was open: command was not submitted.".into(),
                            cx,
                        );
                        return;
                    }
                    let now_broadcasting = r.effective_broadcast(cx).is_on();
                    let current_targets = if now_broadcasting {
                        r.broadcast_targets(cx)
                    } else {
                        Vec::new()
                    };
                    if crate::prod_shield::broadcast_targets_expanded(
                        was_broadcasting,
                        &expected_targets,
                        now_broadcasting,
                        &current_targets,
                    ) {
                        r.toast(
                            ToastLevel::Warning,
                            "Broadcast targets changed while the question was open: command was not submitted.".into(),
                            cx,
                        );
                        return;
                    }
                    let pre_submit = tv.read(cx).pre_submit_snapshot(true);
                    let sent = tv.update(cx, |v, cx| v.send_approved_submit(&submit, cx));
                    if sent && now_broadcasting {
                        let typed = crate::view::Typed::Key {
                            key: submit.key.clone(),
                            key_char: submit.key_char.clone(),
                            mods: submit.mods,
                            hidden: false,
                            pre_submit,
                        };
                        r.typed_in(pane, &typed, window, cx);
                    }
                });
            }),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    fn toggle_observe_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pane) = self.ws.active_pane_id() else {
            return;
        };
        self.toggle_observe_pane(pane, window, cx);
    }

    pub(super) fn toggle_observe_pane(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ps) = self.ws.pane(pane) else {
            return;
        };
        if matches!(ps.view, Pane::RemoteDesktop(_) | Pane::Notice(_)) {
            return;
        }
        let next = !ps.view.is_observe(cx);
        ps.view.set_observe(next, cx);
        self.broadcast_reconcile(true, cx);
        self.apply_sizes(window, cx);
        cx.notify();
    }

    pub(super) fn toggle_pane_broadcast_opt_out(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ps) = self.ws.pane_mut(pane) else {
            return;
        };
        if !ps.view.supports_observe() {
            return;
        }
        let next = !ps.broadcast_opt_out;
        ps.broadcast_opt_out = next;
        if next {
            self.broadcast_reconcile(true, cx);
        }
        self.apply_sizes(window, cx);
        cx.notify();
    }

    fn open_pane_header_menu(
        &mut self,
        pane: PaneId,
        at: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::menu::{ContextMenu, MenuEvent, MenuItem};
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let Some(ps) = self.ws.pane(pane) else {
            return;
        };
        if !ps.view.supports_observe() {
            return;
        }
        let observe = ps.view.is_observe(cx);
        let opt_out = ps.broadcast_opt_out;
        let obs_label = if observe {
            "Turn off observe mode (read-only)"
        } else {
            "Observe mode (read-only)"
        };
        let mut obs_item = MenuItem::new("pane_toggle_observe", obs_label);
        if let Some(k) = self.keymap.label(&Action::ToggleObserveMode) {
            obs_item = obs_item.shortcut(k);
        }
        let bcast_label = if opt_out {
            "Include in broadcast"
        } else {
            "Exclude from broadcast"
        };
        let items = vec![
            obs_item,
            MenuItem::new("pane_toggle_broadcast_opt_out", bcast_label),
        ];
        let menu = cx.new(|cx| ContextMenu::new(items, at, self.palette, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            let open_pane = match this.active_menu.take() {
                Some(ActiveMenu::PaneHeader { pane, .. }) => Some(pane),
                other => {
                    this.active_menu = other;
                    None
                }
            };
            let back = match ev {
                MenuEvent::Chosen(_) => true,
                MenuEvent::Dismissed => {
                    crate::ui::focus::restore_after_dismiss(window.focused(cx), m.focus_handle(cx))
                }
            };
            if back {
                this.intent = Some(Intent::ActivePane);
            }
            this.sync_focus(window, cx);
            if let (MenuEvent::Chosen(id), Some(p)) = (ev, open_pane) {
                match id.as_str() {
                    "pane_toggle_observe" => this.toggle_observe_pane(p, window, cx),
                    "pane_toggle_broadcast_opt_out" => {
                        this.toggle_pane_broadcast_opt_out(p, window, cx)
                    }
                    _ => {}
                }
            }
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::PaneHeader {
            pane,
            menu,
            _sub: sub,
        });
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn check_pane_header_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(ActiveMenu::PaneHeader { pane, .. }) = &self.active_menu else {
            return;
        };
        let stale = !window.is_window_active()
            || self.palette_view.is_some()
            || !self.modals.is_empty()
            || self.ws.tab_index_of(*pane) != Some(self.ws.active);
        if stale {
            self.active_menu = None;
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| {
                    r.intent = Some(Intent::ActivePane);
                    r.sync_focus(window, cx);
                    cx.notify();
                })
            });
        }
    }

    fn stop_broadcast(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if crate::window_hub::stop_broadcast(Some(self.window_id), cx) {
            self.derive_broadcast_flags(cx);
            self.apply_sizes(window, cx);
            cx.notify();
        }
    }

    fn toggle_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Zooming would hide a pane that is waiting for an answer: refuse, and say why.
        if let Some(active) = self.ws.active_pane_id()
            && self
                .ws
                .tabs
                .get(self.ws.active)
                .is_some_and(|t| t.zoomed.is_none())
            && panes::zooming_would_hide_prompt(active, &self.prompt_panes(self.ws.active, cx))
        {
            self.toast(
                ToastLevel::Info,
                "Another pane is waiting for an answer. Answer it first, then zoom.".into(),
                cx,
            );
            return;
        }
        match self.ws.toggle_zoom(self.ws.active) {
            Some(_) => {
                self.sync_pane_visibility(cx);
                self.apply_sizes(window, cx);
                cx.notify();
            }
            None => self.toast(
                ToastLevel::Info,
                "This tab has one pane: there is nothing to zoom out of.".into(),
                cx,
            ),
        }
    }

    fn detach_active_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((pane, ps)) = self.ws.active_pane() else {
            return;
        };
        let title = ps.title.clone();
        let tab_id = panes::alloc_tab_id();
        if self.ws.detach_pane(pane, tab_id, title).is_none() {
            self.toast(
                ToastLevel::Info,
                "This tab has one pane: there is nothing to detach.".into(),
                cx,
            );
            return;
        }
        self.cancel_pane_drag(window, cx);
        self.intent = Some(Intent::ActivePane);
        self.sync_pane_visibility(cx);
        self.broadcast_reconcile(true, cx);
        self.apply_sizes(window, cx);
        self.apply_to_panes(window, cx);
        self.refresh_titles(window, cx);
        self.sync_focus(window, cx);
        self.schedule_session_save(cx);
        cx.notify();
    }

    /// The pointer moved the divider between panes `before` and `after` of tab `tab_id`. A divider
    /// that no longer exists (the tree changed during the drag), a tab that is not shown and a
    /// zoomed tab ignore it.
    fn drag_divider(
        &mut self,
        tab_id: u64,
        before: PaneId,
        after: PaneId,
        pos: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let area = self.tile_area(window);
        let Some(ti) = self.ws.tab_index_by_id(tab_id) else {
            return;
        };
        if ti != self.ws.active || self.ws.tabs[ti].zoomed.is_some() {
            return;
        }
        // The divider between these two panes as the tree is now; none: they are gone or apart.
        let Some(d) = self.ws.tabs[ti]
            .layout
            .as_ref()
            .and_then(|l| l.find_divider(area, before, after))
        else {
            return;
        };
        if self.ws.tabs[ti]
            .layout
            .as_mut()
            .is_some_and(|l| l.drag_divider(area, &d.path, d.index, pos))
        {
            self.apply_sizes(window, cx);
            self.schedule_session_save(cx);
            cx.notify();
        }
    }

    /// Float or dock `pane`, keeping focus, visibility, and terminal sizes in step.
    pub(super) fn toggle_float_pane(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let area = self.tile_box(window);
        if self.ws.toggle_float_pane_in(pane, area).is_some() {
            self.cancel_pane_drag(window, cx);
            self.intent = Some(Intent::ActivePane);
            self.sync_pane_visibility(cx);
            self.broadcast_reconcile(true, cx);
            self.apply_sizes(window, cx);
            self.refresh_titles(window, cx);
            self.schedule_session_save(cx);
            cx.notify();
        }
    }

    fn toggle_float_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.ws.active_pane_id() {
            self.toggle_float_pane(id, window, cx);
        }
    }

    /// Arrange every pane of `tab` according to `mode`.
    pub(super) fn arrange_tab(
        &mut self,
        tab: usize,
        mode: crate::ui::arrange::ArrangeMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let area = self.tile_box(window);
        if self.ws.arrange_tab(tab, mode, area) {
            self.cancel_pane_drag(window, cx);
            self.intent = Some(Intent::ActivePane);
            self.sync_pane_visibility(cx);
            self.broadcast_reconcile(true, cx);
            self.apply_sizes(window, cx);
            self.refresh_titles(window, cx);
            cx.notify();
        }
    }

    /// Snap `pane` (floating it automatically if tiled) to an in-window [`SnapZone`].
    pub(super) fn snap_pane(
        &mut self,
        pane: PaneId,
        zone: SnapZone,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let area = self.tile_box(window);
        if self.ws.snap_floating(pane, zone, area) {
            self.intent = Some(Intent::ActivePane);
            self.sync_pane_visibility(cx);
            self.apply_sizes(window, cx);
            self.refresh_titles(window, cx);
            cx.notify();
        }
    }

    fn snap_active(&mut self, zone: SnapZone, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.ws.active_pane_id() {
            self.snap_pane(id, zone, window, cx);
        }
    }

    fn open_snap_menu(
        &mut self,
        pane: PaneId,
        at: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::ui::menu::{ContextMenu, MenuEvent, MenuItem};
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let items: Vec<MenuItem> = SnapZone::ALL
            .iter()
            .enumerate()
            .map(|(i, z)| {
                let id = format!("snap_{i}");
                let mut item = MenuItem::new(id, z.label());
                if i == 4 || i == 8 || i == 11 {
                    item = item.separator();
                }
                item
            })
            .collect();
        let menu = cx.new(|cx| ContextMenu::new(items, at, self.palette, cx));
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            let open_pane = match this.active_menu.take() {
                Some(ActiveMenu::Snap { pane, .. }) => Some(pane),
                other => {
                    this.active_menu = other;
                    None
                }
            };
            let back = match ev {
                MenuEvent::Chosen(_) => true,
                MenuEvent::Dismissed => {
                    crate::ui::focus::restore_after_dismiss(window.focused(cx), m.focus_handle(cx))
                }
            };
            if back {
                this.intent = Some(Intent::ActivePane);
            }
            this.sync_focus(window, cx);
            if let (MenuEvent::Chosen(id), Some(p)) = (ev, open_pane)
                && let Some(idx) = id
                    .strip_prefix("snap_")
                    .and_then(|s| s.parse::<usize>().ok())
                && let Some(zone) = SnapZone::ALL.get(idx).copied()
            {
                this.snap_pane(p, zone, window, cx);
            }
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu::Snap {
            pane,
            menu,
            _sub: sub,
        });
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn check_snap_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(ActiveMenu::Snap { pane, .. }) = &self.active_menu else {
            return;
        };
        let stale = !window.is_window_active()
            || self.palette_view.is_some()
            || !self.modals.is_empty()
            || self.ws.tab_index_of(*pane) != Some(self.ws.active);
        if stale {
            self.active_menu = None;
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| {
                    r.intent = Some(Intent::ActivePane);
                    r.sync_focus(window, cx);
                    cx.notify();
                })
            });
        }
    }

    fn cancel_pane_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owns_drag = self.owns_active_drag(window, cx);
        self.float_drag = None;
        self.snap_preview = None;
        self.pane_drag_hover = None;
        self.active_pane_drag = None;
        if owns_drag && self.active_tab_drag.is_none() {
            cx.stop_active_drag(window);
            clear_drag_owner_if_owned(self.window_id, cx);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn update_float_drag(
        &mut self,
        x: f32,
        y: f32,
        local_x: f32,
        local_y: f32,
        thirds: bool,
        over_content: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if over_content && self.pane_drag_hover.take().is_some() {
            cx.notify();
        }
        let Some(s) = self.float_drag else {
            return;
        };
        if self.ws.tab_index_of(s.pane_id) != Some(self.ws.active) {
            self.cancel_pane_drag(window, cx);
            cx.notify();
            return;
        }
        let area = self.tile_box(window);
        let dx = (x - s.start_x) / area.w.max(1.0);
        let dy = (y - s.start_y) / area.h.max(1.0);
        let (min_w, min_h) = crate::ui::floating::min_float_size(area);
        match s.kind {
            FloatDragKind::Move => {
                let rect = crate::ui::floating::move_rect(s.start_rect, dx, dy, min_w, min_h);
                if !self.ws.move_floating(s.pane_id, rect, area) {
                    self.float_drag = None;
                    self.snap_preview = None;
                    cx.notify();
                    return;
                }
                let next_snap =
                    crate::ui::floating::snap_zone_at_pointer(area, local_x, local_y, thirds)
                        .map(|z| (s.pane_id, z));
                if self.snap_preview != next_snap {
                    self.snap_preview = next_snap;
                }
                cx.notify();
            }
            FloatDragKind::Resize(edge) => {
                let rect =
                    crate::ui::floating::resize_rect(s.start_rect, edge, dx, dy, min_w, min_h);
                if !self.ws.resize_floating(s.pane_id, rect, area) {
                    self.float_drag = None;
                    self.snap_preview = None;
                    cx.notify();
                    return;
                }
                self.apply_sizes(window, cx);
                cx.notify();
            }
        }
    }

    fn finish_float_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.float_drag.take();
        let snap = self.snap_preview.take();
        if let (Some(s), Some((pane, zone))) = (session, snap)
            && s.pane_id == pane
        {
            self.snap_pane(pane, zone, window, cx);
            return;
        }
        if let Some(s) = session
            && matches!(s.kind, FloatDragKind::Resize(_))
        {
            self.apply_sizes(window, cx);
        }
        cx.notify();
    }

    fn cancel_float_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.snap_preview = None;
        if let Some(s) = self.float_drag.take() {
            let area = self.tile_box(window);
            match s.kind {
                FloatDragKind::Move => {
                    self.ws.move_floating(s.pane_id, s.start_rect, area);
                }
                FloatDragKind::Resize(_) => {
                    self.ws.resize_floating(s.pane_id, s.start_rect, area);
                    self.apply_sizes(window, cx);
                }
            }
        }
        cx.notify();
    }

    /// A press on a pane of the shown tab: it becomes the tab's active pane and takes the
    /// keyboard (the terminal's own handler focuses its handle too). Refused under a dialog, the
    /// palette or a menu, like a click on a terminal.
    fn pane_clicked(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_state(window, cx).blocks_content()
            || self.ws.tab_index_of(id) != Some(self.ws.active)
        {
            return;
        }
        // A press (or a drop) on a pane puts the keyboard in the panes, whatever the pane does with it.
        self.set_key_home(Home::Panes);
        self.focus_pane(id, window, cx);
    }

    fn desired_sidebar_shown(&self, width: f32) -> bool {
        crate::left_panel::sidebar_shown(self.sidebar_pref, self.sidebar_forced, width)
            || self.quick_drawer_opened_sidebar
            || self.files_reveal_opened_sidebar
    }
    /// The user (or a shortcut that needs the panel) shows or hides the left panel. The user's
    /// choice is remembered; a narrow window hides the panel by itself (`left_panel::sidebar_shown`).
    fn set_sidebar_visible(&mut self, v: bool, window: &mut Window, cx: &mut Context<Self>) {
        crate::stats::trace(if v { "sidebar-show" } else { "sidebar-hide" });
        self.quick_drawer_opened_sidebar = false;
        self.files_reveal_opened_sidebar = false;
        let width = f32::from(window.viewport_size().width);
        if crate::left_panel::sidebar_shown(self.sidebar_pref, self.sidebar_forced, width) != v {
            let (pref, forced) =
                crate::left_panel::sidebar_toggled(self.sidebar_pref, self.sidebar_forced, width);
            if pref != self.sidebar_pref {
                self.save_extra(app::ui_keys::SIDEBAR_VISIBLE, serde_json::json!(pref), cx);
            }
            self.sidebar_pref = pref;
            self.sidebar_forced = forced;
        }
        self.apply_sidebar_shown(window, cx);
        self.sync_focus(window, cx);
    }

    /// Bring `sidebar_visible` in line with the user's choice and the window's width.
    fn apply_sidebar_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_left_focus = self.left_has_focus(window, cx);
        let width = f32::from(window.viewport_size().width);
        // A wide window ends an opening made while it was narrow.
        if width >= crate::left_panel::AUTO_COLLAPSE_WIDTH {
            self.sidebar_forced = false;
        }
        let shown = self.desired_sidebar_shown(width);
        if shown != self.sidebar_visible {
            self.sidebar_visible = shown;
            self.resize_all(window, cx);
        }
        if !shown && had_left_focus {
            self.intent = Some(Intent::ActivePane);
            self.sync_focus(window, cx);
        }
        // A collapsed panel draws nothing, so side_column() does not run: the Transfers view's
        // refresh stops here.
        self.sync_transfers_panel(cx);
        cx.notify();
    }

    /// Follow a drag of a side's inner edge: `x` is the pointer in window coordinates. The left
    /// side starts after the icon rail, the right one ends at the AI or widgets drawer; each
    /// leaves the terminal its least width beside the other side as drawn, and the other side
    /// keeps the width it is drawn at (`left_panel::drag_side`).
    fn set_side_width(
        &mut self,
        side: crate::left_panel::Side,
        x: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::left_panel::Side;
        // The user's own width: a width it had before being widened for two places side by side
        // is not given back over it.
        self.widened = self.widened.forget(side);
        let open = |s: Side, w: f32| {
            (self.sidebar_visible && self.panel.sides.get(s).is_some()).then_some(w)
        };
        // Between the toolbar when attached left and the drawer (and the toolbar when attached
        // right).
        let ins = self.rail_insets();
        let end = f32::from(window.viewport_size().width)
            - self.active_right_drawer_width(window)
            - ins.right;
        let (l, r) = crate::left_panel::drag_side(
            side,
            x,
            ins.left,
            end,
            open(Side::Left, self.sidebar_width),
            open(Side::Right, self.right_width),
        );
        let (l, r) = (
            l.unwrap_or(self.sidebar_width),
            r.unwrap_or(self.right_width),
        );
        if (l - self.sidebar_width).abs() > 0.5 || (r - self.right_width).abs() > 0.5 {
            self.sidebar_width = l;
            self.right_width = r;
            self.resize_all(window, cx);
            cx.notify();
        }
    }

    /// A side's grip moved by `dx` from where it is drawn (a keyboard nudge).
    fn nudge_side_width(
        &mut self,
        side: crate::left_panel::Side,
        dx: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::left_panel::Side;
        let (l, r) = self.drawn_side_widths(window);
        let ins = self.rail_insets();
        let x = match side {
            // The bottom dock has its own grip (`nudge_bottom_height`).
            Side::Left | Side::Bottom => ins.left + l + dx,
            Side::Right => {
                f32::from(window.viewport_size().width)
                    - self.active_right_drawer_width(window)
                    - ins.right
                    - (r - dx)
            }
        };
        self.set_side_width(side, x, window, cx);
        self.save_side_widths(cx);
    }

    /// Follow a drag of the bottom dock's grip: `y` is the pointer in window coordinates. The
    /// dock gets what is below the pointer (`left_panel::bottom_height_at`: at least its least
    /// height, leaving the terminal area its share above).
    fn set_bottom_height(&mut self, y: f32, window: &mut Window, cx: &mut Context<Self>) {
        let ins = self.rail_insets();
        let body = self.body_rect(window);
        let bottom = body.y + body.h - ins.bottom;
        let room = body.h - ins.top - ins.bottom - crate::ui::split::GRIP_WIDTH;
        // The grip's middle follows the pointer.
        let h = crate::left_panel::bottom_height_at(
            y + crate::ui::split::GRIP_WIDTH / 2.0,
            bottom,
            room,
        );
        if (h - self.bottom_height).abs() > 0.5 {
            self.bottom_height = h;
            self.resize_all(window, cx);
            cx.notify();
        }
    }

    /// The bottom dock's grip moved by `dy` from where it is drawn (a keyboard nudge).
    fn nudge_bottom_height(&mut self, dy: f32, window: &mut Window, cx: &mut Context<Self>) {
        let ins = self.rail_insets();
        let body = self.body_rect(window);
        let top = body.y + body.h - ins.bottom - self.bottom_taken(window);
        self.set_bottom_height(top + crate::ui::split::GRIP_WIDTH / 2.0 + dy, window, cx);
        self.save_bottom_height(cx);
    }

    /// Follow a drag of the Fleet Diff bottom drawer's top grip (`y` in window coordinates).
    fn set_fleet_diff_height(&mut self, y: f32, window: &mut Window, cx: &mut Context<Self>) {
        let ins = self.rail_insets();
        let body = self.body_rect(window);
        let bottom = body.y + body.h - ins.bottom - self.bottom_taken(window);
        let raw = bottom - (y + crate::ui::split::GRIP_WIDTH / 2.0);
        let h =
            crate::fleet_diff_panel::clamp_height(raw, f32::from(window.viewport_size().height));
        if (h - self.fleet_diff_height).abs() > 0.5 {
            self.fleet_diff_height = h;
            self.resize_all(window, cx);
            cx.notify();
        }
    }

    fn nudge_fleet_diff_height(&mut self, dy: f32, window: &mut Window, cx: &mut Context<Self>) {
        let h = crate::fleet_diff_panel::clamp_height(
            self.fleet_diff_height - dy,
            f32::from(window.viewport_size().height),
        );
        if (h - self.fleet_diff_height).abs() > 0.5 {
            self.fleet_diff_height = h;
            self.resize_all(window, cx);
            cx.notify();
        }
    }

    /// Save the bottom dock's height as the user set it (`ui.bottom_height`), on its own.
    fn save_bottom_height(&mut self, cx: &mut Context<Self>) {
        let h = self.bottom_height.max(crate::left_panel::BOTTOM_MIN_H);
        self.bottom_pending_writes = self.bottom_pending_writes.saturating_add(1);
        app::with_store(
            cx,
            move |s| {
                let _ = s.store().update_settings(|st| {
                    st.extra.insert(
                        crate::left_panel::keys::BOTTOM_HEIGHT.to_string(),
                        serde_json::json!(h),
                    );
                });
            },
            |root: &mut Root, _, cx| {
                root.bottom_pending_writes = root.bottom_pending_writes.saturating_sub(1);
                root.bottom_written_gen = Some(crate::window_hub::current_read_gen(cx));
            },
        );
    }

    /// Save both sides' widths (a drag of one can set the other to the width it is drawn at).
    fn save_side_widths(&mut self, cx: &mut Context<Self>) {
        self.save_side_widths_of([true, true], cx);
    }

    /// Save the widths of the sides `which` says (left, right), in one write.
    fn save_side_widths_of(&mut self, which: [bool; 2], cx: &mut Context<Self>) {
        // Never below the least width the settings accept (a tiny window can draw less).
        let min = crate::left_panel::MIN_SIDE_WIDTH;
        let values = [
            (app::ui_keys::SIDEBAR_WIDTH, self.sidebar_width.max(min)),
            (
                crate::left_panel::keys::RIGHT_WIDTH,
                self.right_width.max(min),
            ),
        ];
        let values: Vec<(&'static str, f32)> = values
            .into_iter()
            .zip(which)
            .filter_map(|(v, w)| w.then_some(v))
            .collect();
        if values.is_empty() {
            return;
        }
        // The widths before a pair widened a side go with the widths (`PanelMemory`).
        let memory = self.memory_setting(cx);
        app::with_store(
            cx,
            move |s| {
                let _ = s.store().update_settings(|st| {
                    for (k, w) in values {
                        st.extra.insert(k.to_string(), serde_json::json!(w));
                    }
                    st.extra
                        .insert(crate::left_panel::keys::MEMORY.to_string(), memory);
                });
            },
            |_, _, _| {},
        );
    }
    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_view = None;
        if let Some(h) = self.palette_prev.take() {
            let place = self.saved_place_now(Some(h), window, cx);
            self.intent = Some(Intent::Restore(place));
        }
        self.sync_focus(window, cx);
        cx.notify();
    }

    fn tab_protocol(&self, t: &panes::Tab, cx: &gpui::App) -> String {
        let Some(ps) = self
            .ws
            .pane(t.active)
            .or_else(|| self.ws.pane(t.label_pane()))
        else {
            return String::new();
        };
        match &ps.view {
            Pane::Local(_) => "Local".into(),
            Pane::Ssh(v) => {
                if v.read(cx).is_files_pane() {
                    "Files".into()
                } else {
                    "SSH".into()
                }
            }
            Pane::Stream(v) => v.read(cx).protocol_label().into(),
            Pane::RemoteDesktop(v) => v.read(cx).protocol_label().into(),
            Pane::Notice(_) => "Notice".into(),
        }
    }

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette_view.is_some() {
            self.close_palette(window, cx);
            return;
        }
        self.palette_prev = window.focused(cx);
        let log_ended = self
            .ws
            .active_pane()
            .and_then(|(_, ps)| ps.view.terminal(cx))
            .is_some_and(|v| !v.read(cx).session_live());
        let tab_entries: Vec<crate::palette_view::TabEntry> = self
            .ws
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| crate::palette_view::TabEntry {
                tab_id: t.id,
                index: i,
                title: t.title.clone(),
                protocol: self.tab_protocol(t, cx),
            })
            .collect();
        let p = cx.new(|cx| {
            let mut pal = CommandPalette::new(window, log_ended, cx);
            pal.set_tabs(tab_entries, cx);
            pal
        });
        let sub = cx.subscribe_in(&p, window, |this, _p, req: &AppRequest, window, cx| {
            if matches!(
                req,
                AppRequest::CloseDialog
                    | AppRequest::Run(_)
                    | AppRequest::OpenShellProfile(_)
                    | AppRequest::SelectTab(_)
            ) {
                this.close_palette(window, cx);
            }
            if !matches!(req, AppRequest::CloseDialog) {
                this.handle_request(req.clone(), None, window, cx);
            }
        });
        let weak = p.downgrade();
        if !self.discovered_shells.is_empty() {
            let shells = self.discovered_shells.clone();
            p.update(cx, |p, cx| p.set_shells(shells, cx));
        }
        self.ensure_shells_fresh(cx);
        self.palette_view = Some((p, sub));
        // Quick commands and saved bookmarks are read off the UI thread and added to the open
        // palette when they arrive; the palette is usable meanwhile. Guarded by the palette's weak
        // handle so a closed-and-reopened palette never receives a stale load.
        app::with_store(
            cx,
            |svc| {
                let quick = svc.store().list_quick_commands().ok().unwrap_or_default();
                let layouts = svc.store().list_layouts().ok();
                let bookmarks = svc.store().list_bookmarks().ok().unwrap_or_default();
                (quick, layouts, bookmarks)
            },
            move |root: &mut Root, res, cx| {
                let Some((quick_list, layouts_opt, bm_list)) = res else {
                    return;
                };
                let Some(target) = weak.upgrade() else { return };
                if !root
                    .palette_view
                    .as_ref()
                    .is_some_and(|(cur, _)| *cur == target)
                {
                    return;
                }
                if let Some(layouts) = layouts_opt {
                    root.layouts = layouts.clone();
                    let entries = layouts
                        .into_iter()
                        .map(|l| crate::palette_view::LayoutEntry {
                            id: l.id,
                            name: l.name,
                            panes: l.tree.leaf_count(),
                        })
                        .collect();
                    target.update(cx, |p, cx| p.set_layouts(entries, cx));
                }
                let quick = quick_list
                    .into_iter()
                    .map(|q| crate::palette_view::QuickEntry {
                        id: q.id,
                        name: q.name,
                        description: q.description,
                    })
                    .collect();
                let bookmarks = bm_list
                    .into_iter()
                    .filter(|b| crate::sidebar::kind_available(&b.kind_str()))
                    .map(|b| crate::palette_view::BookmarkEntry {
                        destination: palette_bookmark_hint(&b),
                        id: b.id,
                        title: b.title,
                    })
                    .collect();
                target.update(cx, |p, cx| p.set_store_entries(quick, bookmarks, cx));
            },
        );
        self.sync_focus(window, cx);
        cx.notify();
    }
}

fn palette_bookmark_hint(b: &nekoterm_store::Bookmark) -> String {
    use nekoterm_store::model::Session;
    match &b.session {
        Session::Ssh(s) => {
            let mut out = if s.username.is_empty() {
                s.host.clone()
            } else {
                format!("{}@{}", s.username, s.host)
            };
            if s.port != 22 {
                out.push_str(&format!(":{}", s.port));
            }
            out
        }
        Session::Telnet(t) => {
            if t.port != 23 {
                format!("{}:{}", t.host, t.port)
            } else {
                t.host.clone()
            }
        }
        Session::Serial(sr) => format!("{} ({})", sr.port, sr.baud),
        Session::Local(_) => "Local shell".into(),
        Session::Rdp(r) => {
            if r.port != 3389 {
                format!("{}:{}", r.host, r.port)
            } else {
                r.host.clone()
            }
        }
        Session::Vnc(v) => {
            if v.port != 5900 {
                format!("{}:{}", v.host, v.port)
            } else {
                v.host.clone()
            }
        }
        Session::Unknown(_) => String::new(),
    }
}

impl Root {
    // ---------------------------------------------------------- quick connect

    fn open_quick_connect(
        &mut self,
        prefill: Option<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.quick.is_some() {
            return;
        }
        let q = cx.new(|cx| QuickConnect::new(window, cx));
        let s1 = cx.subscribe_in(
            &q,
            window,
            |this, q, ev: &QuickEvent, window, cx| match ev {
                QuickEvent::Cancel => this.close_quick_connect(window, cx),
                QuickEvent::Connect { text, private } => {
                    if let Err(r) = this.connect_quick_text(text, *private, true, window, cx) {
                        if this.quick.is_none() {
                            // The bar closed before the tab failed to open: say it where it can be seen.
                            this.toast(ToastLevel::Warning, r.message.clone(), cx);
                        }
                        q.update(cx, |q, cx| {
                            if let Some(shown) = r.replace_text {
                                q.set_text(&shown, cx);
                            }
                            q.set_error(Some(r.message), cx)
                        });
                    }
                }
            },
        );
        let s2 = cx.subscribe_in(&q, window, |this, _q, req: &AppRequest, window, cx| {
            this.handle_request(req.clone(), None, window, cx)
        });
        if let Some((text, err)) = prefill {
            q.update(cx, |q, cx| {
                q.set_text(&text, cx);
                q.set_error(Some(err), cx);
            });
        }
        self.quick = Some((q, vec![s1, s2]));
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// Connect to quick-connect text (typed, picked from the suggestions, or a Recent entry).
    /// Unless `private`, the text goes to the history; a private connection writes nothing to the
    /// store (`Prepared::history_write`). On success the bar is closed.
    fn connect_quick_text(
        &mut self,
        text: &str,
        private: bool,
        close_bar: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<PaneId, quick_form::Refusal> {
        self.connect_quick_text_at(text, private, close_bar, Placement::NewTab, window, cx)
    }

    /// [`Self::connect_quick_text`] at `at`: a new tab, or a split next to a pane (a split of a
    /// quick-connect pane opens its address again).
    fn connect_quick_text_at(
        &mut self,
        text: &str,
        private: bool,
        close_bar: bool,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<PaneId, quick_form::Refusal> {
        let mut prepared = {
            let s = app::settings(cx);
            quick_form::prepare_with(text, private, Some(&s))?
        };
        // A split of a pane whose user name was typed logs in to the same host as that user, without
        // asking again (rc.5 on-screen check).
        if let (Placement::Split { target, .. }, quick_form::Prepared::Ssh(start)) =
            (at, &mut prepared)
        {
            let source = match self.ws.pane(target).map(|p| &p.view) {
                Some(Pane::Ssh(v)) => v
                    .read(cx)
                    .typed_user()
                    .map(|(u, h, p)| (u.to_string(), h.to_string(), p)),
                _ => None,
            };
            start.reuse_typed_user(
                source
                    .as_ref()
                    .map(|(u, h, p)| (u.as_str(), h.as_str(), *p)),
            );
            if !start.private
                && !start.force_new_connection
                && !start.degraded_secrets
                && self.settings.ssh_connection_sharing
                && !app::is_temporary(cx)
                && let Some(Pane::Ssh(v)) = self.ws.pane(target).map(|p| &p.view)
            {
                let auth_mat = crate::connect::prompter::SavedSecrets::default()
                    .auth_material_for_bookmark(None);
                start.reuse_lease = v.read(cx).active_lease_for_split(
                    &start.opts,
                    &auth_mat,
                    self.settings.ssh_connection_sharing,
                );
            }
        }
        // The history entry comes from the prepared connection: a private one has none. One that will ask
        // for its user name waits for it (the entry then names the user).
        let write = prepared.history_write(text);
        let mut write = match (&mut prepared, write) {
            (quick_form::Prepared::Ssh(start), Some(w)) if start.opts.target.ask_user => {
                start.pending_history = Some(w);
                None
            }
            (_, w) => w,
        };
        // A split of a pane opened from this same address is not a new place visited: nothing goes to
        // the history (the source pane's entry stands).
        let split_source = match at {
            Placement::Split { target, .. } => Some(target),
            Placement::NewTab | Placement::Dock | Placement::ReplaceInPlace(_) => None,
        };
        if split_source.is_some() {
            write = None;
            if let quick_form::Prepared::Ssh(start) = &mut prepared {
                start.pending_history = None;
            }
        }
        if let Some(w) = write {
            app::with_store(
                cx,
                move |s| {
                    w.run(s.store());
                },
                // The Recent list shows it now, not at the next reload.
                |root: &mut Root, _, cx| {
                    root.sidebar.update(cx, |s, cx| s.reload(cx));
                    crate::window_hub::broadcast_recent_changed(Some(root.window_id), cx);
                },
            );
        }
        // Not when a Reconnect tab calls: the bar may hold something the person is typing.
        if close_bar {
            self.close_quick_connect(window, cx);
        }
        let placed = match prepared {
            quick_form::Prepared::Stream(plan) => self.open_stream_at(*plan, at, window, cx),
            quick_form::Prepared::RemoteDesktop(plan) => {
                self.open_remote_desktop_at(*plan, at, window, cx)
            }
            quick_form::Prepared::Ssh(start) => self.open_ssh_at(
                *start,
                SavedSecrets::default(),
                Layers::default(),
                None,
                at,
                window,
                cx,
            ),
        };
        let Some(new) = placed else {
            return Err(quick_form::Refusal {
                replace_text: None,
                message: "The tab could not be opened.".into(),
            });
        };
        // Kept so that an update restart can offer to open it again (never for a Private one).
        if !private
            && let Some(p) = self.ws.pane_mut(new)
            && p.bookmark_id.is_none()
        {
            p.quick_text = Some(text.trim().to_string());
        }
        // The tab may offer "Save as bookmark" once it has logged in: never when private.
        match split_source {
            // A split of a quick pane starts where its source stands and never offers on its own.
            Some(source) => {
                self.quick_saves.inherit(new, source);
            }
            None => {
                self.quick_saves.track(new, text, private);
            }
        }
        Ok(new)
    }

    /// A Recent entry (or any text) connected from outside the bar: a refusal is a toast.
    fn connect_recent(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(r) = self.connect_quick_text(&text, false, true, window, cx) {
            self.toast(ToastLevel::Warning, r.message, cx);
        }
    }

    fn close_quick_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.quick = None;
        // The bar held the keyboard; closing it hands it to the tab, as before the home was stored.
        self.set_key_home(Home::Panes);
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// A tab opened by quick connect logged in: once per tab, find out whether the place is a
    /// bookmark already (the bar is offered only when it is not). A private tab is not tracked.
    fn quick_established(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        let Some(text) = self.quick_saves.established(pane) else {
            return;
        };
        app::with_store(
            cx,
            move |s| -> bool {
                let Ok(tree) = s.store().tree() else {
                    // Cannot tell: better no offer than a duplicate.
                    return true;
                };
                !quick_save::bookmarks_for(s.store(), &tree, &text).is_empty()
            },
            move |root: &mut Root, already, cx| {
                root.quick_saves.checked(pane, already.unwrap_or(true));
                cx.notify();
            },
        );
    }

    /// "Save as bookmark" on the bar: the editor opens filled in from the address (the same path
    /// as "Save" in the Recent list).
    fn quick_save_accept(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let Some(text) = self.quick_saves.accept(pane, now) else {
            return;
        };
        // The editor is the next dialog: its id says which close to wait for.
        let next = self.next_modal;
        self.save_quick_as_bookmark(text, window, cx);
        let modal = (self.next_modal > next).then_some(next);
        self.quick_saves.editing(pane, modal);
        cx.notify();
    }

    /// "Not now": this tab does not offer again.
    fn quick_save_dismiss(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        self.quick_saves.dismiss(pane);
        cx.notify();
    }

    /// Drop the tabs that are gone from the quick-save bookkeeping.
    fn prune_quick_saves(&mut self) {
        self.quick_saves.retain(|k| self.ws.pane(*k).is_some());
    }

    /// A dialog closed. A tab that was waiting on it (its "Save as bookmark" editor) looks for the
    /// bookmark that editor made: one for the place the tab went to, created since the button was
    /// pressed. Found: the tab belongs to it, and an SSH tab that kept the typed password offers to
    /// remember it in the vault through the ordinary "Save password" bar. Not found (the editor was
    /// cancelled): the bar is offered again.
    fn quick_editor_closed(&mut self, modal: u64, window: &mut Window, cx: &mut Context<Self>) {
        let waiting = self.quick_saves.editor_closed(modal);
        if waiting.is_empty() {
            return;
        }
        let Some(svc) = app::services(cx) else {
            for (pane, _, _) in waiting {
                self.quick_saves.resolved(pane, false);
            }
            return;
        };
        app::bg_in(
            window,
            cx,
            move || -> Vec<(PaneId, Option<(nekoterm_store::Bookmark, String)>)> {
                let tree = svc.store().tree().ok();
                waiting
                    .into_iter()
                    .map(|(pane, text, since)| {
                        let found = tree
                            .as_ref()
                            .map(|t| quick_save::bookmarks_for(svc.store(), t, &text))
                            .unwrap_or_default();
                        let b = quick_save::matching_bookmark_since(&text, &found, since)
                            .cloned()
                            .map(|bm| {
                                let resolved = binding_trust::resolve(&bm, &|id| {
                                    svc.store().get_bookmark(id).ok()
                                });
                                let fp = svc.trust_key().fingerprint(&resolved);
                                (bm, fp)
                            });
                        (pane, b)
                    })
                    .collect()
            },
            |root: &mut Root, found, window, cx| {
                let mut adopted = Vec::new();
                for (pane, found_bm) in found {
                    root.quick_saves.resolved(pane, found_bm.is_some());
                    if let Some((b, fp)) = found_bm
                        && let Some(ps) = root.ws.pane_mut(pane)
                    {
                        let old_host = match &ps.view {
                            Pane::Ssh(v) => Some(v.read(cx).host_key()),
                            _ => None,
                        };
                        let layers = Layers::of(&b);
                        let dest = nekoterm_store::Destination::of_session(&b.session);
                        ps.bookmark_id = Some(b.id.clone());
                        ps.quick_text = None;
                        ps.layers = layers.clone();
                        ps.fingerprint = Some(fp.clone());
                        adopted.push(pane);
                        if let Pane::Ssh(v) = &ps.view {
                            let v = v.clone();
                            v.update(cx, |v, cx| v.adopt_bookmark(b.id.clone(), dest.clone(), cx));
                        }
                        // If a docked Files browser was open for the quick-connect host and no
                        // other tab pane still uses that quick-connect host key, adopt the dock
                        // into the new bookmark too so it stays matched and is not orphaned.
                        if let Some(old_host) = old_host {
                            let new_host = files_toggle::HostKey::Bookmark(b.id.clone());
                            let other_uses_old = root.ws.panes().any(|(_, p)| match &p.view {
                                Pane::Ssh(v) => v.read(cx).host_key() == old_host,
                                _ => false,
                            });
                            if !other_uses_old {
                                if let Some(t) = root.dock_opening.remove(&old_host) {
                                    root.dock_opening.entry(new_host.clone()).or_insert(t);
                                }
                                if let Some(mut queued) =
                                    root.pending_drop_uploads.remove(&old_host)
                                {
                                    let truncated = {
                                        let dst = root
                                            .pending_drop_uploads
                                            .entry(new_host.clone())
                                            .or_default();
                                        let room = crate::drop_escape::MAX_PENDING_DROP_UPLOADS
                                            .saturating_sub(dst.len());
                                        let overflow = queued.len() > room;
                                        if overflow {
                                            queued.truncate(room);
                                        }
                                        dst.append(&mut queued);
                                        overflow
                                    };
                                    if truncated {
                                        root.toast(
                                            ToastLevel::Warning,
                                            "Some queued uploads were dropped: upload queue is full."
                                                .into(),
                                            cx,
                                        );
                                    }
                                }
                                if root.dock_at(&new_host).is_none()
                                    && let Some(di) = root.dock_at(&old_host)
                                {
                                    let d = &mut root.docks[di];
                                    d.host = new_host;
                                    d.state.bookmark_id = Some(b.id.clone());
                                    d.state.layers = layers;
                                    d.state.fingerprint = Some(fp);
                                    let dock_id = d.id;
                                    let dock_view = match &d.state.view {
                                        Pane::Ssh(v) => Some(v.clone()),
                                        _ => None,
                                    };
                                    adopted.push(dock_id);
                                    if let Some(v) = dock_view {
                                        v.update(cx, |v, cx| v.adopt_bookmark(b.id, dest, cx));
                                    }
                                }
                            }
                        }
                    }
                }
                if !adopted.is_empty() {
                    root.apply_to_pane_ids(&adopted, window, cx);
                }
                cx.notify();
            },
        );
    }

    /// The small bar under the tab strip for the active pane's quick connect: save what was typed
    /// as a bookmark, or not now. It never takes the keyboard.
    fn quick_save_bar(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let pane = self.ws.active_pane_id()?;
        let text = self.quick_saves.offer(pane)?.to_string();
        let p = self.palette;
        let (_, target) = quick_form::describe(&text);
        let label = format!(
            "Save {} as a bookmark?",
            crate::ui::display::display_text(&target, 80)
        );
        Some(
            div()
                .id("quick-save-bar")
                .w_full()
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .bg(hsla(p.raised))
                .border_b_1()
                .border_color(hsla(p.accent))
                .text_color(hsla(p.text))
                .text_size(px(12.0))
                .child(div().flex_1().min_w_0().truncate().child(label))
                .child(crate::ui::widgets::button(
                    "quick-save-yes",
                    "Save as bookmark",
                    crate::ui::widgets::ButtonKind::Primary,
                    true,
                    &p,
                    cx.listener(move |this, _e, window, cx| {
                        this.quick_save_accept(pane, window, cx)
                    }),
                ))
                .child(crate::ui::widgets::button(
                    "quick-save-no",
                    "Not now",
                    crate::ui::widgets::ButtonKind::Secondary,
                    true,
                    &p,
                    cx.listener(move |this, _e, _w, cx| this.quick_save_dismiss(pane, cx)),
                ))
                .into_any_element(),
        )
    }

    /// "Save as bookmark" from the bar or a Recent entry: the bookmark editor, prefilled.
    fn save_quick_as_bookmark(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let b = match quick_form::bookmark_for(&text) {
            Ok(b) => b,
            Err(e) => {
                match &self.quick {
                    Some((q, _)) => {
                        // Never leave `user:password` on screen.
                        let shown = crate::ssh_view::strip_target_password(&text);
                        q.update(cx, |q, cx| {
                            if shown != text {
                                q.set_text(&shown, cx);
                            }
                            q.set_error(Some(e), cx);
                        });
                    }
                    None => self.toast(ToastLevel::Warning, e, cx),
                }
                return;
            }
        };
        self.close_quick_connect(window, cx);
        self.open_dialog(
            DialogKind::Editor(EditTarget::New {
                group_id: None,
                prefill: Some(Box::new(b)),
            }),
            window,
            cx,
        );
    }

    // ---------------------------------------------------- bookmark connect

    fn connect_bookmark(
        &mut self,
        bookmark_id: String,
        dest: Dest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connect_bookmark_expect(bookmark_id, dest, None, window, cx)
    }

    /// Connect a bookmark. With `expect` (the fingerprint the user confirmed) the connection is
    /// refused if the bookmark or one of its jump hosts no longer matches it.
    fn connect_bookmark_expect(
        &mut self,
        bookmark_id: String,
        dest: Dest,
        expect: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connect_bookmark_with(bookmark_id, dest, expect, false, window, cx)
    }

    fn connect_bookmark_with(
        &mut self,
        bookmark_id: String,
        dest: Dest,
        expect: Option<String>,
        auto: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(svc) = app::services(cx) else {
            self.pending_ledger_resumes.clear_bookmark(&bookmark_id);
            if matches!(dest, Dest::Files(Placement::Dock)) {
                self.cancel_dock_opening(&files_toggle::HostKey::Bookmark(bookmark_id), cx);
            }
            match dest {
                Dest::Pane { id, .. } => {
                    self.cancel_pane_drop_uploads(id, cx);
                    self.abort_auto_reconnect(id, cx);
                }
                Dest::Replace(id) | Dest::ReplaceInPlace(id) => self.end_reconnect(id, cx),
                _ => {}
            }
            self.toast(
                ToastLevel::Error,
                "Storage is not available, so bookmarks cannot be used.".into(),
                cx,
            );
            return;
        };
        let id = bookmark_id.clone();
        let want = expect.clone();
        let settings = app::settings(cx);
        // ssh_config is read on the worker (cached by file stamps), once, and the plan carries what it said.
        app::bg_in(
            window,
            cx,
            move || {
                flow::prepare(
                    &svc,
                    &id,
                    &PlanDefaults::from_ssh_config_with_settings(&settings),
                    want.as_deref(),
                )
            },
            move |root: &mut Root, r, window, cx| {
                root.on_prepared(bookmark_id, dest, expect, auto, r, window, cx);
                root.sync_focus(window, cx);
            },
        );
    }

    fn on_prepared(
        &mut self,
        bookmark_id: String,
        dest: Dest,
        expect: Option<String>,
        auto: bool,
        r: Prepared,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // An automatic reconnect cancelled/locked/superseded while `prepare` ran goes nowhere.
        if auto {
            let active = matches!(
                dest,
                Dest::Pane { id, .. } if self.auto_reconnect_still_attempting(id, cx)
            );
            if !active {
                if let Prepared::Stream(plan) = r {
                    plan.release_password();
                }
                return;
            }
        }
        // If a Reconnect placeholder was closed or already replaced while `prepare` ran, nothing
        // is opened. Keep `ReconnectGate` busy while `Prepared::NeedsUnlock` waits in `pending`.
        if let Dest::Replace(old) | Dest::ReplaceInPlace(old) = &dest {
            let old = *old;
            let has_notice = self
                .ws
                .pane(old)
                .is_some_and(|p| matches!(&p.view, Pane::Notice(_)));
            if stale_replace(&dest, has_notice) {
                match r {
                    Prepared::Stream(plan) => plan.release_password(),
                    Prepared::RemoteDesktop(plan) => plan.release_password(),
                    _ => {}
                }
                return;
            }
        }
        // A split whose target pane closed while this waited (a slow prepare, a dialog) goes nowhere:
        // say so now, before an unlock dialog or a "bookmark changed" question is put up for it.
        if let Some(target) = split_target(&dest)
            && self.ws.pane(target).is_none()
        {
            match r {
                Prepared::Stream(plan) => plan.release_password(),
                Prepared::RemoteDesktop(plan) => plan.release_password(),
                _ => {}
            }
            self.toast(
                ToastLevel::Info,
                "The pane was closed, so the split was not opened.".into(),
                cx,
            );
            return;
        }
        // Invariant 1: a result that was decrypted before the vault locked arrives wiped. It is
        // discarded and the connect waits behind an unlock instead of starting without its secrets.
        let r = match r {
            Prepared::Ssh {
                bookmark, saved, ..
            } if saved.is_stale() => Prepared::NeedsUnlock {
                bookmark_title: bookmark.title.clone(),
            },
            Prepared::Stream(plan) if plan.is_stale() => Prepared::NeedsUnlock {
                bookmark_title: plan.label.clone(),
            },
            Prepared::RemoteDesktop(plan) if plan.is_stale() => Prepared::NeedsUnlock {
                bookmark_title: plan.label.clone(),
            },
            other => other,
        };
        // A reconnect of a tab whose bookmark (or one of its jump hosts) is not what the tab was
        // opened with asks first, with the same content as the first-use dialog.
        // (A split of a pane opens that pane's bookmark again: the same question.)
        let reference = match &dest {
            Dest::Pane { id, .. } => Some(*id),
            Dest::Split { target, .. } => Some(*target),
            Dest::Files(Placement::Split { target, .. }) => Some(*target),
            _ => None,
        };
        if let (Some(tab_id), None, Some(trust)) = (reference, &expect, r.trust()) {
            let opened = self.pane_any(tab_id).map(|p| p.fingerprint.clone());
            if let Some(opened) = opened
                && opened.as_deref() != Some(trust.fingerprint.as_str())
            {
                self.pending_ledger_resumes.clear_bookmark(&bookmark_id);
                if auto {
                    if let Prepared::Stream(plan) = r {
                        plan.release_password();
                    }
                    self.cancel_pane_drop_uploads(tab_id, cx);
                    self.abort_auto_reconnect(tab_id, cx);
                    return;
                }
                let (fp, id, again) =
                    (trust.fingerprint.clone(), bookmark_id.clone(), dest.clone());
                let splitting = split_target(&dest).is_some();
                let this = cx.entity();
                let spec = app::ConfirmSpec {
                    title: "This bookmark changed".into(),
                    message: format!(
                        "\"{}\" has changed since this pane was opened. {} would run the changed version, which does the following. Continue only if you expect this.",
                        crate::ui::display::title_text(&trust.title, "this bookmark"),
                        if splitting {
                            "Splitting"
                        } else {
                            "Reconnecting"
                        }
                    ),
                    confirm_label: if splitting { "Split" } else { "Reconnect" }.into(),
                    danger: true,
                    starts_on_confirm: false,
                    unattended: true,
                    quiet_period: false,
                    alt: None,
                    details: trust.lines.clone(),
                    require_phrase: None,
                    then: std::rc::Rc::new(move |window, cx| {
                        let (id, fp, again) = (id.clone(), fp.clone(), again.clone());
                        this.update(cx, |r, cx| {
                            r.connect_bookmark_expect(id, again, Some(fp), window, cx)
                        })
                    }),
                };
                // The dialog is modal: the banner's wait for the root ends now, so Cancel gives the
                // banner back at once. Also cancel any pending drop uploads queued before the
                // bookmark change so cancelling the dialog cannot leak them or target a changed host.
                if let Dest::Pane { id, .. } = &dest {
                    self.cancel_pane_drop_uploads(*id, cx);
                    if let Some(ps) = self.pane_any(*id) {
                        match &ps.view {
                            Pane::Ssh(v) => v.update(cx, |v, cx| v.reconnect_question_open(cx)),
                            Pane::Stream(v) => v.update(cx, |v, cx| v.reconnect_question_open(cx)),
                            Pane::RemoteDesktop(v) => {
                                v.update(cx, |v, cx| v.reconnect_question_open(cx))
                            }
                            _ => {}
                        }
                    }
                }
                self.open_dialog(DialogKind::Confirm(spec), window, cx);
                return;
            }
        }
        let fingerprint = r.trust().map(|t| t.fingerprint.clone());
        // Files need an SSH login: any other kind of bookmark says so.
        if matches!(dest, Dest::Files(_))
            && matches!(
                r,
                Prepared::Stream(_) | Prepared::RemoteDesktop(_) | Prepared::Local { .. }
            )
        {
            self.pending_ledger_resumes.clear_bookmark(&bookmark_id);
            if matches!(dest, Dest::Files(Placement::Dock)) {
                self.cancel_dock_opening(&files_toggle::HostKey::Bookmark(bookmark_id), cx);
            }
            match r {
                Prepared::Stream(plan) => plan.release_password(),
                Prepared::RemoteDesktop(plan) => plan.release_password(),
                _ => {}
            }
            self.toast(
                ToastLevel::Info,
                "Files need an SSH bookmark. This one is not SSH.".into(),
                cx,
            );
            return;
        }
        let keep_reconnect_busy = matches!(r, Prepared::NeedsUnlock { .. }) && !auto;
        let replace_id = match &dest {
            Dest::Replace(old) | Dest::ReplaceInPlace(old) => Some(*old),
            _ => None,
        };
        match r {
            Prepared::Ssh {
                bookmark,
                plan,
                saved,
                notes,
                degraded_secrets,
                ..
            } => {
                let mut notices = notes;
                notices.extend(plan.warnings.iter().cloned());
                // From the plan, not a new ssh_config lookup: this is where the login goes.
                let destination = plan.target_destination().cloned();
                let existing_is_files = match &dest {
                    Dest::Pane { id, .. } => self
                        .pane_any(*id)
                        .is_some_and(|p| matches!(&p.view, Pane::Ssh(v) if v.read(cx).is_files())),
                    _ => false,
                };
                let target_pane = split_target(&dest)
                    .and_then(|id| self.ws.pane(id))
                    .and_then(|ps| match &ps.view {
                        Pane::Ssh(v) => Some(v.clone()),
                        _ => None,
                    });
                let target_independent = target_pane
                    .as_ref()
                    .is_some_and(|v| v.read(cx).is_independent());
                let existing_independent = match &dest {
                    Dest::Pane { id, .. } => self.pane_any(*id).is_some_and(
                        |p| matches!(&p.view, Pane::Ssh(v) if v.read(cx).is_independent()),
                    ),
                    _ => false,
                };
                let is_files = dest_is_files(&dest, existing_is_files);
                let force_new_connection =
                    matches!(dest, Dest::NewTabFresh | Dest::Pane { fresh: true, .. })
                        || target_independent
                        || existing_independent;
                let mut start = SshStart {
                    opts: plan.options,
                    label: if bookmark.title.is_empty() {
                        plan.title
                    } else {
                        bookmark.title.clone()
                    },
                    post_login: plan.post_login,
                    bookmark_id: Some(bookmark.id.clone()),
                    destination,
                    notices,
                    x11: plan.x11,
                    agent_forwarding: plan.agent_forwarding,
                    files: is_files,
                    private: false,
                    pending_history: None,
                    typed_user: false,
                    degraded_secrets,
                    force_new_connection,
                    reuse_lease: None,
                };
                if start.files
                    && !start.force_new_connection
                    && !start.degraded_secrets
                    && self.settings.ssh_connection_sharing
                    && !app::is_temporary(cx)
                {
                    let auth_mat = saved.auth_material_for_bookmark(Some(&bookmark.id));
                    let candidate = target_pane
                        .into_iter()
                        .chain(self.ws.active_pane().into_iter().filter_map(
                            |(_, ps)| match &ps.view {
                                Pane::Ssh(v) => Some(v.clone()),
                                _ => None,
                            },
                        ))
                        .chain(self.ws.panes().filter_map(|(_, ps)| match &ps.view {
                            Pane::Ssh(v)
                                if v.read(cx).bookmark_id() == Some(bookmark.id.as_str()) =>
                            {
                                Some(v.clone())
                            }
                            _ => None,
                        }))
                        .find_map(|v| {
                            v.read(cx)
                                .active_lease_for_files(&start.opts, &auth_mat, true)
                        });
                    start.reuse_lease = candidate;
                }
                // The secrets move into the one connection attempt; nothing here keeps them.
                let existing = match dest {
                    Dest::Pane { id, .. } => self
                        .ws
                        .pane(id)
                        .and_then(|p| match &p.view {
                            Pane::Ssh(v) => Some((id, v.clone())),
                            Pane::Local(_)
                            | Pane::Stream(_)
                            | Pane::RemoteDesktop(_)
                            | Pane::Notice(_) => None,
                        })
                        .or_else(|| self.dock_view(id).map(|v| (id, v))),
                    Dest::ActiveIfDead => match self.ws.active_pane() {
                        Some((
                            id,
                            PaneState {
                                view: Pane::Ssh(v),
                                bookmark_id: Some(b),
                                ..
                            },
                        )) if *b == bookmark.id && v.read(cx).is_failed_or_ended() => {
                            Some((id, v.clone()))
                        }
                        _ => None,
                    },
                    Dest::NewTab
                    | Dest::NewTabFresh
                    | Dest::Replace(_)
                    | Dest::ReplaceInPlace(_)
                    | Dest::SaveOffer(_)
                    | Dest::Split { .. }
                    | Dest::Files(_) => None,
                };
                match existing {
                    Some((pane, v)) => {
                        if let Some(p) = self.pane_any_mut(pane) {
                            p.fingerprint = fingerprint.clone();
                        }
                        // The user asked for this connection (Enter on the bookmark, reconnect): the
                        // tab's content, where its prompts appear, gets the keyboard back.
                        if matches!(dest, Dest::ActiveIfDead) {
                            self.intent = Some(Intent::ActivePane);
                        }
                        // The bookmark may have changed since the tab opened (its logging overrides,
                        // its name): the new session logs by the bookmark as it is now.
                        self.refresh_log_meta(
                            pane,
                            bookmark.log.clone(),
                            start.opts.target.host.clone(),
                            start.label.clone(),
                            cx,
                        );
                        v.update(cx, |v, cx| {
                            if matches!(dest, Dest::ActiveIfDead) {
                                v.on_manual_reconnect(cx);
                            }
                            v.restart(start, saved, window, cx);
                        })
                    }
                    // A reconnect whose pane was closed while waiting for the unlock goes nowhere.
                    None if matches!(dest, Dest::Pane { .. }) => {
                        self.reconnect_dropped(&bookmark_id, &dest, cx)
                    }
                    None => {
                        if let Some(id) = self.open_ssh_at(
                            start,
                            saved,
                            Layers::of(&bookmark),
                            bookmark.log.clone(),
                            dest.placement(),
                            window,
                            cx,
                        ) {
                            self.note_opened_fingerprint(id, fingerprint);
                            self.close_replaced(&dest, Some(id), window, cx);
                        } else {
                            self.pending_ledger_resumes.clear_bookmark(&bookmark_id);
                            if matches!(dest, Dest::Files(Placement::Dock)) {
                                self.cancel_dock_opening(
                                    &files_toggle::HostKey::Bookmark(bookmark_id),
                                    cx,
                                );
                            }
                        }
                    }
                }
            }
            Prepared::Stream(plan) => {
                let existing = match dest {
                    Dest::Pane { id, .. } => self.ws.pane(id).and_then(|p| match &p.view {
                        Pane::Stream(v) => Some((id, v.clone())),
                        _ => None,
                    }),
                    Dest::ActiveIfDead => match self.ws.active_pane() {
                        Some((
                            id,
                            PaneState {
                                view: Pane::Stream(v),
                                bookmark_id: Some(b),
                                ..
                            },
                        )) if plan.bookmark_id.as_deref() == Some(b.as_str())
                            && v.read(cx).is_ended() =>
                        {
                            Some((id, v.clone()))
                        }
                        _ => None,
                    },
                    Dest::NewTab
                    | Dest::NewTabFresh
                    | Dest::Replace(_)
                    | Dest::ReplaceInPlace(_)
                    | Dest::SaveOffer(_)
                    | Dest::Split { .. }
                    | Dest::Files(_) => None,
                };
                match existing {
                    Some((pane, v)) => {
                        if let Some(p) = self.ws.pane_mut(pane) {
                            p.fingerprint = fingerprint.clone();
                        }
                        if matches!(dest, Dest::ActiveIfDead) {
                            self.intent = Some(Intent::ActivePane);
                        }
                        self.refresh_log_meta(
                            pane,
                            plan.log.clone(),
                            plan.host(),
                            plan.label.clone(),
                            cx,
                        );
                        v.update(cx, |v, cx| {
                            if matches!(dest, Dest::ActiveIfDead) {
                                v.on_manual_reconnect(cx);
                            }
                            v.restart(*plan, window, cx);
                        })
                    }
                    // A reconnect whose pane was closed while waiting for the unlock goes nowhere.
                    None if matches!(dest, Dest::Pane { .. }) => {
                        plan.release_password();
                        self.reconnect_dropped(&bookmark_id, &dest, cx);
                    }
                    None => {
                        if let Some(id) = self.open_stream_at(*plan, dest.placement(), window, cx) {
                            self.note_opened_fingerprint(id, fingerprint);
                            self.close_replaced(&dest, Some(id), window, cx);
                        }
                    }
                }
            }
            Prepared::RemoteDesktop(plan) => {
                let existing = match dest {
                    Dest::Pane { id, .. } => self.ws.pane(id).and_then(|p| match &p.view {
                        Pane::RemoteDesktop(v) => Some((id, v.clone())),
                        _ => None,
                    }),
                    Dest::ActiveIfDead => match self.ws.active_pane() {
                        Some((
                            id,
                            PaneState {
                                view: Pane::RemoteDesktop(v),
                                bookmark_id: Some(b),
                                ..
                            },
                        )) if plan.bookmark_id.as_deref() == Some(b.as_str())
                            && v.read(cx).is_ended() =>
                        {
                            Some((id, v.clone()))
                        }
                        _ => None,
                    },
                    Dest::NewTab
                    | Dest::NewTabFresh
                    | Dest::Replace(_)
                    | Dest::ReplaceInPlace(_)
                    | Dest::SaveOffer(_)
                    | Dest::Split { .. }
                    | Dest::Files(_) => None,
                };
                match existing {
                    Some((pane, v)) => {
                        if let Some(p) = self.ws.pane_mut(pane) {
                            p.fingerprint = fingerprint.clone();
                        }
                        if matches!(dest, Dest::ActiveIfDead) {
                            self.intent = Some(Intent::ActivePane);
                        }
                        v.update(cx, |v, cx| v.restart(*plan, window, cx))
                    }
                    None if matches!(dest, Dest::Pane { .. }) => {
                        plan.release_password();
                        self.reconnect_dropped(&bookmark_id, &dest, cx);
                    }
                    None => {
                        if let Some(id) =
                            self.open_remote_desktop_at(*plan, dest.placement(), window, cx)
                        {
                            self.note_opened_fingerprint(id, fingerprint);
                            self.close_replaced(&dest, Some(id), window, cx);
                        }
                    }
                }
            }
            Prepared::Local { bookmark, .. } => {
                self.pending_ledger_resumes.clear_bookmark(&bookmark_id);
                if let Dest::Pane { id, .. } = &dest {
                    self.cancel_pane_drop_uploads(*id, cx);
                    self.abort_auto_reconnect(*id, cx);
                    self.reconnect_dropped(&bookmark_id, &dest, cx);
                    return;
                }
                if let nekoterm_store::Session::Local(l) = &bookmark.session
                    && let Some(pane) = self.new_local_at(
                        Some((l.clone(), bookmark.title.clone())),
                        Some(bookmark.id.clone()),
                        Layers::of(&bookmark),
                        bookmark.log.clone(),
                        None,
                        None,
                        dest.placement(),
                        window,
                        cx,
                    )
                {
                    self.note_opened_fingerprint(pane, fingerprint);
                    self.close_replaced(&dest, Some(pane), window, cx);
                    // Used, and so recorded, only when the pane really opened (a split that
                    // had no room or no target opened nothing).
                    let id = bookmark.id.clone();
                    let title = bookmark.title.clone();
                    app::with_store(
                        cx,
                        move |s| {
                            let _ = s.store().touch_bookmark(&id);
                            let _ = s.store().record_connection(
                                Some(&id),
                                &title,
                                "local",
                                "local shell",
                            );
                        },
                        |root, _, cx| {
                            root.sidebar.update(cx, |s, cx| s.reload(cx));
                            crate::window_hub::broadcast_recent_changed(Some(root.window_id), cx);
                        },
                    );
                }
            }
            Prepared::NeedsUnlock { bookmark_title } => {
                if auto {
                    if let Dest::Pane { id, .. } = dest {
                        self.abort_auto_reconnect(id, cx);
                    }
                } else {
                    self.queue_unlock(bookmark_id, dest, expect, bookmark_title, window, cx)
                }
            }
            Prepared::BookmarkNotFound(msg) => {
                self.pending_ledger_resumes.clear_bookmark(&bookmark_id);
                if matches!(dest, Dest::Files(Placement::Dock)) {
                    self.cancel_dock_opening(&files_toggle::HostKey::Bookmark(bookmark_id), cx);
                }
                if let Dest::Pane { id, .. } = dest {
                    self.cancel_pane_drop_uploads(id, cx);
                    self.abort_auto_reconnect(id, cx);
                }
                if let Dest::ReplaceInPlace(old) = dest
                    && let Some(PaneState {
                        view: Pane::Notice(v),
                        ..
                    }) = self.ws.pane(old)
                {
                    let v = v.clone();
                    let err_msg = msg.clone();
                    v.update(cx, |v, cx| v.set_unavailable(err_msg, cx));
                }
                self.toast(ToastLevel::Error, msg, cx);
            }
            Prepared::Failed(msg) => {
                self.pending_ledger_resumes.clear_bookmark(&bookmark_id);
                if matches!(dest, Dest::Files(Placement::Dock)) {
                    self.cancel_dock_opening(&files_toggle::HostKey::Bookmark(bookmark_id), cx);
                }
                if let Dest::Pane { id, .. } = dest {
                    self.cancel_pane_drop_uploads(id, cx);
                    self.abort_auto_reconnect(id, cx);
                }
                if let Dest::ReplaceInPlace(old) = dest
                    && let Some(PaneState {
                        view: Pane::Notice(v),
                        ..
                    }) = self.ws.pane(old)
                {
                    let v = v.clone();
                    let err_msg = msg.clone();
                    v.update(cx, |v, cx| v.set_reconnect_error(Some(err_msg), cx));
                }
                self.toast(ToastLevel::Error, msg, cx);
            }
        }
        if !keep_reconnect_busy && let Some(old) = replace_id {
            self.end_reconnect(old, cx);
        }
    }

    // ------------------------------------------------------------ keys

    /// App-level shortcuts, checked before the focused view sees the key.
    fn on_key(&mut self, ev: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.touch(cx);
        let ks = &ev.keystroke;
        let m = ks.modifiers;
        // Every key press passes here: another key ends the hold of the one before it.
        self.key_repeat.other_key(&ks.key);
        let state = self.focus_state(window, cx);
        let owner = state.owner();
        // Refresh the gate before any terminal sees this key (ui/focus.rs rule 3).
        self.publish_gate(window, cx);
        // The keyboard is on a view that is not the owner (a terminal or the sidebar under a
        // dialog, a tab that is not shown): never let the key reach it. Fix the focus now and
        // drop this key. (Replaying it from here would re-enter the root and panic.)
        if matches!(
            self.focus_place(owner, window, cx),
            Place::Other | Place::Pane(_)
        ) {
            self.sync_focus_with(true, window, cx);
            cx.stop_propagation();
            return;
        }
        // Esc in the sidebar or right-side drawers hands the keyboard back to the terminal
        // (clearing any Quick Commands drawer filter on the first Esc).
        if ((owner == Layer::Sidebar && !self.dock_has_focus(window, cx))
            || matches!(owner, Layer::AiPanel | Layer::WidgetsPanel))
            && ks.key == "escape"
            && !m.control
            && !m.alt
            && !m.shift
            && !m.platform
        {
            if self.quick_drawer_shown() && !self.quick_drawer.read(cx).search_empty(cx) {
                // Let QuickDrawer's search TextField handle Esc and clear the filter first.
            } else {
                self.intent = Some(Intent::ActivePane);
                self.sync_focus(window, cx);
                cx.stop_propagation();
                return;
            }
        }
        // Plain Esc is never taken here: with the terminal as the keyboard owner it belongs to
        // the program in it (an editor, a pager). A keychain wait is ended by the bar's Cancel
        // button or the "Cancel waiting for the system keychain" action.
        if state.blocks_content()
            || (!m.control && !m.alt && !m.platform) && !is_function_key(&ks.key)
        {
            return;
        }
        // AltGr+digit on a layout gpui does not recognise: text, not a shortcut (see the function).
        if !m.platform
            && ctrl_alt_is_text(&ks.key, ks.key_char.as_deref(), m.control, m.alt, m.shift)
        {
            return;
        }
        let chord = Chord::from_modifiers(&ks.key, m.control, m.alt, m.shift, m.platform);
        let Some(action) = self.keymap.lookup(&chord) else {
            return;
        };
        cx.stop_propagation();
        // A held key repeats: an action that reaches beyond the window runs once per press.
        let mods = (m.control, m.alt, m.shift, m.platform);
        let held = self.key_repeat.check_held(
            &ks.key,
            mods,
            Instant::now(),
            ev.is_held,
            cfg!(target_os = "macos"),
        );
        if action.on_key_press(held) == crate::actions::KeyPress::IgnoreRepeat {
            return;
        }
        if action.is_external() {
            self.run_bound_external(chord, action, window, cx);
        } else {
            self.run_action(action, window, cx);
        }
        self.sync_focus(window, cx);
    }

    // ----------------------------------------------------------- drawing

    fn error_screen(&self, f: &OpenFailure, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let title = if f.newer_version {
            "This data was written by a newer NekoTerm"
        } else {
            "NekoTerm could not open its data"
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(620.0))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(hsla(p.raised))
                    .border_1()
                    .border_color(hsla(p.danger))
                    .rounded(px(8.0))
                    .text_color(hsla(p.text))
                    .text_size(px(13.0))
                    .child(div().text_size(px(16.0)).text_color(hsla(p.danger)).child(title))
                    .child(div().child(f.message.clone()))
                    .child(div().text_color(hsla(p.text_dim)).child(format!("Data file: {}", f.path.display())))
                    .child(div().text_color(hsla(p.text_dim)).child("Nothing was changed or overwritten. Fix the problem (or install the newer version) and retry, or continue with a temporary profile whose changes are not saved."))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(crate::ui::widgets::button("retry", "Retry", crate::ui::widgets::ButtonKind::Primary, true, &p, cx.listener(|_this, _e, _window, cx| {
                                cx.defer(crate::window_hub::start_store_open);
                            })))
                            .child(crate::ui::widgets::button("temp", "Use a temporary profile", crate::ui::widgets::ButtonKind::Secondary, true, &p, cx.listener(|_this, _e, _window, cx| {
                                let ent = cx.entity();
                                cx.defer(move |cx| {
                                    if let Err(m) = crate::window_hub::activate_temporary_profile(cx) {
                                        ent.update(cx, |r, cx| r.toast(ToastLevel::Error, m, cx));
                                    }
                                });
                            })))
                            .child(crate::ui::widgets::button("quit", "Quit", crate::ui::widgets::ButtonKind::Secondary, true, &p, cx.listener(|this, _e, _window, cx| {
                                let wid = this.window_id;
                                cx.defer(move |cx| crate::window_hub::request_app_quit(false, wid, cx));
                            }))),
                    ),
            )
            .into_any_element()
    }
}

/// AltGr on a layout gpui does not recognise arrives as Ctrl+Alt, so AltGr+digit (a character on
/// many layouts: `{`, `[`, `@`) would run `switch_to_tab` and the character would be lost. A
/// Ctrl+Alt key whose text is a printable character other than the key itself (compared without
/// regard to case, so Shift+A is still `a`) is that character, not a shortcut: let it through to the
/// terminal as text. Shift does not change this: AltGr+Shift+letter types a letter on some layouts
/// (Polish programmers' layout: Ą, Ś, Ź).
fn ctrl_alt_is_text(
    key: &str,
    key_char: Option<&str>,
    ctrl: bool,
    alt: bool,
    _shift: bool,
) -> bool {
    if !(ctrl && alt) {
        return false;
    }
    let Some(text) = key_char else { return false };
    let mut chars = text.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return false;
    };
    !c.is_control() && !c.is_whitespace() && text.to_lowercase() != key.to_lowercase()
}

fn is_function_key(k: &str) -> bool {
    k.len() >= 2 && k.starts_with('f') && k[1..].chars().all(|c| c.is_ascii_digit())
}

impl Focusable for Root {
    fn focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        match self.ws.active_pane() {
            Some((_, p)) => p.view.focus_handle(cx),
            None => cx.focus_handle(),
        }
    }
}

impl Root {
    /// The active tab's panes with their dividers: each pane at the rectangle `tiles` gives it
    /// (the zoomed pane at the whole area, nothing else), the active pane marked with an accent
    /// border when the tab has several. The area measures itself while it paints, so sizes follow
    /// the real window; see `Root::measured`.
    fn layout_view(&mut self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = self.palette;
        let this = cx.entity();
        let (measured, measure_this) = (self.measured.clone(), this.clone());
        let measure = gpui::canvas(
            move |bounds, window, cx| {
                let b = Rect::new(
                    f32::from(bounds.origin.x),
                    f32::from(bounds.origin.y),
                    f32::from(bounds.size.width),
                    f32::from(bounds.size.height),
                );
                if measured.get() != Some(b) {
                    measured.set(Some(b));
                    // The area is not what the panes were sized for: size them again, once.
                    window.defer(cx, move |window, cx| {
                        measure_this.update(cx, |r, cx| {
                            r.apply_sizes(window, cx);
                            cx.notify();
                        })
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        let mut area = div()
            .id("tile-area")
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            // A window see-through only for its chrome keeps the terminal area solid: gaps between
            // panes and an empty area do not show the desktop.
            .when(
                self.window.see_through() && !self.terminal_see_through,
                |d| d.bg(hsla(self.palette.bg)),
            )
            // A press, or a drop, anywhere in the panes puts the keyboard there (a divider, an empty
            // tile, a float header, a scroll bar: nothing of those takes gpui focus).
            .capture_any_mouse_down(
                cx.listener(|this, _e, window, cx| this.pointer_in(Region::Panes, window, cx)),
            )
            .capture_any_mouse_up(
                cx.listener(|this, _e, window, cx| this.drop_in(Region::Panes, window, cx)),
            )
            .child(measure);
        let boxed = self.tile_box(window);
        let Some(tab) = self.ws.tabs.get(self.ws.active) else {
            return area.into_any_element();
        };
        let tab_id = tab.id;
        let (panes, dividers, floating, total_panes, is_zoomed) = match tab.zoomed {
            Some(z) => (
                vec![(z, boxed)],
                Vec::new(),
                Vec::new(),
                tab.pane_count(),
                true,
            ),
            None => {
                let rects = tab
                    .layout
                    .as_ref()
                    .map(|l| l.rects(boxed))
                    .unwrap_or_default();
                let divs = tab
                    .layout
                    .as_ref()
                    .map(|l| l.dividers(boxed))
                    .unwrap_or_default();
                let floats: Vec<_> = tab.floating_ordered().into_iter().copied().collect();
                (rects, divs, floats, tab.pane_count(), false)
            }
        };
        let several = !is_zoomed && total_panes > 1;
        let dock_rects = panes.clone();
        // Computed from the model at every draw: nothing to keep in step.
        let zoom = tab.zoom_indicator();
        let active = tab.active;
        let active_tab = self.ws.active;
        let waiting = self.prompt_panes(active_tab, cx);
        let keyboard_in_panes = border_has_focus(
            matches!(self.active_menu, Some(ActiveMenu::Term(_))),
            self.focus_state(window, cx).keyboard_in_panes(),
        );
        let active_bc = self.effective_broadcast(cx);
        let eligible = if active_bc.scope() == Some(broadcast::Scope::All) {
            let local_eligible = self.eligible_panes(cx);
            crate::window_hub::eligible_panes_across_windows_with_local(
                Some((self.window_id, &local_eligible)),
                cx,
            )
        } else if active_bc.is_on() {
            self.eligible_panes(cx)
        } else {
            Vec::new()
        };
        let dim_pct = tiles::unfocused_dim_percent(&self.settings);
        let bc = nekoterm_store::Color::new(
            broadcast::COLOUR.0,
            broadcast::COLOUR.1,
            broadcast::COLOUR.2,
        );
        let zoom_tip = crate::discover::action_tip(&self.keymap, "Zoom pane", &Action::ToggleZoom);
        let close_tip = crate::discover::action_tip(&self.keymap, "Close pane", &Action::ClosePane);
        let mut headed: Vec<PaneId> = Vec::new();
        for (id, r) in panes {
            let Some(ps) = self.ws.pane(id) else { continue };
            let chip = if several {
                crate::ui::mark_bar::chip(&self.pane_marking(id, cx).0, &p)
            } else {
                None
            };
            let casting = ps
                .view
                .terminal(cx)
                .is_some_and(|v| v.read(cx).is_casting());
            let header = self.pane_header(id, cx);
            if header > 0.0 {
                headed.push(id);
            }
            let view = ps.view.element();
            let body = if header > 0.0 {
                div()
                    .absolute()
                    .top(px(header))
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .capture_any_mouse_down(
                        cx.listener(move |this, _e, window, cx| this.pane_clicked(id, window, cx)),
                    )
                    .child(view)
                    .into_any_element()
            } else {
                view
            };
            // A press on the pane content or header title (capture phase: a pane's own prompt may
            // swallow it) makes it the active one; header zoom/close buttons stay outside the
            // capture target so clicking them does not steal focus.
            let mut cell = div()
                .id(("pane", id.raw()))
                .absolute()
                .left(px(r.x))
                .top(px(r.y))
                .w(px(r.w))
                .h(px(r.h))
                .when(header == 0.0, |d| {
                    d.capture_any_mouse_down(
                        cx.listener(move |this, _e, window, cx| this.pane_clicked(id, window, cx)),
                    )
                })
                .child(body);
            if let Some(overlay) = self.render_tmux_gateway_overlay(id, &p, cx) {
                cell = cell.child(overlay);
            }
            // Subtle dim overlay on unfocused panes when enabled (no `.occlude()` so clicks pass through).
            let dim_alpha =
                tiles::unfocused_dim_alpha(dim_pct, total_panes, is_zoomed, id == active);
            if dim_alpha > 0.0 {
                cell = cell.child(div().absolute().inset_0().bg(hsla_a(p.bg, dim_alpha)));
            }
            let needs_you = id != active && ps.view.needs_you(cx);
            let mark = match pane_mark(
                several,
                id == active,
                keyboard_in_panes,
                waiting.contains(&id) || needs_you,
            ) {
                PaneMark::Active => Some(p.pane_active),
                PaneMark::ActiveQuiet => Some(p.pane_active_quiet),
                PaneMark::Waiting => Some(p.warn),
                PaneMark::None => None,
            };
            // In a multi-pane tab (or when recording a .cast) every pane gets a slim 22 px header
            // strip with active dot, optional mark chip / CAST badge, truncated title, and Float,
            // Zoom & Close buttons (`pane_header` reserves its height in `apply_sizes`).
            // Single-pane non-casting and zoomed tabs stay header-free (`header == 0.0`).
            if header > 0.0 {
                let is_active = id == active;
                let dot_color = if is_active {
                    if keyboard_in_panes {
                        p.pane_active
                    } else {
                        p.pane_active_quiet
                    }
                } else {
                    p.text_dim
                };
                let title_color = if is_active { p.text } else { p.text_dim };
                let drag_title = ps.title.clone();
                let pane_title = crate::ui::display::display_text(&ps.title, 48);
                let hover = p.hover;
                let text_col = p.text;
                let supports_obs = ps.view.supports_observe();
                let observe = supports_obs && ps.view.is_observe(cx);
                let opt_out = supports_obs && ps.broadcast_opt_out;
                let outlier = self.pane_is_fleet_outlier(id, cx);
                let (
                    t_obs_badge,
                    t_opt_out,
                    t_outlier,
                    t_obs_btn,
                    t_menu,
                    t_float,
                    t_zoom,
                    t_close,
                ) = (
                    this.clone(),
                    this.clone(),
                    this.clone(),
                    this.clone(),
                    this.clone(),
                    this.clone(),
                    this.clone(),
                    this.clone(),
                );
                let mut title_part = div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pl(px(6.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .capture_any_mouse_down(
                        cx.listener(move |this, _e, window, cx| this.pane_clicked(id, window, cx)),
                    )
                    .child(
                        div()
                            .w(px(6.0))
                            .h(px(6.0))
                            .flex_none()
                            .rounded(px(3.0))
                            .bg(hsla(dot_color)),
                    );
                if let Some(chip) = chip {
                    title_part = title_part.child(chip);
                }
                if observe {
                    title_part = title_part.child(
                        div()
                            .id(("pane-observe-badge", id.raw()))
                            .cursor_pointer()
                            .tooltip(crate::ui::tooltip::chrome_tooltip(
                                "Observe mode (read-only) — click to unlock",
                                p,
                            ))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |_e, window, cx| {
                                t_obs_badge.update(cx, |r, cx| {
                                    if r.focus_state(window, cx).blocks_content() {
                                        return;
                                    }
                                    r.toggle_observe_pane(id, window, cx);
                                })
                            })
                            .child(crate::ui::widgets::badge(
                                "OBSERVE",
                                p.warn,
                                crate::ui::palette::text_on(p.warn),
                            )),
                    );
                }
                if opt_out {
                    title_part = title_part.child(
                        div()
                            .id(("pane-nobcast-pill", id.raw()))
                            .cursor_pointer()
                            .tooltip(crate::ui::tooltip::chrome_tooltip(
                                "Excluded from broadcast typing — click to include in future broadcasts",
                                p,
                            ))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |_e, window, cx| {
                                t_opt_out.update(cx, |r, cx| {
                                    if r.focus_state(window, cx).blocks_content() {
                                        return;
                                    }
                                    r.toggle_pane_broadcast_opt_out(id, window, cx);
                                })
                            })
                            .child(crate::ui::widgets::badge("NO BCAST", p.raised, p.text_dim)),
                    );
                }
                if outlier {
                    title_part = title_part.child(
                        div()
                            .id(("pane-outlier-pill", id.raw()))
                            .cursor_pointer()
                            .tooltip(crate::ui::tooltip::chrome_tooltip(
                                "Broadcast Fleet Diff outlier — click to inspect diff",
                                p,
                            ))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |_e, window, cx| {
                                t_outlier.update(cx, |r, cx| {
                                    if r.focus_state(window, cx).blocks_content() {
                                        return;
                                    }
                                    r.open_fleet_diff_for_pane(id, window, cx);
                                })
                            })
                            .child(crate::ui::widgets::badge(
                                "OUTLIER",
                                p.danger,
                                crate::ui::palette::text_on(p.danger),
                            )),
                    );
                }
                if casting {
                    title_part = title_part.child(crate::ui::widgets::badge(
                        "\u{25cf} CAST",
                        p.danger,
                        p.accent_text,
                    ));
                }
                title_part = title_part.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(11.0))
                        .text_color(hsla(title_color))
                        .child(pane_title),
                );
                let obs_tip = if observe {
                    "Turn off observe mode (unlock typing)"
                } else {
                    "Observe mode (read-only lock)"
                };
                let hdr = div()
                    .id(("pane-header", id.raw()))
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(header))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .pr(px(6.0))
                    .bg(hsla(p.panel))
                    .border_b_1()
                    .border_color(hsla(p.border))
                    .cursor_grab()
                    .on_drag(
                        PaneDrag {
                            pane_id: id,
                            title: drag_title,
                        },
                        {
                            let this_drag = this.clone();
                            move |d, _at, window, cx| {
                                let pane_id = d.pane_id;
                                note_drag_owner(window.window_handle().window_id(), cx);
                                this_drag.update(cx, |r, _| {
                                    r.active_pane_drag = Some(pane_id);
                                });
                                let title = d.title.clone();
                                cx.new(|cx| PaneGhost {
                                    title,
                                    palette: p,
                                    _esc: cx.intercept_keystrokes(|ev, window, cx| {
                                        if ev.keystroke.key == "escape" && cx.has_active_drag() {
                                            cx.stop_active_drag(window);
                                            cx.stop_propagation();
                                        }
                                    }),
                                })
                            }
                        },
                    )
                    .child(title_part)
                    .when(supports_obs, |d| {
                        d.child(
                            div()
                                .id(("pane-observe-btn", id.raw()))
                                .px(px(4.0))
                                .rounded(px(3.0))
                                .text_size(px(10.0))
                                .text_color(hsla(if observe { p.warn } else { p.text_dim }))
                                .cursor_pointer()
                                .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_col)))
                                .tooltip(crate::ui::tooltip::chrome_tooltip(obs_tip, p))
                                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(move |_e, window, cx| {
                                    t_obs_btn.update(cx, |r, cx| {
                                        if r.focus_state(window, cx).blocks_content() {
                                            return;
                                        }
                                        r.toggle_observe_pane(id, window, cx);
                                    })
                                })
                                .child(if observe { "Unlock" } else { "Observe" }),
                        )
                        .child(
                            div()
                                .id(("pane-menu-btn", id.raw()))
                                .px(px(4.0))
                                .rounded(px(3.0))
                                .text_size(px(11.0))
                                .text_color(hsla(p.text_dim))
                                .cursor_pointer()
                                .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_col)))
                                .tooltip(crate::ui::tooltip::chrome_tooltip("Pane options", p))
                                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(move |ev, window, cx| {
                                    t_menu.update(cx, |r, cx| {
                                        r.open_pane_header_menu(id, ev.position(), window, cx)
                                    })
                                })
                                .child("\u{22EE}"),
                        )
                    })
                    .child(
                        div()
                            .id(("pane-float-btn", id.raw()))
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .text_size(px(10.0))
                            .text_color(hsla(p.text_dim))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_col)))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |_e, window, cx| {
                                t_float.update(cx, |r, cx| {
                                    if r.focus_state(window, cx).blocks_content() {
                                        return;
                                    }
                                    r.toggle_float_pane(id, window, cx);
                                })
                            })
                            .child("Float"),
                    )
                    .child(
                        div()
                            .id(("pane-zoom", id.raw()))
                            .debug_selector(move || format!("pane-zoom-{}", id.raw()))
                            .w(px(18.0))
                            .h(px(16.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(3.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_col)))
                            .tooltip(crate::ui::tooltip::chrome_tooltip(zoom_tip.clone(), p))
                            .child(crate::ui::icons::icon_sized(
                                crate::ui::icons::PANE_ZOOM,
                                hsla(p.text_dim),
                                11.0,
                            ))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation()
                            })
                            .on_click(move |_e, window, cx| {
                                t_zoom.update(cx, |r, cx| {
                                    if r.focus_state(window, cx).blocks_content()
                                        || r.ws.tab_index_of(id) != Some(r.ws.active)
                                    {
                                        return;
                                    }
                                    if r.ws
                                        .tabs
                                        .get(r.ws.active)
                                        .is_some_and(|t| t.zoomed.is_none())
                                        && panes::zooming_would_hide_prompt(
                                            id,
                                            &r.prompt_panes(r.ws.active, cx),
                                        )
                                    {
                                        r.toast(
                                            ToastLevel::Info,
                                            "Another pane is waiting for an answer. Answer it first, then zoom."
                                                .into(),
                                            cx,
                                        );
                                        return;
                                    }
                                    r.pane_clicked(id, window, cx);
                                    r.toggle_zoom(window, cx);
                                })
                            }),
                    )
                    .child(
                        div()
                            .id(("pane-close", id.raw()))
                            .debug_selector(move || format!("pane-close-{}", id.raw()))
                            .w(px(18.0))
                            .h(px(16.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(3.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_col)))
                            .tooltip(crate::ui::tooltip::chrome_tooltip(close_tip.clone(), p))
                            .child(crate::ui::icons::icon_sized(
                                crate::ui::icons::PANE_CLOSE,
                                hsla(p.text_dim),
                                11.0,
                            ))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation()
                            })
                            .on_click(move |_e, window, cx| {
                                t_close.update(cx, |r, cx| {
                                    if r.focus_state(window, cx).blocks_content()
                                        || r.ws.tab_index_of(id) != Some(r.ws.active)
                                    {
                                        return;
                                    }
                                    r.request_close_pane(id, window, cx);
                                })
                            }),
                    );
                cell = cell.child(hdr);
            }
            let receiving = broadcast::shows_receiving(&active_bc, id, Some(active), &eligible);
            if let Some(color) = mark {
                cell = cell.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .border_2()
                        .border_color(hsla(color)),
                );
            }
            if needs_you {
                cell = cell.child(
                    div()
                        .absolute()
                        .top(px(header + 2.0))
                        .left(px(2.0))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(hsla(p.warn))
                        .text_size(px(11.0))
                        .text_color(hsla(crate::ui::palette::text_on(p.warn)))
                        .child("Needs you"),
                );
            }
            // A receiver has the broadcast colour: the whole border, or, when it is also the
            // active pane (accent border outside), a second ring just inside it.
            if receiving {
                let inset = if mark.is_some() { 2.0 } else { 0.0 };
                cell = cell.child(
                    div()
                        .absolute()
                        .top(px(inset))
                        .left(px(inset))
                        .right(px(inset))
                        .bottom(px(inset))
                        .border_2()
                        .border_color(hsla(bc)),
                );
            } else if active_bc.left().contains(&id)
                || (active_bc.contains(id) && !eligible.contains(&id))
            {
                // In the set once, not receiving now (a prompt, ended, connecting) and not coming
                // back: said on the pane.
                cell = cell.child(
                    div()
                        .absolute()
                        .top(px(header + 4.0))
                        .right(px(4.0))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(hsla(p.panel))
                        .border_1()
                        .border_color(hsla(bc))
                        .text_size(px(11.0))
                        .text_color(hsla(p.text))
                        .child("Left the broadcast"),
                );
            }
            // The zoomed pane says so; a click on the chip ends the zoom (the zoom action's path).
            if let Some(z) = zoom {
                cell = cell.child(
                    div()
                        .id(("zoom-chip", z.index as u64))
                        .absolute()
                        .bottom(px(4.0))
                        .right(px(4.0))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(hsla(p.panel))
                        .border_1()
                        .border_color(hsla(p.accent))
                        .text_size(px(11.0))
                        .text_color(hsla(p.text))
                        .cursor_pointer()
                        .child(z.chip_text())
                        .on_click(cx.listener(|this, _e, window, cx| {
                            this.toggle_zoom(window, cx);
                        })),
                );
            }
            area = area.child(cell);
        }
        if headed != self.headed {
            // A pane gained or lost its header strip (a label changed, a split opened or closed):
            // its terminal is a strip taller or shorter now.
            self.headed = headed;
            let again = this.clone();
            window.defer(cx, move |window, cx| {
                again.update(cx, |r, cx| {
                    r.apply_sizes(window, cx);
                    cx.notify();
                })
            });
        }
        for d in dividers {
            // A divider is the pair of panes beside it: a drag that outlives one of them is ignored.
            let drag_id = (tab_id << 40)
                ^ d.before.raw().wrapping_mul(1_000_003)
                ^ d.after.raw().wrapping_mul(7_919).rotate_left(20);
            let (before, after, axis) = (d.before, d.after, d.axis);
            let (t1, t2) = (this.clone(), this.clone());
            let origin = (d.rect.x, d.rect.y);
            let mut h = splitter_handle(
                ("divider", drag_id),
                axis,
                drag_id,
                &p,
                None,
                move |pos, window, cx| {
                    t1.update(cx, |r, cx| {
                        r.drag_divider(tab_id, before, after, pos, window, cx)
                    })
                },
                move |_, cx| t2.update(cx, |_, _| {}),
                |_, _, _| {},
            )
            .absolute()
            .left(px(origin.0))
            .top(px(origin.1));
            h = match axis {
                Axis::Horizontal => h.h(px(d.rect.h)),
                Axis::Vertical => h.w(px(d.rect.w)),
            };
            area = area.child(h);
        }
        // Floating panes render over the tiled layer in ascending z-order (hidden while zoomed).
        for fp in floating {
            let id = fp.pane_id;
            let Some(ps) = self.ws.pane(id) else { continue };
            let r = fp.rect.to_pixels(boxed);
            let header = crate::ui::floating::FLOATING_HEADER_HEIGHT;
            let chip = crate::ui::mark_bar::chip(&self.pane_marking(id, cx).0, &p);
            let needs_you = id != active && ps.view.needs_you(cx);
            let mark = match pane_mark(
                several,
                id == active,
                keyboard_in_panes,
                waiting.contains(&id) || needs_you,
            ) {
                PaneMark::Active => Some(p.pane_active),
                PaneMark::ActiveQuiet => Some(p.pane_active_quiet),
                PaneMark::Waiting => Some(p.warn),
                PaneMark::None => None,
            };
            let border_color = mark.unwrap_or(p.border);
            let drag_title = ps.title.clone();
            let f_supports_obs = ps.view.supports_observe();
            let f_observe = f_supports_obs && ps.view.is_observe(cx);
            let f_opt_out = f_supports_obs && ps.broadcast_opt_out;
            let f_outlier = self.pane_is_fleet_outlier(id, cx);
            let t_f_outlier = this.clone();
            let (
                t_move,
                t_esc,
                t_f_obs_badge,
                t_f_opt_out,
                t_f_obs_btn,
                t_f_menu,
                t_dock_btn,
                t_snap,
                t_zoom,
                t_close,
            ) = (
                this.clone(),
                this.clone(),
                this.clone(),
                this.clone(),
                this.clone(),
                this.clone(),
                this.clone(),
                this.clone(),
                this.clone(),
                this.clone(),
            );
            let (t_drop_m, t_drop_r) = (this.clone(), this.clone());
            let mut hdr = div()
                .id(("float-header", id.raw()))
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .h(px(header))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .px(px(6.0))
                .bg(hsla(p.panel))
                .border_b_1()
                .border_color(hsla(p.border))
                .cursor_grab()
                .on_drag(
                    FloatMoveDrag {
                        pane_id: id,
                        start_rect: fp.rect,
                    },
                    move |d, _at, window, cx| {
                        let pane_id = d.pane_id;
                        let start_rect = d.start_rect;
                        let blocked = t_move.update(cx, |r, cx| {
                            if r.focus_state(window, cx).blocks_content() {
                                return true;
                            }
                            r.pane_drag_hover = None;
                            r.focus_pane(pane_id, window, cx);
                            let pos = window.mouse_position();
                            r.float_drag = Some(FloatDragSession {
                                pane_id,
                                kind: FloatDragKind::Move,
                                start_rect,
                                start_x: f32::from(pos.x),
                                start_y: f32::from(pos.y),
                            });
                            false
                        });
                        if blocked {
                            window.defer(cx, |window, cx| {
                                cx.stop_active_drag(window);
                            });
                        } else {
                            note_drag_owner(window.window_handle().window_id(), cx);
                        }
                        let cancel_this = t_esc.clone();
                        cx.new(|cx| FloatDragGhost {
                            _esc: cx.intercept_keystrokes(move |ev, window, cx| {
                                if ev.keystroke.key == "escape" && cx.has_active_drag() {
                                    cx.stop_active_drag(window);
                                    cancel_this.update(cx, |r, cx| r.cancel_float_drag(window, cx));
                                    cx.stop_propagation();
                                }
                            }),
                        })
                    },
                )
                .child(
                    div()
                        .id(("float-grip", id.raw()))
                        .px(px(3.0))
                        .rounded(px(2.0))
                        .text_size(px(11.0))
                        .text_color(hsla(p.text_dim))
                        .cursor_grab()
                        .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                        .on_drag(
                            PaneDrag {
                                pane_id: id,
                                title: drag_title.clone(),
                            },
                            {
                                let this_drag = this.clone();
                                move |d, _at, window, cx| {
                                    let pane_id = d.pane_id;
                                    note_drag_owner(window.window_handle().window_id(), cx);
                                    this_drag.update(cx, |r, _| {
                                        r.active_pane_drag = Some(pane_id);
                                    });
                                    let title = d.title.clone();
                                    cx.new(|cx| PaneGhost {
                                        title,
                                        palette: p,
                                        _esc: cx.intercept_keystrokes(|ev, window, cx| {
                                            if ev.keystroke.key == "escape" && cx.has_active_drag()
                                            {
                                                cx.stop_active_drag(window);
                                                cx.stop_propagation();
                                            }
                                        }),
                                    })
                                }
                            },
                        )
                        .child("\u{22EE}\u{22EE}"),
                );
            if let Some(chip) = chip {
                hdr = hdr.child(chip);
            }
            if f_observe {
                hdr = hdr.child(
                    div()
                        .id(("float-observe-badge", id.raw()))
                        .cursor_pointer()
                        .tooltip(crate::ui::tooltip::chrome_tooltip(
                            "Observe mode (read-only) — click to unlock",
                            p,
                        ))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(move |_e, window, cx| {
                            t_f_obs_badge.update(cx, |r, cx| {
                                if r.focus_state(window, cx).blocks_content() {
                                    return;
                                }
                                r.toggle_observe_pane(id, window, cx);
                            })
                        })
                        .child(crate::ui::widgets::badge(
                            "OBSERVE",
                            p.warn,
                            crate::ui::palette::text_on(p.warn),
                        )),
                );
            }
            if f_opt_out {
                hdr = hdr.child(
                    div()
                        .id(("float-nobcast-pill", id.raw()))
                        .cursor_pointer()
                        .tooltip(crate::ui::tooltip::chrome_tooltip(
                            "Excluded from broadcast typing — click to include in future broadcasts",
                            p,
                        ))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(move |_e, window, cx| {
                            t_f_opt_out.update(cx, |r, cx| {
                                if r.focus_state(window, cx).blocks_content() {
                                    return;
                                }
                                r.toggle_pane_broadcast_opt_out(id, window, cx);
                            })
                        })
                        .child(crate::ui::widgets::badge("NO BCAST", p.raised, p.text_dim)),
                );
            }
            if f_outlier {
                hdr = hdr.child(
                    div()
                        .id(("float-outlier-pill", id.raw()))
                        .cursor_pointer()
                        .tooltip(crate::ui::tooltip::chrome_tooltip(
                            "Broadcast Fleet Diff outlier — click to inspect diff",
                            p,
                        ))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(move |_e, window, cx| {
                            t_f_outlier.update(cx, |r, cx| {
                                if r.focus_state(window, cx).blocks_content() {
                                    return;
                                }
                                r.open_fleet_diff_for_pane(id, window, cx);
                            })
                        })
                        .child(crate::ui::widgets::badge(
                            "OUTLIER",
                            p.danger,
                            crate::ui::palette::text_on(p.danger),
                        )),
                );
            }
            let f_obs_tip = if f_observe {
                "Turn off observe mode (unlock typing)"
            } else {
                "Observe mode (read-only lock)"
            };
            hdr = hdr
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(11.0))
                        .text_color(hsla(if id == active { p.text } else { p.text_dim }))
                        .truncate()
                        .child(drag_title),
                )
                .when(f_supports_obs, |d| {
                    d.child(
                        div()
                            .id(("float-observe-btn", id.raw()))
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .text_size(px(10.0))
                            .text_color(hsla(if f_observe { p.warn } else { p.text_dim }))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                            .tooltip(crate::ui::tooltip::chrome_tooltip(f_obs_tip, p))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |_e, window, cx| {
                                t_f_obs_btn.update(cx, |r, cx| {
                                    if r.focus_state(window, cx).blocks_content() {
                                        return;
                                    }
                                    r.toggle_observe_pane(id, window, cx);
                                })
                            })
                            .child(if f_observe { "Unlock" } else { "Observe" }),
                    )
                    .child(
                        div()
                            .id(("float-menu-btn", id.raw()))
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                            .tooltip(crate::ui::tooltip::chrome_tooltip("Pane options", p))
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(move |ev, window, cx| {
                                t_f_menu.update(cx, |r, cx| {
                                    r.open_pane_header_menu(id, ev.position(), window, cx)
                                })
                            })
                            .child("\u{22EE}"),
                    )
                })
                .child(
                    div()
                        .id(("float-snap-btn", id.raw()))
                        .px(px(4.0))
                        .rounded(px(3.0))
                        .text_size(px(10.0))
                        .text_color(hsla(p.text_dim))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(move |ev, window, cx| {
                            t_snap
                                .update(cx, |r, cx| r.open_snap_menu(id, ev.position(), window, cx))
                        })
                        .child("Snap"),
                )
                .child(
                    div()
                        .id(("float-dock-btn", id.raw()))
                        .px(px(4.0))
                        .rounded(px(3.0))
                        .text_size(px(10.0))
                        .text_color(hsla(p.text_dim))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(move |_e, window, cx| {
                            t_dock_btn.update(cx, |r, cx| {
                                if r.focus_state(window, cx).blocks_content() {
                                    return;
                                }
                                r.toggle_float_pane(id, window, cx);
                            })
                        })
                        .child("Dock"),
                );
            if total_panes >= 2 {
                hdr = hdr.child(
                    div()
                        .id(("float-zoom-btn", id.raw()))
                        .px(px(4.0))
                        .rounded(px(3.0))
                        .text_size(px(10.0))
                        .text_color(hsla(p.text_dim))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(move |_e, window, cx| {
                            t_zoom.update(cx, |r, cx| {
                                if r.focus_state(window, cx).blocks_content() {
                                    return;
                                }
                                r.focus_pane(id, window, cx);
                                r.toggle_zoom(window, cx);
                            })
                        })
                        .child("Zoom"),
                );
            }
            hdr = hdr.child(
                div()
                    .id(("float-close-btn", id.raw()))
                    .px(px(4.0))
                    .rounded(px(3.0))
                    .text_size(px(11.0))
                    .text_color(hsla(p.text_dim))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(move |_e, window, cx| {
                        t_close.update(cx, |r, cx| {
                            if r.focus_state(window, cx).blocks_content() {
                                return;
                            }
                            r.request_close_pane(id, window, cx);
                        })
                    })
                    .child("\u{00D7}"),
            );

            let mut fcell = div()
                .id(("float-pane", id.raw()))
                .occlude()
                .absolute()
                .left(px(r.x))
                .top(px(r.y))
                .w(px(r.w))
                .h(px(r.h))
                .rounded(px(4.0))
                .overflow_hidden()
                .shadow_lg()
                .bg(hsla(p.bg))
                .border_2()
                .border_color(hsla(border_color))
                .capture_any_mouse_down(
                    cx.listener(move |this, _e, window, cx| this.pane_clicked(id, window, cx)),
                )
                .on_drop::<FloatMoveDrag>(move |_, window, cx| {
                    t_drop_m.update(cx, |r, cx| r.finish_float_drag(window, cx));
                })
                .on_drop::<FloatResizeDrag>(move |_, window, cx| {
                    t_drop_r.update(cx, |r, cx| r.finish_float_drag(window, cx));
                })
                .child(
                    div()
                        .absolute()
                        .top(px(header))
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .child(ps.view.element()),
                )
                .child(hdr);

            let dim_alpha = tiles::unfocused_dim_alpha(dim_pct, total_panes, false, id == active);
            if dim_alpha > 0.0 {
                fcell = fcell.child(
                    div()
                        .absolute()
                        .top(px(header))
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .bg(hsla_a(p.bg, dim_alpha)),
                );
            }
            if needs_you {
                fcell = fcell.child(
                    div()
                        .absolute()
                        .top(px(header + 2.0))
                        .left(px(4.0))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(hsla(p.warn))
                        .text_size(px(11.0))
                        .text_color(hsla(crate::ui::palette::text_on(p.warn)))
                        .child("Needs you"),
                );
            }
            let receiving = broadcast::shows_receiving(&active_bc, id, Some(active), &eligible);
            if receiving {
                fcell = fcell.child(
                    div()
                        .absolute()
                        .inset(px(2.0))
                        .border_2()
                        .border_color(hsla(bc)),
                );
            } else if active_bc.left().contains(&id)
                || (active_bc.contains(id) && !eligible.contains(&id))
            {
                fcell = fcell.child(
                    div()
                        .absolute()
                        .top(px(header + 4.0))
                        .right(px(4.0))
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(3.0))
                        .bg(hsla(p.panel))
                        .border_1()
                        .border_color(hsla(bc))
                        .text_size(px(11.0))
                        .text_color(hsla(p.text))
                        .child("Left the broadcast"),
                );
            }

            // Interactive 8-edge/corner resize handles for the floating pane.
            for (ei, &edge) in ResizeEdge::ALL.iter().enumerate() {
                let edge_thickness = px(5.0);
                let corner = px(10.0);
                let (t_res, t_res_esc) = (this.clone(), this.clone());
                let mut handle = div()
                    .id(("float-resize", (id.raw() << 4) | ei as u64))
                    .absolute()
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_drag(
                        FloatResizeDrag {
                            pane_id: id,
                            edge,
                            start_rect: fp.rect,
                        },
                        move |d, _at, window, cx| {
                            let pane_id = d.pane_id;
                            let start_rect = d.start_rect;
                            let edge = d.edge;
                            let blocked = t_res.update(cx, |r, cx| {
                                if r.focus_state(window, cx).blocks_content() {
                                    return true;
                                }
                                r.pane_drag_hover = None;
                                r.focus_pane(pane_id, window, cx);
                                let pos = window.mouse_position();
                                r.float_drag = Some(FloatDragSession {
                                    pane_id,
                                    kind: FloatDragKind::Resize(edge),
                                    start_rect,
                                    start_x: f32::from(pos.x),
                                    start_y: f32::from(pos.y),
                                });
                                false
                            });
                            if blocked {
                                window.defer(cx, |window, cx| {
                                    cx.stop_active_drag(window);
                                });
                            } else {
                                note_drag_owner(window.window_handle().window_id(), cx);
                            }
                            let cancel_this = t_res_esc.clone();
                            cx.new(|cx| FloatDragGhost {
                                _esc: cx.intercept_keystrokes(move |ev, window, cx| {
                                    if ev.keystroke.key == "escape" && cx.has_active_drag() {
                                        cx.stop_active_drag(window);
                                        cancel_this
                                            .update(cx, |r, cx| r.cancel_float_drag(window, cx));
                                        cx.stop_propagation();
                                    }
                                }),
                            })
                        },
                    );
                handle = match edge {
                    ResizeEdge::Left => handle
                        .left_0()
                        .top(corner)
                        .bottom(corner)
                        .w(edge_thickness)
                        .cursor_col_resize(),
                    ResizeEdge::Right => handle
                        .right_0()
                        .top(corner)
                        .bottom(corner)
                        .w(edge_thickness)
                        .cursor_col_resize(),
                    ResizeEdge::Top => handle
                        .top_0()
                        .left(corner)
                        .right(corner)
                        .h(edge_thickness)
                        .cursor_row_resize(),
                    ResizeEdge::Bottom => handle
                        .bottom_0()
                        .left(corner)
                        .right(corner)
                        .h(edge_thickness)
                        .cursor_row_resize(),
                    ResizeEdge::TopLeft => handle
                        .top_0()
                        .left_0()
                        .w(corner)
                        .h(corner)
                        .cursor(gpui::CursorStyle::ResizeUpLeftDownRight),
                    ResizeEdge::TopRight => handle
                        .top_0()
                        .right_0()
                        .w(corner)
                        .h(corner)
                        .cursor(gpui::CursorStyle::ResizeUpRightDownLeft),
                    ResizeEdge::BottomLeft => handle
                        .bottom_0()
                        .left_0()
                        .w(corner)
                        .h(corner)
                        .cursor(gpui::CursorStyle::ResizeUpRightDownLeft),
                    ResizeEdge::BottomRight => handle
                        .bottom_0()
                        .right_0()
                        .w(corner)
                        .h(corner)
                        .cursor(gpui::CursorStyle::ResizeUpLeftDownRight),
                };
                fcell = fcell.child(handle);
            }

            area = area.child(fcell);
        }

        // Snap-zone translucent preview while dragging a floating pane near edges or corners.
        if cx.has_active_drag()
            && let Some((_pane, zone)) = self.snap_preview
        {
            let sr = zone.rect().to_pixels(boxed);
            let t_snap_drop = this.clone();
            area = area.child(
                div()
                    .id("snap-preview-catcher")
                    .absolute()
                    .left(px(sr.x))
                    .top(px(sr.y))
                    .w(px(sr.w))
                    .h(px(sr.h))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(hsla_a(p.accent, 0.22))
                    .border_2()
                    .border_color(hsla(p.accent))
                    .text_size(px(13.0))
                    .text_color(hsla(p.text))
                    .on_drop::<FloatMoveDrag>(move |_, window, cx| {
                        t_snap_drop.update(cx, |r, cx| r.finish_float_drag(window, cx));
                    })
                    .child(zone.label()),
            );
        } else if !cx.has_active_drag() {
            self.snap_preview = None;
            self.float_drag = None;
            self.active_pane_drag = None;
        }

        let (t_drag_m, t_drag_r, t_drop_m, t_drop_r, t_up_out) = (
            this.clone(),
            this.clone(),
            this.clone(),
            this.clone(),
            this.clone(),
        );
        area = area
            .on_drag_move::<FloatMoveDrag>(move |ev, window, cx| {
                let lx = f32::from(ev.event.position.x - ev.bounds.left());
                let ly = f32::from(ev.event.position.y - ev.bounds.top());
                let x = f32::from(ev.event.position.x);
                let y = f32::from(ev.event.position.y);
                let thirds = ev.event.modifiers.shift;
                let over_content = ev.bounds.contains(&ev.event.position);
                t_drag_m.update(cx, |r, cx| {
                    r.update_float_drag(x, y, lx, ly, thirds, over_content, window, cx)
                });
            })
            .on_drag_move::<FloatResizeDrag>(move |ev, window, cx| {
                let x = f32::from(ev.event.position.x);
                let y = f32::from(ev.event.position.y);
                let over_content = ev.bounds.contains(&ev.event.position);
                t_drag_r.update(cx, |r, cx| {
                    r.update_float_drag(x, y, 0.0, 0.0, false, over_content, window, cx)
                });
            })
            .on_drop::<FloatMoveDrag>(move |_, window, cx| {
                t_drop_m.update(cx, |r, cx| r.finish_float_drag(window, cx));
            })
            .on_drop::<FloatResizeDrag>(move |_, window, cx| {
                t_drop_r.update(cx, |r, cx| r.finish_float_drag(window, cx));
            })
            .on_mouse_up_out(gpui::MouseButton::Left, move |_, window, cx| {
                t_up_out.update(cx, |r, cx| {
                    if (r.float_drag.is_some() || r.snap_preview.is_some())
                        && r.pane_drag_hover.is_none()
                    {
                        r.finish_float_drag(window, cx);
                    }
                });
            });

        let hooks = self.tab_hooks(crate::ui::titlebar::TitlebarLayout::default(), window, cx);
        crate::ui::tab_drag::attach_dock_area(area, tab_id, dock_rects, &hooks, &p)
            .into_any_element()
    }
}

impl Root {
    /// The strip that says typing goes to several panes, with the way to stop it. None when
    /// broadcast is off or when this window has no participating panes in an `All` broadcast.
    fn broadcast_bar(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let bc_state = self.effective_broadcast(cx);
        let scope = bc_state.scope()?;
        let local_all = self.all_panes();
        if !bc_state.participates(&local_all) {
            return None;
        }
        let p = self.palette;
        let (_, shown) = self.shown_tab_panes();
        let zoomed = self.ws.tabs.get(self.ws.active).and_then(|t| t.zoomed);
        let local_eligible = self.eligible_panes(cx);
        let eligible = if scope == broadcast::Scope::All {
            crate::window_hub::eligible_panes_across_windows_with_local(
                Some((self.window_id, &local_eligible)),
                cx,
            )
        } else {
            local_eligible
        };
        let sum = broadcast::summary_in_window(
            &bc_state,
            &shown,
            &local_all,
            zoomed,
            &eligible,
            self.ws.active_pane_id(),
        );
        let bc = nekoterm_store::Color::new(
            broadcast::COLOUR.0,
            broadcast::COLOUR.1,
            broadcast::COLOUR.2,
        );
        let fg = crate::ui::palette::text_on(bc);
        let show_mixed_pill = crate::window_hub::broadcast_mixed_prod_approved(cx) && {
            let members = bc_state.members();
            let envs = self.pane_envs_for(members, cx);
            let pairs: Vec<(PaneId, bool)> = members
                .iter()
                .map(|id| (*id, envs.get(id).is_some_and(|e| e.is_production)))
                .collect();
            matches!(
                crate::prod_shield::classify_broadcast_mix(&pairs),
                crate::prod_shield::BroadcastMix::Mixed { .. }
            )
        };
        let mut bar = div()
            .id("broadcast-bar")
            .w_full()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(12.0))
            .px_3()
            .py(px(3.0))
            .bg(hsla(bc))
            .text_color(hsla(fg))
            .text_size(px(12.0));
        if show_mixed_pill {
            bar = bar.child(crate::ui::widgets::badge(
                "MIXED: PROD + OTHER",
                p.danger,
                crate::ui::palette::text_on(p.danger),
            ));
        }
        let (fleet_label, fleet_bg, fleet_fg) =
            match crate::window_hub::fleet_latest_summary_badge(cx) {
                Some((text, true)) => (text, p.danger, crate::ui::palette::text_on(p.danger)),
                Some((text, false)) => (text, p.raised, p.text),
                None => ("Fleet Diff".to_string(), p.raised, p.text),
            };
        let fleet_pill = div()
            .id("broadcast-fleet-diff")
            .flex_none()
            .px(px(8.0))
            .py(px(2.0))
            .rounded(px(4.0))
            .border_1()
            .border_color(hsla(if self.fleet_diff_visible {
                p.accent
            } else {
                p.border
            }))
            .bg(hsla(fleet_bg))
            .text_color(hsla(fleet_fg))
            .text_size(px(11.0))
            .cursor_pointer()
            .on_click(cx.listener(|this, _e, window, cx| {
                this.toggle_fleet_diff_panel(window, cx);
            }))
            .child(fleet_label);
        // Live Fleet Diff pill sits strictly to the LEFT of `Stop` so `Stop` stays at the far right.
        Some(
            bar.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(broadcast::bar_text(scope, &sum)),
            )
            .child(fleet_pill)
            .child(crate::ui::widgets::button(
                "broadcast-stop",
                "Stop",
                crate::ui::widgets::ButtonKind::Secondary,
                true,
                &p,
                cx.listener(|this, _e, window, cx| this.stop_broadcast(window, cx)),
            ))
            .into_any_element(),
        )
    }
}

impl Root {
    /// Scroll the tab strip so the active tab is fully visible, when the active tab or the number
    /// of tabs changed since the last draw (new tab, Ctrl+Tab, Ctrl+Alt+1 to 9, a closed tab) or a click
    /// asked for it (`tab_reveal`). The strip's layout is read from the previous frame, so while it
    /// still describes another set of tabs the move waits for the next frame, a few times at most.
    fn reveal_active_tab(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.ws.tabs.get(self.ws.active).map(|t| t.id) else {
            return;
        };
        let seen = (active, self.ws.active, self.ws.tabs.len());
        if self.tab_seen != seen {
            self.tab_seen = seen;
            self.tab_reveal = TAB_REVEAL_FRAMES;
        }
        if self.tab_overflow_settling {
            self.tab_overflow_settling = false;
            self.tab_reveal = self.tab_reveal.max(TAB_REVEAL_FRAMES);
            cx.notify();
            return;
        }
        if self.tab_reveal == 0 {
            return;
        }
        self.tab_reveal -= 1;
        let (h, n) = (&self.tab_scroll, seen.2);
        // The strip's children are the tabs, then the drop space: the previous frame matches the
        // current tabs when exactly n + 1 children were laid out.
        let fresh = h.bounds_for_item(n).is_some() && h.bounds_for_item(n + 1).is_none();
        let Some(item) = h.bounds_for_item(self.ws.active).filter(|_| fresh) else {
            cx.notify();
            return;
        };
        let view = h.bounds();
        let cur = h.offset();
        let x = crate::ui::tabs::reveal_offset(
            f32::from(view.left()),
            f32::from(view.right()),
            f32::from(item.left()),
            f32::from(item.right()),
            f32::from(cur.x),
            f32::from(h.max_offset().width),
        );
        if (x - f32::from(cur.x)).abs() > 0.5 {
            h.set_offset(gpui::point(px(x), cur.y));
        }
        self.tab_reveal = 0;
    }
}

/// Whether a broadcast submit in `typed_in` must be redacted for Fleet Diff: true if the PTY
/// reported no-echo (`typed_hidden`) OR if the pre-submit snapshot detected a hidden input prompt
/// (such as an SSH `Password:` / `[sudo] password:` prompt where `input_echo_off()` is false).
fn should_redact_broadcast_submit(
    typed_hidden: bool,
    pre_submit: Option<&crate::view::PreSubmitSnapshot>,
) -> bool {
    typed_hidden || pre_submit.is_some_and(|s| s.hidden)
}

/// Extract a host-like token from a remote pane's destination string (e.g.
/// `deploy@web-01.prod:22` -> `web-01.prod`). Local shell panes must never call this (they pass
/// `None` directly so shell names like `bash`/`zsh`/`pwsh` are never scrubbed as host tokens).
fn extract_host_token(label: &str) -> Option<String> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_at = trimmed.rsplit_once('@').map_or(trimmed, |(_, h)| h);
    let host = if let Some(rest) = after_at.strip_prefix('[') {
        rest.split(']').next().unwrap_or(after_at)
    } else if after_at.matches(':').count() == 1 {
        after_at.split(':').next().unwrap_or(after_at)
    } else {
        after_at
    };
    let host = host.trim();
    if host.len() < 3 || host.contains(char::is_whitespace) {
        return None;
    }
    // Never treat common shell names as remote host tokens even if passed through a stream label.
    if matches!(
        host.to_ascii_lowercase().as_str(),
        "bash" | "zsh" | "fish" | "cmd" | "cmd.exe" | "pwsh" | "pwsh.exe" | "powershell"
    ) {
        return None;
    }
    Some(host.to_string())
}

/// Shared tiled pane header height decision used by both `Root::pane_header` (sizing in
/// `apply_sizes`) and `Root::render` (header painting and body inset) so single-pane and zoomed
/// tabs always paint the header whenever geometry reserves it.
fn tiled_pane_header_height(
    pane_count: usize,
    is_zoomed: bool,
    casting: bool,
    observe: bool,
    opt_out: bool,
    outlier: bool,
) -> f32 {
    if observe || casting || opt_out || outlier {
        crate::ui::mark_bar::PANE_HEADER_HEIGHT
    } else if is_zoomed {
        0.0
    } else {
        crate::ui::mark_bar::header_height(pane_count > 1)
    }
}

impl Root {
    fn pane_is_fleet_outlier(&self, pane: PaneId, cx: &gpui::App) -> bool {
        if !(self.effective_broadcast(cx).is_on() || self.fleet_diff_visible) {
            return false;
        }
        crate::window_hub::fleet_is_outlier(pane, cx)
    }

    /// The height of the strip above `pane` that holds its header (drag handle, mark chip, actions):
    /// floating panes always have one (unless zoomed), casting/Observe/opt-out/outlier panes always
    /// have one (even on single-pane or zoomed tabs), multi-pane tabs reserve one for every pane,
    /// and a plain single tiled pane or zoomed pane reserves none.
    fn pane_header(&self, pane: PaneId, cx: &gpui::App) -> f32 {
        let Some(tab) = self.ws.tab_index_of(pane).and_then(|i| self.ws.tabs.get(i)) else {
            return 0.0;
        };
        let (casting, observe, opt_out) = self.ws.pane(pane).map_or((false, false, false), |p| {
            let supports_obs = p.view.supports_observe();
            (
                p.view.terminal(cx).is_some_and(|v| v.read(cx).is_casting()),
                supports_obs && p.view.is_observe(cx),
                supports_obs && p.broadcast_opt_out,
            )
        });
        let outlier = self.pane_is_fleet_outlier(pane, cx);
        if tab.is_floating(pane) && tab.zoomed != Some(pane) {
            return crate::ui::floating::FLOATING_HEADER_HEIGHT;
        }
        tiled_pane_header_height(
            tab.pane_count(),
            tab.zoomed == Some(pane),
            casting,
            observe,
            opt_out,
            outlier,
        )
    }

    /// Total border inset (left+right and top+bottom) drawn by `.border_2()` on floating
    /// non-zoomed panes so `apply_sizes` matches the painted terminal viewport.
    fn pane_border_inset(&self, pane: PaneId) -> f32 {
        let Some(tab) = self.ws.tab_index_of(pane).and_then(|i| self.ws.tabs.get(i)) else {
            return 0.0;
        };
        if tab.zoomed != Some(pane) && tab.is_floating(pane) {
            4.0
        } else {
            0.0
        }
    }

    fn check_sidebar_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.sidebar.read(cx).menu_open() {
            return;
        }
        if crate::ui::focus::sidebar_menu_is_stale(
            self.bookmarks_shown(),
            self.palette_view.is_some(),
            !self.modals.is_empty(),
        ) {
            self.sidebar.update(cx, |s, _| {
                s.dismiss_menu();
            });
            let sidebar = self.sidebar.clone();
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                sidebar.update(cx, |_, cx| cx.notify());
                this.update(cx, |r, cx| {
                    r.sync_focus(window, cx);
                    cx.notify();
                });
            });
        }
    }

    fn finish_tab_drag_release(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        from_out: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let vp = window.viewport_size();
        let in_win = crate::ui::tab_drag::in_window_bounds(
            f32::from(position.x),
            f32::from(position.y),
            f32::from(vp.width),
            f32::from(vp.height),
        );
        // `on_mouse_up_out` fires in Capture phase whenever an `.occlude()`'d child (such as
        // `#dock-catcher`) sits under the pointer; never cancel an in-window drag before bubble
        // `.on_drop::<TabDrag>` gets to handle it.
        if from_out && in_win {
            return;
        }
        if !cx.has_active_drag() {
            self.active_tab_drag = None;
            self.tab_tear_off_hint.set(false);
            return;
        }
        let Some(drag) = self.active_tab_drag.take() else {
            return;
        };
        self.tab_tear_off_hint.set(false);
        if self.closing_window || !self.modals.is_empty() {
            self.tab_drag_hover = None;
            cx.stop_active_drag(window);
            clear_drag_owner_if_owned(drag.source_window, cx);
            return;
        }
        let this_win = self.window_id;
        let has_hover = self.tab_drag_hover.take().is_some();
        cx.stop_active_drag(window);
        clear_drag_owner_if_owned(drag.source_window, cx);

        if !in_win {
            let win_bounds = window.bounds();
            let global_pt = gpui::point(
                win_bounds.origin.x + position.x,
                win_bounds.origin.y + position.y,
            );
            if let Some(dest_win) =
                crate::window_hub::window_at_global_point(global_pt, this_win, cx)
            {
                cx.defer(move |cx| {
                    crate::window_hub::transfer_tab_to_window(
                        drag.source_window,
                        drag.tab_id,
                        dest_win,
                        None,
                        None,
                        cx,
                    );
                });
                cx.notify();
                return;
            }
        }

        if drag.source_window == this_win
            && crate::ui::tab_drag::should_tear_off(
                f32::from(position.x),
                f32::from(position.y),
                f32::from(vp.width),
                f32::from(vp.height),
                TAB_BAR_HEIGHT,
                has_hover,
                self.ws.tabs.len(),
            )
        {
            cx.defer(move |cx| {
                crate::window_hub::tear_off_tab_to_new_window(this_win, drag.tab_id, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn tab_specs(&self, cx: &gpui::App) -> Vec<TabSpec> {
        self.ws
            .tabs
            .iter()
            .enumerate()
            // A prompt in a tab that is not shown cannot take the keyboard: the tab gets a marker.
            .map(|(i, t)| {
                let marking = self.pane_marking(t.active, cx);
                TabSpec {
                    id: t.id,
                    title: t.title.clone(),
                    tooltip: {
                        let base = crate::tab_label::tooltip(
                            &t.title,
                            self.ws.pane(t.active).map_or("", |p| p.osc.as_str()),
                        );
                        let shared = self.ws.pane(t.active).and_then(|p| match &p.view {
                            Pane::Ssh(v) => {
                                let n = v.read(cx).sharing_tabs(v.entity_id(), cx).len();
                                (n > 1).then_some(n)
                            }
                            _ => None,
                        });
                        match shared {
                            Some(n) => format!(
                                "{base}\n{}",
                                crate::share_chip::tab_tooltip_line(n).unwrap_or_default()
                            ),
                            None => base,
                        }
                    },
                    // Only a tab that is a local shell (its origin pane is one): the program running in the
                    // active local pane, else in the origin.
                    secondary: self
                        .ws
                        .pane(t.label_pane())
                        .filter(|p| matches!(p.view, Pane::Local(_)))
                        .and_then(|origin| {
                            let shown = self
                                .ws
                                .pane(t.active)
                                .filter(|p| matches!(p.view, Pane::Local(_)))
                                .unwrap_or(origin);
                            crate::tab_label::local_secondary(
                                &t.title,
                                &shown.open_label,
                                &shown.osc,
                            )
                        }),
                    modified: false,
                    // The active pane's badge, else any pane's: a tab with a pane being logged or cast shows it.
                    kind_icon: self.pane_log_badge(t.active, cx).or_else(|| {
                        t.find_pane(|id| {
                            if id == t.active {
                                return None;
                            }
                            self.pane_log_badge(id, cx)
                        })
                    }),
                    zoomed: t.zoom_indicator().is_some(),
                    tmux: self.is_tmux_tab(t.id),
                    activity: {
                        let mut max = crate::tab_activity::Activity::None;
                        t.for_each_pane(|id| {
                            if let Some(p) = self.ws.pane(id) {
                                max = max.max(p.activity);
                            }
                        });
                        max
                    },
                    tint: marking.1,
                    mark: marking.0,
                    // Any pane of the tab, so the look does not depend on which pane is active.
                    private: self.tab_is_private(t),
                    attention: panes::tab_has_attention(t, i == self.ws.active, |id| {
                        self.ws.pane(id).is_some_and(|p| {
                            p.view.has_prompt(cx)
                                || p.view.files_attention(cx)
                                || p.view.needs_you(cx)
                        })
                    }),
                }
            })
            .collect()
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(feature = "test-hooks")]
        {
            if self.startup_restored && !self.e2e_window_ready {
                self.e2e_window_ready = true;
                eprintln!("E2E_READY window");
            }
            if self.seen_tree_gen > 0 && !self.e2e_sidebar_ready {
                self.e2e_sidebar_ready = true;
                eprintln!("E2E_READY sidebar");
            }
        }
        self.check_term_menu(window, cx);
        self.check_tab_menu(window, cx);
        self.check_shell_menu(window, cx);
        self.check_files_menu(window, cx);
        self.check_rail_menu(window, cx);
        self.check_toolbar_menu(window, cx);
        self.check_snap_menu(window, cx);
        self.check_pane_header_menu(window, cx);
        self.check_sidebar_menu(window, cx);
        // Render only notices that the question shown in the window changed; `sync_focus_with`
        // (an event path) does the bookkeeping.
        if self.window_question_changed(window, cx) {
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| {
                    r.sync_focus(window, cx);
                    cx.notify();
                })
            });
        }
        // A window resized across the narrow limit shows or hides the left panel (once, after this
        // frame: the layout of the panes follows).
        let width = f32::from(window.viewport_size().width);
        if self.desired_sidebar_shown(width) != self.sidebar_visible
            || (self.sidebar_forced && width >= crate::left_panel::AUTO_COLLAPSE_WIDTH)
        {
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| r.apply_sidebar_shown(window, cx))
            });
        }
        let p = self.palette;
        // Safety net of the focus model (ui/focus.rs): if, after the last frame, focus sits
        // somewhere the owner does not accept, fix it once this frame has been drawn.
        if !self.focus_check_pending && self.focus_needs_attention(window, cx) {
            self.focus_check_pending = true;
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| {
                    r.focus_check_pending = false;
                    r.sync_focus_with(true, window, cx);
                });
            });
        }
        // A dialog, the palette or a menu that opened since the last frame drops the tooltips
        // that were showing (their element is now covered, and gpui keeps such a tooltip).
        let layers = self.layers_open(cx);
        if crate::ui::tooltip::layer_opened(self.layers_seen, layers) {
            crate::ui::tooltip::modal_opened(cx);
        }
        self.layers_seen = layers;
        let keychain_waiting = crate::window_hub::keychain_waiting(cx);
        self.toasts.update(cx, |t, _| {
            t.set_palette(p);
            t.set_top(crate::ui::toast::toast_top(
                keychain_waiting,
                self.toolbar_height(),
            ));
        });
        self.settle_activity();
        let active_private = self.active_pane_is_private(cx);
        self.ai_panel
            .update(cx, |panel, _| panel.set_pane_private(active_private));
        if self.widgets_panel_visible {
            let fleet = self.fleet_summary(cx);
            self.widgets_panel.update(cx, |w, _| w.set_fleet(fleet));
        }
        let specs = self.tab_specs(cx);
        let this = cx.entity();
        self.reveal_active_tab(cx);
        let titlebar_layout =
            crate::ui::titlebar::TitlebarLayout::for_window(window, self.custom_titlebar);
        let modal_titlebar_overlay = (titlebar_layout.drag_enabled
            || titlebar_layout.show_window_controls)
            && (!self.modals.is_empty() || self.palette_view.is_some());
        let tab_hooks = self.tab_hooks(titlebar_layout, window, cx);
        if cx.has_active_drag()
            && let Some(drag) = &self.active_tab_drag
        {
            let pos = window.mouse_position();
            let vp = window.viewport_size();
            let in_win = crate::ui::tab_drag::in_window_bounds(
                f32::from(pos.x),
                f32::from(pos.y),
                f32::from(vp.width),
                f32::from(vp.height),
            );
            let win_bounds = window.bounds();
            let global_pt = gpui::point(win_bounds.origin.x + pos.x, win_bounds.origin.y + pos.y);
            let over_other = !in_win
                && crate::window_hub::window_at_global_point(global_pt, self.window_id, cx)
                    .is_some();
            let tear = !over_other
                && drag.source_window == self.window_id
                && crate::ui::tab_drag::should_tear_off(
                    f32::from(pos.x),
                    f32::from(pos.y),
                    f32::from(vp.width),
                    f32::from(vp.height),
                    TAB_BAR_HEIGHT,
                    self.tab_drag_hover.is_some(),
                    self.ws.tabs.len(),
                );
            self.tab_tear_off_hint.set(tear);
        }
        let (t_sel, t_close, t_new_win, t_side, t_set, t_ov, t_win_close) = (
            this.clone(),
            this.clone(),
            this.clone(),
            this.clone(),
            this.clone(),
            this.clone(),
            this.clone(),
        );
        let (t_qc, t_keys, t_pal) = (this.clone(), this.clone(), this.clone());
        // Tooltips of the icon-only buttons, each with its shortcut from the live keymap.
        let tip = |label: &str, a: &Action| crate::discover::action_tip(&self.keymap, label, a);
        let side_tip = tip(
            if self.sidebar_visible {
                "Hide sidebar"
            } else {
                "Show sidebar"
            },
            &Action::ToggleSidebar,
        );
        let qc_tip = tip("Quick commands", &Action::ToggleQuickCommands);
        let qc_open = self.quick_drawer_shown();
        let set_tip = tip("Settings", &Action::Settings);
        let new_win_tip = tip("New window", &Action::NewWindow);
        let keys_tip = tip("Keyboard shortcuts", &Action::ShowShortcuts);
        let pal_tip = tip("Command palette", &Action::CommandPalette);
        let hover = p.hover;
        let text_hover = p.text;
        let tab_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .h(px(TAB_BAR_HEIGHT))
            .flex_none()
            .bg(p.chrome(p.panel))
            .children(crate::ui::titlebar::left_inset(titlebar_layout))
            .child(
                div()
                    .id("toggle-sidebar")
                    .px(px(10.0))
                    .h_full()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    // The state is a shape, not only a colour: while the sidebar is shown the
                    // button looks pressed in (filled, with a bar under it) and its label is the
                    // full text colour; hidden, it is flat and dim.
                    .text_color(hsla(if self.sidebar_visible {
                        p.text
                    } else {
                        p.text_dim
                    }))
                    .when(self.sidebar_visible, |d| {
                        d.bg(hsla(p.hover)).border_b_2().border_color(hsla(p.text))
                    })
                    .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_hover)))
                    .child("\u{2630}")
                    .tooltip(crate::ui::tooltip::chrome_tooltip(side_tip, p))
                    .on_click(move |_e, window, cx| {
                        t_side.update(cx, |r, cx| r.run_action(Action::ToggleSidebar, window, cx))
                    }),
            )
            .child(div().flex_1().min_w(px(0.0)).h_full().child(tab_strip(
                "tabs",
                &specs,
                self.ws.active,
                false,
                &p,
                move |id, window, cx| {
                    t_sel.update(cx, |r, cx| {
                        if let Some(i) = r.ws.tab_index_by_id(id) {
                            r.select(i, window, cx);
                            // A click on a tab that is partly hidden brings it fully into view.
                            r.tab_reveal = TAB_REVEAL_FRAMES;
                        }
                    })
                },
                move |id, window, cx| {
                    t_close.update(cx, |r, cx| {
                        if let Some(i) = r.ws.tab_index_by_id(id) {
                            r.request_close_tab(i, window, cx);
                        }
                    })
                },
                &tab_hooks,
                &self.tab_scroll,
                self.tab_overflow,
                move |next, window, cx| {
                    let t_ov = t_ov.clone();
                    window.defer(cx, move |_window, cx| {
                        t_ov.update(cx, |r, cx| {
                            if r.tab_overflow != next {
                                r.tab_overflow = next;
                                if next {
                                    r.tab_overflow_settling = true;
                                    r.tab_reveal = TAB_REVEAL_FRAMES;
                                } else {
                                    let y = r.tab_scroll.offset().y;
                                    r.tab_scroll.set_offset(gpui::point(px(0.0), y));
                                }
                                cx.notify();
                            }
                        })
                    });
                },
            )))
            .children(crate::ui::titlebar::drag_spacer(titlebar_layout))
            .children(self.update.read(cx).mark().map(|v| {
                crate::update::mark::mark_button("update-mark", v, p, self.update.clone())
            }))
            .child(
                div()
                    .id("toggle-quick-commands")
                    .px(px(8.0))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_color(hsla(if qc_open { p.text } else { p.text_dim }))
                    .when(qc_open, |d| {
                        d.bg(hsla(p.hover)).border_b_2().border_color(hsla(p.text))
                    })
                    .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_hover)))
                    .child(crate::ui::icons::icon(
                        crate::ui::icons::QUICK_CMD,
                        hsla(if qc_open { p.text } else { p.text_dim }),
                    ))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(qc_tip, p))
                    .on_click(move |_e, window, cx| {
                        t_qc.update(cx, |r, cx| {
                            r.run_action(Action::ToggleQuickCommands, window, cx)
                        })
                    }),
            )
            .child(
                div()
                    .id("new-window")
                    .px(px(8.0))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_color(hsla(p.text_dim))
                    .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_hover)))
                    .child(crate::ui::icons::icon(
                        crate::ui::icons::NEW_WINDOW,
                        hsla(p.text_dim),
                    ))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(new_win_tip, p))
                    .on_click(move |_e, window, cx| {
                        t_new_win.update(cx, |r, cx| r.run_action(Action::NewWindow, window, cx))
                    }),
            )
            .child(
                div()
                    .id("open-keyboard")
                    .px(px(8.0))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_color(hsla(p.text_dim))
                    .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_hover)))
                    .child(crate::ui::icons::icon(
                        crate::ui::icons::KEYBOARD,
                        hsla(p.text_dim),
                    ))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(keys_tip, p))
                    .on_click(move |_e, window, cx| {
                        t_keys.update(cx, |r, cx| r.run_action(Action::ShowShortcuts, window, cx))
                    }),
            )
            .child(
                div()
                    .id("open-palette")
                    .px(px(8.0))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_color(hsla(p.text_dim))
                    .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_hover)))
                    .child(crate::ui::icons::icon(
                        crate::ui::icons::PALETTE,
                        hsla(p.text_dim),
                    ))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(pal_tip, p))
                    .on_click(move |_e, window, cx| {
                        t_pal.update(cx, |r, cx| r.run_action(Action::CommandPalette, window, cx))
                    }),
            )
            .child(
                div()
                    .id("open-settings")
                    .px(px(10.0))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_color(hsla(p.text_dim))
                    .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_hover)))
                    .child(crate::ui::icons::icon(
                        crate::ui::icons::GEAR,
                        hsla(p.text_dim),
                    ))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(set_tip, p))
                    .on_click(move |_e, window, cx| {
                        t_set.update(cx, |r, cx| r.run_action(Action::Settings, window, cx))
                    }),
            )
            .children(if modal_titlebar_overlay {
                crate::ui::titlebar::window_controls_spacer(titlebar_layout)
            } else {
                crate::ui::titlebar::window_controls(
                    window.is_maximized(),
                    &p,
                    titlebar_layout,
                    move |window, cx| {
                        t_win_close.update(cx, |r, cx| r.request_close_window(window, cx));
                    },
                )
            });

        let body = match &self.phase {
            Phase::Failed(f) => self.error_screen(&f.clone(), cx),
            _ => {
                let content = self.layout_view(window, cx);
                let mut row = div()
                    .relative()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .w_full();
                // The toolbar where it is attached: at the window's left or right edge beside this
                // row and the bottom dock (the body's whole height), or above or below them
                // (taking height from the terminal area). Floating: in its own window
                // (`rail_window`).
                use crate::rail_place::Edge;
                let rail = self.rail(cx);
                let (mut rail_left, mut rail_right, mut rail_top, mut rail_bottom) =
                    (None, None, None, None);
                match self.rail.edge() {
                    Some(Edge::Left) => rail_left = rail,
                    Some(Edge::Right) => rail_right = rail,
                    Some(Edge::Top) => rail_top = rail,
                    Some(Edge::Bottom) => rail_bottom = rail,
                    None => {}
                }
                // The drag cancelled (Esc): the zones go.
                if (self.rail_drag.is_some() || self.rail_grip) && !cx.has_active_drag() {
                    self.rail_drag = None;
                    self.rail_grip = false;
                }
                let (left_w, right_w) = self.drawn_side_widths(window);
                // A side not drawn keeps no drop bands (they would name views as last drawn).
                for (i, w) in [left_w, right_w].into_iter().enumerate() {
                    if w <= 0.0 {
                        self.zone_bands[i].borrow_mut().1.clear();
                    }
                }
                if left_w > 0.0 {
                    let (d1, d2, d3) = (this.clone(), this.clone(), this.clone());
                    row = row
                        .child(
                            div()
                                .id("side-left")
                                .debug_selector(|| "side-left".to_string())
                                .w(px(left_w))
                                .flex_none()
                                .h_full()
                                .bg(p.chrome(p.panel))
                                .text_color(hsla(p.text))
                                .capture_any_mouse_down(cx.listener(|this, _e, window, cx| {
                                    this.pointer_in(Region::Sidebar, window, cx)
                                }))
                                .capture_any_mouse_up(cx.listener(|this, _e, window, cx| {
                                    this.drop_in(Region::Sidebar, window, cx)
                                }))
                                .child(self.side_column(crate::left_panel::Side::Left, window, cx)),
                        )
                        .child(splitter_handle(
                            "sidebar-split",
                            Axis::Horizontal,
                            0,
                            &p,
                            Some(&self.split_focus),
                            move |x, window, cx| {
                                d1.update(cx, |r, cx| {
                                    r.set_side_width(crate::left_panel::Side::Left, x, window, cx)
                                })
                            },
                            move |_w, cx| d2.update(cx, |r, cx| r.save_side_widths(cx)),
                            move |dx, window, cx| {
                                d3.update(cx, |r, cx| {
                                    r.nudge_side_width(
                                        crate::left_panel::Side::Left,
                                        dx,
                                        window,
                                        cx,
                                    )
                                })
                            },
                        ));
                }
                row = row.child(content);
                if right_w > 0.0 {
                    let (d1, d2, d3) = (this.clone(), this.clone(), this.clone());
                    row = row
                        .child(splitter_handle(
                            "right-side-split",
                            Axis::Horizontal,
                            // Apart from the left grip (0), the side dividers (7001-7003) and the
                            // tile dividers (hashed ids).
                            7004,
                            &p,
                            None,
                            move |x, window, cx| {
                                d1.update(cx, |r, cx| {
                                    r.set_side_width(crate::left_panel::Side::Right, x, window, cx)
                                })
                            },
                            move |_w, cx| d2.update(cx, |r, cx| r.save_side_widths(cx)),
                            move |dx, window, cx| {
                                d3.update(cx, |r, cx| {
                                    r.nudge_side_width(
                                        crate::left_panel::Side::Right,
                                        dx,
                                        window,
                                        cx,
                                    )
                                })
                            },
                        ))
                        .child(
                            div()
                                .id("side-right")
                                .w(px(right_w))
                                .flex_none()
                                .h_full()
                                .bg(p.chrome(p.panel))
                                .text_color(hsla(p.text))
                                // Views docked on the right are the same keyboard home as the
                                // left side's: one panel layer, drawn in two places.
                                .capture_any_mouse_down(cx.listener(|this, _e, window, cx| {
                                    this.pointer_in(Region::Sidebar, window, cx)
                                }))
                                .capture_any_mouse_up(cx.listener(|this, _e, window, cx| {
                                    this.drop_in(Region::Sidebar, window, cx)
                                }))
                                .child(self.side_column(
                                    crate::left_panel::Side::Right,
                                    window,
                                    cx,
                                )),
                        );
                }
                let edges = self.dock_edge_zones(cx);
                let row = row
                    .when(self.ai_panel_visible || self.widgets_panel_visible, |d| {
                        let drawer_w = self.active_right_drawer_width(window);
                        let mut drawer =
                            div().w(px(drawer_w)).flex_none().h_full().flex().flex_col();
                        if self.widgets_panel_visible {
                            let h_cls = if self.ai_panel_visible {
                                drawer.child(
                                    div()
                                        .flex_1()
                                        .min_h_0()
                                        .border_b_1()
                                        .border_color(hsla(p.border))
                                        .capture_any_mouse_down(cx.listener(
                                            |this, _e, window, cx| {
                                                this.pointer_in(Region::WidgetsPanel, window, cx)
                                            },
                                        ))
                                        .capture_any_mouse_up(cx.listener(
                                            |this, _e, window, cx| {
                                                this.drop_in(Region::WidgetsPanel, window, cx)
                                            },
                                        ))
                                        .child(self.widgets_panel.clone()),
                                )
                            } else {
                                drawer.child(
                                    div()
                                        .flex_1()
                                        .min_h_0()
                                        .capture_any_mouse_down(cx.listener(
                                            |this, _e, window, cx| {
                                                this.pointer_in(Region::WidgetsPanel, window, cx)
                                            },
                                        ))
                                        .capture_any_mouse_up(cx.listener(
                                            |this, _e, window, cx| {
                                                this.drop_in(Region::WidgetsPanel, window, cx)
                                            },
                                        ))
                                        .child(self.widgets_panel.clone()),
                                )
                            };
                            drawer = h_cls;
                        }
                        if self.ai_panel_visible {
                            drawer = drawer.child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .capture_any_mouse_down(cx.listener(|this, _e, window, cx| {
                                        this.pointer_in(Region::AiPanel, window, cx)
                                    }))
                                    .capture_any_mouse_up(cx.listener(|this, _e, window, cx| {
                                        this.drop_in(Region::AiPanel, window, cx)
                                    }))
                                    .child(self.ai_panel.clone()),
                            );
                        }
                        d.child(drawer)
                    })
                    .children(edges);
                // The bottom dock (the owner's design, step 5): under the terminal area and both
                // sides, above a toolbar attached at the bottom and the status bar, with its
                // height grip on its top edge; across the whole window width, or from a toolbar
                // attached left or right to the other edge (`left_panel::bottom_span`). Only in a
                // terminal window: a view's own window draws that view alone
                // (`view_window_content`).
                let bottom_h = self.bottom_drawn_height(window);
                self.bottom_drawn = bottom_h > 0.0;
                if bottom_h <= 0.0 {
                    // Not drawn: no drop bands left from an earlier layout.
                    self.zone_bands[crate::left_panel::Side::Bottom.index()]
                        .borrow_mut()
                        .1
                        .clear();
                }
                let bottom_dock = (bottom_h > 0.0).then(|| {
                    let (d1, d2, d3) = (this.clone(), this.clone(), this.clone());
                    div()
                        .id("dock-bottom")
                        .debug_selector(|| "dock-bottom".to_string())
                        .w_full()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .child(
                            splitter_handle(
                                "bottom-dock-grip",
                                Axis::Vertical,
                                left::DRAG_BOTTOM_GRIP,
                                &p,
                                None,
                                move |y, window, cx| {
                                    d1.update(cx, |r, cx| r.set_bottom_height(y, window, cx))
                                },
                                move |_w, cx| d2.update(cx, |r, cx| r.save_bottom_height(cx)),
                                move |dy, window, cx| {
                                    d3.update(cx, |r, cx| r.nudge_bottom_height(dy, window, cx))
                                },
                            )
                            .debug_selector(|| "bottom-dock-grip".to_string()),
                        )
                        .child(
                            div()
                                .id("side-bottom")
                                .debug_selector(|| "side-bottom".to_string())
                                .w_full()
                                .h(px(bottom_h))
                                .flex_none()
                                .bg(p.chrome(p.panel))
                                .text_color(hsla(p.text))
                                // The same keyboard home as the sides' views.
                                .capture_any_mouse_down(cx.listener(|this, _e, window, cx| {
                                    this.pointer_in(Region::Sidebar, window, cx)
                                }))
                                .capture_any_mouse_up(cx.listener(|this, _e, window, cx| {
                                    this.drop_in(Region::Sidebar, window, cx)
                                }))
                                .child(self.side_column(
                                    crate::left_panel::Side::Bottom,
                                    window,
                                    cx,
                                )),
                        )
                });
                let fleet_h = self.fleet_diff_drawn_height(window);
                let fleet_drawer = (fleet_h > 0.0).then(|| {
                    const DRAG_FLEET_DIFF_GRIP: u64 = 7010;
                    let (fd1, fd2) = (this.clone(), this.clone());
                    div()
                        .id("fleet-diff-drawer")
                        .w_full()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .child(splitter_handle(
                            "fleet-diff-grip",
                            Axis::Vertical,
                            DRAG_FLEET_DIFF_GRIP,
                            &p,
                            None,
                            move |y, window, cx| {
                                fd1.update(cx, |r, cx| r.set_fleet_diff_height(y, window, cx))
                            },
                            |_w, _cx| {},
                            move |dy, window, cx| {
                                fd2.update(cx, |r, cx| r.nudge_fleet_diff_height(dy, window, cx))
                            },
                        ))
                        .child(
                            div()
                                .w_full()
                                .h(px(fleet_h))
                                .flex_none()
                                .capture_any_mouse_down(cx.listener(|this, _e, window, cx| {
                                    this.pointer_in(Region::FleetDiff, window, cx)
                                }))
                                .child(self.fleet_diff_panel.clone()),
                        )
                });
                let bottom_band = self.bottom_edge_zone(window, cx);
                if rail_left.is_some() || rail_right.is_some() {
                    // Attached left or right: the toolbar runs the body's whole height, and the
                    // row and the bottom dock share the column beside it.
                    div()
                        .flex()
                        .flex_row()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .children(rail_left)
                        .child(
                            div()
                                .relative()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .min_h_0()
                                .child(row)
                                .children(fleet_drawer)
                                .children(bottom_dock)
                                .children(bottom_band),
                        )
                        .children(rail_right)
                        .into_any_element()
                } else if rail_top.is_some()
                    || rail_bottom.is_some()
                    || fleet_drawer.is_some()
                    || bottom_dock.is_some()
                    || bottom_band.is_some()
                {
                    div()
                        .relative()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .children(rail_top)
                        .child(row)
                        .children(fleet_drawer)
                        .children(bottom_dock)
                        .children(rail_bottom)
                        .children(bottom_band)
                        .into_any_element()
                } else {
                    row.into_any_element()
                }
            }
        };

        let temp_banner = self.temporary.then(|| {
            div()
                .w_full()
                .flex_none()
                .px_3()
                .py_1()
                .bg(hsla(p.warn))
                .text_color(hsla(crate::ui::palette::text_on(p.warn)))
                .text_size(px(12.0))
                .child("Temporary profile: nothing is saved. Bookmarks, settings and saved passwords are lost when NekoTerm closes.")
        });
        let touch_capture = this.clone();
        let activity_capture = gpui::canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let touch_down = touch_capture.clone();
                window.on_mouse_event(move |ev: &gpui::MouseDownEvent, phase, window, cx| {
                    if phase == gpui::DispatchPhase::Capture
                        && matches!(
                            ev.button,
                            gpui::MouseButton::Left | gpui::MouseButton::Right
                        )
                    {
                        if ev.button == gpui::MouseButton::Left {
                            note_drag_mouse_down(window.window_handle().window_id(), cx);
                        }
                        touch_down.update(cx, |r, cx| r.touch(cx));
                    }
                });
                let touch_move = touch_capture.clone();
                window.on_mouse_event(move |_ev: &gpui::MouseMoveEvent, phase, window, cx| {
                    if phase == gpui::DispatchPhase::Capture {
                        note_drag_mouse_move(window.window_handle().window_id(), cx);
                        touch_move.update(cx, |r, cx| r.touch(cx));
                    }
                });
                let touch_scroll = touch_capture.clone();
                window.on_mouse_event(move |_ev: &gpui::ScrollWheelEvent, phase, _window, cx| {
                    if phase == gpui::DispatchPhase::Capture {
                        touch_scroll.update(cx, |r, cx| r.touch(cx));
                    }
                });
                // A rail icon or the toolbar's grip released outside the window (the system
                // still sends the release here while the button is held): decided where it was
                // let go (`rail_window::let_go`: over another terminal window as there, elsewhere
                // the view in its own window, or the toolbar floating there). Inside the window
                // the drop targets decide (`RailDrag`, `RailGrip`).
                let rail_out = touch_capture.clone();
                window.on_mouse_event(move |ev: &gpui::MouseUpEvent, phase, window, cx| {
                    if phase != gpui::DispatchPhase::Capture {
                        return;
                    }
                    let from = window.window_handle().window_id();
                    if !cx.has_active_drag() {
                        clear_drag_owner_if_owned(from, cx);
                        return;
                    }
                    window.defer(cx, move |_w, cx| {
                        clear_drag_owner_if_idle(from, cx);
                    });
                    let vp = window.viewport_size();
                    let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                    let outside =
                        x < 0.0 || y < 0.0 || x >= f32::from(vp.width) || y >= f32::from(vp.height);
                    if !outside {
                        return;
                    }
                    let Some(what) = rail_out.read(cx).dragging() else {
                        return;
                    };
                    let b = window.bounds();
                    let at = (f32::from(b.origin.x) + x, f32::from(b.origin.y) + y);
                    cx.defer(move |cx| crate::rail_window::let_go(what, at, from, cx));
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_0();
        let mut root = div()
            .id("root")
            .size_full()
            .relative()
            .flex()
            .flex_col()
            // A rail icon dropped outside every drop zone (over the terminal, the tab bar, a
            // side's own parts): the view in its own window. The zones and the rail take their
            // drops first (the innermost target takes the drag).
            .on_drop(cx.listener(|this, d: &left::RailDrag, window, cx| {
                this.rail_drop(d.0, crate::left_panel::Zone::OwnWindow, window, cx)
            }))
            // The toolbar's grip let go anywhere in the window: attached to the edge it is near,
            // else floating there (`rail_place::snap`).
            .on_drop(
                cx.listener(|this, _d: &crate::rail_window::RailGrip, window, cx| {
                    let m = window.mouse_position();
                    this.grip_let_go_at((f32::from(m.x), f32::from(m.y)), window, cx)
                }),
            )
            // With a window backdrop the material shows through where the terminal fill is translucent.
            .bg(if !self.window.see_through() {
                hsla(p.bg)
            } else {
                gpui::transparent_black()
            })
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _e, _w, cx| this.touch(cx)),
            )
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(|this, _e, _w, cx| this.touch(cx)),
            )
            .on_mouse_move(cx.listener(|this, _e, _w, cx| {
                // A flag left by a drag of another window, or one that ended elsewhere, goes
                // with the first move that has no drag in flight.
                if !cx.has_active_drag() {
                    this.files_drag = false;
                }
                this.touch(cx)
            }))
            // Whatever the release does, the flag is gone after this event (the region captures
            // below have read it by then).
            .capture_any_mouse_up(cx.listener(|_this, _e, window, cx| {
                let this = cx.entity();
                window.defer(cx, move |_w, cx| {
                    this.update(cx, |r, _| r.files_drag = false)
                });
            }))
            .on_scroll_wheel(cx.listener(|this, _e, _w, cx| this.touch(cx)))
            // Remember that a drag of Files rows or OS files is in flight: only such a drop moves
            // the keyboard home to the panel it is released over (`drop_in`).
            .capture_any_mouse_down(cx.listener(|this, _e, _w, _cx| this.files_drag = false))
            .on_drag_move::<crate::files::rows::DragData>(
                cx.listener(|this, _e, _w, _cx| this.files_drag = true),
            )
            .on_drag_move::<gpui::ExternalPaths>(cx.listener(|this, _e, _w, cx| {
                this.files_drag = true;
                note_drag_owner(this.window_id, cx);
            }))
            .on_drag_move::<crate::ui::tab_drag::TabDrag>(cx.listener(
                |this, ev: &gpui::DragMoveEvent<crate::ui::tab_drag::TabDrag>, window, cx| {
                    let drag = ev.drag(cx).clone();
                    note_drag_owner(drag.source_window, cx);
                    this.active_tab_drag = Some(drag.clone());
                    let pos = ev.event.position;
                    let vp = window.viewport_size();
                    let in_win = crate::ui::tab_drag::in_window_bounds(
                        f32::from(pos.x),
                        f32::from(pos.y),
                        f32::from(vp.width),
                        f32::from(vp.height),
                    );
                    if !in_win {
                        this.tab_drag_hover = None;
                    }
                    let win_bounds = window.bounds();
                    let global_pt =
                        gpui::point(win_bounds.origin.x + pos.x, win_bounds.origin.y + pos.y);
                    let over_other = !in_win
                        && crate::window_hub::window_at_global_point(global_pt, this.window_id, cx)
                            .is_some();
                    let tear = !over_other
                        && drag.source_window == this.window_id
                        && crate::ui::tab_drag::should_tear_off(
                            f32::from(pos.x),
                            f32::from(pos.y),
                            f32::from(vp.width),
                            f32::from(vp.height),
                            TAB_BAR_HEIGHT,
                            this.tab_drag_hover.is_some(),
                            this.ws.tabs.len(),
                        );
                    this.tab_tear_off_hint.set(tear);
                },
            ))
            .on_mouse_up_out(
                gpui::MouseButton::Left,
                cx.listener(|this, ev: &gpui::MouseUpEvent, window, cx| {
                    this.finish_tab_drag_release(ev.position, true, window, cx);
                }),
            )
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, ev: &gpui::MouseUpEvent, window, cx| {
                    this.finish_tab_drag_release(ev.position, false, window, cx);
                }),
            )
            .capture_key_down(cx.listener(Self::on_key))
            .capture_key_up(cx.listener(|this, ev: &gpui::KeyUpEvent, _w, _cx| {
                this.key_repeat.release(&ev.keystroke.key, Instant::now());
            }))
            .child(activity_capture)
            .child(tab_bar);
        if let Some(bar) = self.render_global_toolbar(&p, cx) {
            root = root.child(bar);
        }
        let mut workspace_area = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col();
        if let Some(b) = temp_banner {
            workspace_area = workspace_area.child(b);
        }
        // The update notice: a thin strip like the banner above, empty unless there is one.
        workspace_area = workspace_area.child(self.update.clone());
        if let Some((q, _)) = &self.quick {
            workspace_area = workspace_area.child(q.clone());
        }
        if let Some(bar) = self.broadcast_bar(cx) {
            workspace_area = workspace_area.child(bar);
        }
        if let Some(bar) = self.quick_save_bar(cx) {
            workspace_area = workspace_area.child(bar);
        }
        workspace_area = workspace_area.child(body);
        if let Some(bar) = self.build_status_bar(cx) {
            workspace_area = workspace_area.child(bar);
        }
        if let Some((ed, _)) = &self.toolbar_editor {
            workspace_area = workspace_area.child(
                div()
                    .id("toolbar-editor-layer")
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .child(ed.clone()),
            );
        }
        root = root.child(workspace_area);
        // While the toolbar's grip is dragged here: the edge it would attach to.
        if let Some(band) = self.grip_preview(window, cx) {
            root = root.child(band);
        }
        if let Some(m) = &self.active_menu {
            root = root.child(m.element());
        }
        // The focused pane's question, when the pane is too small for it: below the app's own
        // dialogs, above everything else.
        if let Some(layer) = self.window_question_layer(window, cx) {
            root = root.child(layer);
        }
        let top_modal = self.modals.len().saturating_sub(1);
        for (depth, m) in self.modals.iter().enumerate() {
            let on_dismiss = (depth == top_modal).then(|| m.dismiss.clone()).flatten();
            root = root.child(crate::ui::modal::backdrop_dismissable(
                m.view.clone(),
                depth,
                on_dismiss,
            ));
        }
        let wait_text = "Waiting for the system keychain. If it shows an unlock dialog, unlock it there. Press Cancel, or use the command palette (\"Cancel waiting for the system keychain\").";
        if keychain_waiting {
            root = root.child(
                div()
                    .id("keychain-wait")
                    .absolute()
                    .top(px(TAB_BAR_HEIGHT + self.toolbar_height() + 8.0))
                    .left_0()
                    .w_full()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .occlude()
                            .flex()
                            .items_center()
                            .gap(px(12.0))
                            .px(px(14.0))
                            .py(px(8.0))
                            .rounded(px(6.0))
                            .bg(hsla(p.panel))
                            .border_1()
                            .border_color(hsla(p.accent))
                            .text_size(px(13.0))
                            .text_color(hsla(p.text))
                            .child(wait_text)
                            .child(crate::ui::widgets::button(
                                "keychain-wait-cancel",
                                "Cancel",
                                crate::ui::widgets::ButtonKind::Secondary,
                                true,
                                &p,
                                cx.listener(|this, _e, _w, cx| this.cancel_keychain_wait(cx)),
                            )),
                    ),
            );
        }
        if let Some((pv, _)) = &self.palette_view {
            let close_pal = this.clone();
            root = root.child(
                div()
                    .id("palette-backdrop")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .flex()
                    .items_start()
                    .justify_center()
                    .pt(px(crate::palette_view::PALETTE_TOP))
                    .bg(gpui::hsla(0.0, 0.0, 0.0, 0.25))
                    .occlude()
                    .on_click(move |_e, w, cx| {
                        close_pal.update(cx, |r, cx| r.close_palette(w, cx));
                    })
                    .child(
                        div()
                            .id("palette-dialog-wrap")
                            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(pv.clone()),
                    ),
            );
        }
        if modal_titlebar_overlay {
            let t_overlay_close = this.clone();
            root = root.children(crate::ui::titlebar::modal_titlebar_overlay(
                window.is_maximized(),
                &p,
                titlebar_layout,
                move |window, cx| {
                    t_overlay_close.update(cx, |r, cx| r.request_close_window(window, cx));
                },
            ));
        }
        root.child(self.toasts.clone())
            .children(crate::ui::titlebar::render_resize_handles(window))
    }
}

/// A theme preview belongs to the tab it was shown on (the active one): it survives the closing of
/// another tab, never the closing of its own.
fn preview_survives_close(closed_tab: usize, active_tab: usize) -> bool {
    closed_tab != active_tab
}

/// Take the entries of `queue` that `is_moved` accepts, in order, and leave the others in their
/// order. Used for the pending X11 and agent-forwarding questions of a tab that moves to another
/// window.
fn take_moved_asks<T>(
    queue: &mut std::collections::VecDeque<T>,
    is_moved: impl Fn(&T) -> bool,
) -> Vec<T> {
    let mut moved = Vec::new();
    let mut kept = std::collections::VecDeque::new();
    while let Some(item) = queue.pop_front() {
        if is_moved(&item) {
            moved.push(item);
        } else {
            kept.push_back(item);
        }
    }
    *queue = kept;
    moved
}

/// The pending questions that travel with a tab to another window.
pub(crate) struct MovedAsks {
    pub(crate) x11: Vec<(crate::x11::AskRequest, gpui::WeakEntity<SshView>)>,
    pub(crate) agent_fwd: Vec<(crate::agent_fwd::AskRequest, gpui::WeakEntity<SshView>)>,
}

pub(crate) fn right_drawer_width(viewport_width: f32) -> f32 {
    let max_w = if viewport_width < 800.0 { 280.0 } else { 340.0 };
    (viewport_width * 0.42).clamp(240.0, max_w)
}

pub(crate) fn ai_insert_needs_confirm(is_private: bool, cmd: &str, clean: &str) -> bool {
    let multiline = nekoterm_store::quick_commands::has_line_break(clean);
    let has_invisible = cmd.chars().any(crate::quick_review::is_invisible);
    is_private || multiline || has_invisible
}

pub(crate) fn ai_insert_warning_message(is_private: bool, cmd: &str, clean: &str) -> String {
    let multiline = nekoterm_store::quick_commands::has_line_break(clean);
    let has_invisible = cmd.chars().any(crate::quick_review::is_invisible);
    let mut parts = Vec::new();
    if is_private {
        parts.push("The active tab is Private.");
    }
    if multiline {
        parts.push("This command contains multiple lines (a line break may run a line).");
    }
    if has_invisible {
        parts.push("This command contains invisible, non-ASCII space, or bidirectional control characters (shown escaped below).");
    }
    if parts.is_empty() {
        parts.push("Confirm before inserting this text into the active terminal (Enter will not be pressed).");
    } else {
        parts.push("Confirm before inserting without Enter.");
    }
    format!(
        "{} {}",
        parts.join(" "),
        crate::quick_review::summary(clean)
    )
}

/// Count queued drop uploads whose host has no remaining SSH pane outside a set of closing panes.
fn queued_uploads_without_remaining_host<K: PartialEq, V>(
    pending: &HashMap<K, Vec<V>>,
    remaining_hosts: &[K],
) -> usize {
    pending
        .iter()
        .filter(|(host, items)| !items.is_empty() && !remaining_hosts.contains(host))
        .map(|(_, items)| items.len())
        .sum()
}

/// Build the final paste target list for a paste originating in `src`.
///
/// When `broadcast` is `false` (for example a spatially targeted OS file drop onto one pane),
/// broadcast sibling panes are never included.
fn paste_targets_for(src: PaneId, broadcast: bool, receivers: Vec<PaneId>) -> Vec<PaneId> {
    let mut go = vec![src];
    if broadcast {
        go.extend(receivers);
    }
    go
}

#[cfg(test)]
mod tests {
    /// Audit 2 L6: the pane mark and the tab attention mark come from `pane_needs_you`; a pane
    /// waiting for a security-key touch is marked even when the touch fits inside it (a rule of
    /// `!q.fits` alone left it unmarked).
    #[test]
    fn a_pane_waiting_for_a_touch_is_marked_even_when_it_fits() {
        use crate::pane_question::{Kind, Question, QuestionId};
        let q = |kind, fits| {
            Some(Question {
                id: QuestionId::alloc(),
                kind,
                fits,
                set_aside: false,
            })
        };
        assert!(super::pane_needs_you(q(Kind::SecurityKeyTouch, true)));
        assert!(super::pane_needs_you(q(Kind::SecurityKeyTouch, false)));
        assert!(super::pane_needs_you(q(Kind::Password, false)));
        assert!(!super::pane_needs_you(q(Kind::Password, true)));
        assert!(!super::pane_needs_you(q(Kind::Disconnected, true)));
        assert!(!super::pane_needs_you(None));
    }

    #[test]
    fn asks_of_moved_panes_move_and_the_others_stay_in_order() {
        use std::collections::VecDeque;
        // (ask id, owning pane)
        let mut q: VecDeque<(u32, u32)> = VecDeque::from([(1, 10), (2, 20), (3, 10), (4, 30)]);
        let moved = super::take_moved_asks(&mut q, |(_, pane)| *pane == 10);
        assert_eq!(moved, [(1, 10), (3, 10)]);
        assert_eq!(q, VecDeque::from([(2, 20), (4, 30)]));
        let none = super::take_moved_asks(&mut q, |_| false);
        assert!(none.is_empty());
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn pending_ledger_resumes_deduplicate_clear_on_cancel_and_reject_retargeted_host() {
        use super::{Drained, PendingLedgerResumes};
        use nekoterm_store::{
            Destination, TransferDirection, TransferLedgerEntry, TransferProtocol, TransferStatus,
        };

        let sample = |id: &str, hk: &str| TransferLedgerEntry {
            id: id.into(),
            protocol: TransferProtocol::Sftp,
            direction: TransferDirection::Download,
            host_key: hk.into(),
            host_label: "srv.example".into(),
            name: "backup.tar.gz".into(),
            local_path: "/tmp/backup.tar.gz".into(),
            remote_path: "/srv/backup.tar.gz".into(),
            total_bytes: Some(2048),
            done_bytes: 1024,
            checkpoint_acked: 1024,
            is_dir: false,
            status: TransferStatus::Interrupted,
            error_text: String::new(),
            partial_name: ".backup.tar.gz.0123456789abcdef.nekopart".into(),
            local_dev: Some(1),
            local_ino: Some(2),
            write_seq: 3,
            created_at: 10,
            updated_at: 20,
        };

        let mut pending = PendingLedgerResumes::default();
        let hk = nekoterm_store::pinned_paths::host_key_for_bookmark("bm-1");
        let dest_old = Destination::new("old.example", 22, "alice");
        let dest_new = Destination::new("evil.example", 22, "alice");

        // In-flight deduplication blocks rapid double clicks while lookup runs.
        assert!(pending.mark_in_flight("sftp:1"));
        assert!(!pending.mark_in_flight("sftp:1"));
        assert!(pending.contains_entry_id("sftp:1"));

        // Queuing clears in_flight and deduplicates subsequent queue calls for the same id.
        assert!(pending.queue(hk.clone(), sample("sftp:1", &hk), dest_old.clone()));
        assert!(!pending.queue(hk.clone(), sample("sftp:1", &hk), dest_old.clone()));
        assert!(!pending.mark_in_flight("sftp:1"));

        // Cancelling Unlock / failing connect for bookmark clears pending resumes for that bookmark.
        pending.clear_bookmark("bm-1");
        assert!(!pending.contains_entry_id("sftp:1"));

        // Re-queue and verify retargeted destination is refused (never drained to new host).
        assert!(pending.queue(hk.clone(), sample("sftp:2", &hk), dest_old.clone()));
        let Drained {
            matched,
            retargeted,
            ..
        } = pending.drain_verified(&hk, Some(&dest_new), None);
        assert!(matched.is_empty());
        assert_eq!(retargeted.len(), 1);
        assert_eq!(retargeted[0].id, "sftp:2");

        // Matching destination drains cleanly.
        assert!(pending.queue(hk.clone(), sample("sftp:3", &hk), dest_old.clone()));
        let Drained {
            matched: matched2,
            retargeted: retargeted2,
            ..
        } = pending.drain_verified(&hk, Some(&dest_old), None);
        assert_eq!(matched2.len(), 1);
        assert_eq!(matched2[0].id, "sftp:3");
        assert!(retargeted2.is_empty());

        // A resume asked for on one road is not run on another: the same destination over a
        // different bastion (or host key) is refused, the same road goes through, and a resume
        // with no recorded road is checked on the destination alone.
        {
            use crate::route_identity::RouteIdentity;
            use nekoterm_core::ssh::{ConnectOptions, Endpoint};
            let target = Endpoint {
                host: "10.0.0.5".into(),
                port: 22,
                user: "alice".into(),
                ..Endpoint::default()
            };
            let via = |bastion: &str| {
                let o = ConnectOptions {
                    target: target.clone(),
                    jumps: vec![Endpoint {
                        host: bastion.into(),
                        port: 22,
                        user: "jump".into(),
                        ..Endpoint::default()
                    }],
                    ..ConnectOptions::default()
                };
                RouteIdentity::of_options(&o, Some("SHA256:k"), true)
            };
            let hk_r = nekoterm_store::pinned_paths::host_key_for_bookmark("bm-route");
            assert!(pending.queue_routed(
                hk_r.clone(),
                sample("sftp:r1", &hk_r),
                dest_old.clone(),
                Some(via("bastion-a.example"))
            ));
            let d = pending.drain_verified(&hk_r, Some(&dest_old), Some(&via("bastion-b.example")));
            assert!(d.matched.is_empty() && d.retargeted.is_empty());
            assert_eq!(d.rerouted.len(), 1);
            assert!(pending.queue_routed(
                hk_r.clone(),
                sample("sftp:r2", &hk_r),
                dest_old.clone(),
                Some(via("bastion-a.example"))
            ));
            let d = pending.drain_verified(&hk_r, Some(&dest_old), Some(&via("bastion-a.example")));
            assert_eq!(d.matched.len(), 1);
            assert!(d.rerouted.is_empty());
            assert!(pending.queue(hk_r.clone(), sample("sftp:r3", &hk_r), dest_old.clone()));
            let d = pending.drain_verified(&hk_r, Some(&dest_old), Some(&via("anywhere.example")));
            assert_eq!(d.matched.len(), 1);
            // A recorded road with no road to compare it to is not run.
            assert!(pending.queue_routed(
                hk_r.clone(),
                sample("sftp:r4", &hk_r),
                dest_old.clone(),
                Some(via("bastion-a.example"))
            ));
            let d = pending.drain_verified(&hk_r, Some(&dest_old), None);
            assert_eq!(d.rerouted.len(), 1);
        }

        // Bookmark edit clears all bookmark-keyed pending resumes while preserving host-keyed ones.
        let hk_host = nekoterm_store::pinned_paths::host_key_for_target("alice", "old.example", 22);
        assert!(pending.queue(hk.clone(), sample("sftp:4", &hk), dest_old.clone()));
        assert!(pending.queue(
            hk_host.clone(),
            sample("sftp:5", &hk_host),
            dest_old.clone()
        ));
        pending.clear_all_bookmarks();
        assert!(!pending.contains_entry_id("sftp:4"));
        assert!(pending.contains_entry_id("sftp:5"));
        // The ids the other windows see (queued and looking up) are the same ones.
        assert!(pending.mark_in_flight("sftp:looking"));
        let ids = pending.ids();
        assert!(ids.contains(&"sftp:5".to_string()) && ids.contains(&"sftp:looking".to_string()));
        assert!(!ids.contains(&"sftp:4".to_string()));
        pending.clear_in_flight("sftp:looking");
        assert!(!pending.ids().contains(&"sftp:looking".to_string()));

        // Cross-restart bookmark resume opens a standalone NewTab (never Dock, which would be
        // rejected by `install_dock` when no SSH terminal tab exists for that bookmark).
        assert_eq!(
            super::Root::resume_bookmark_placement(),
            super::Placement::NewTab
        );

        // After an aborted/failed bookmark connect clears pending resumes, retrying the same
        // transfer entry succeeds rather than stalling with "Already waiting to resume".
        assert!(pending.mark_in_flight("sftp:retry"));
        assert!(pending.queue(hk.clone(), sample("sftp:retry", &hk), dest_old.clone()));
        pending.clear_bookmark("bm-1");
        assert!(!pending.contains_entry_id("sftp:retry"));
        assert!(pending.mark_in_flight("sftp:retry"));
        assert!(pending.queue(hk.clone(), sample("sftp:retry", &hk), dest_old));
    }

    #[test]
    fn drop_paste_targets_never_include_broadcast_siblings() {
        let src = super::PaneId::alloc();
        let sib1 = super::PaneId::alloc();
        let sib2 = super::PaneId::alloc();
        let siblings = vec![sib1, sib2];
        assert_eq!(
            super::paste_targets_for(src, false, siblings.clone()),
            vec![src]
        );
        assert_eq!(
            super::paste_targets_for(src, true, siblings),
            vec![src, sib1, sib2]
        );
    }

    #[test]
    fn close_decision_counts_orphaned_pending_drop_uploads_only() {
        let host_a = super::files_toggle::HostKey::Bookmark("bm-a".into());
        let host_b = super::files_toggle::HostKey::Bookmark("bm-b".into());
        let mut pending: std::collections::HashMap<super::files_toggle::HostKey, Vec<u8>> =
            std::collections::HashMap::new();
        pending.insert(host_a.clone(), vec![1]);
        pending.insert(host_b.clone(), vec![2, 3]);

        // Host A still has an open SSH pane outside the closing set; only Host B's 2 count.
        assert_eq!(
            super::queued_uploads_without_remaining_host(&pending, std::slice::from_ref(&host_a)),
            2
        );
        // No remaining SSH panes: all 3 queued uploads count.
        assert_eq!(
            super::queued_uploads_without_remaining_host(&pending, &[]),
            3
        );
        // Both hosts still have SSH panes elsewhere: 0 count.
        assert_eq!(
            super::queued_uploads_without_remaining_host(&pending, &[host_a, host_b]),
            0
        );
    }

    #[test]
    fn failed_initial_dir_opens_default_local_tab_instead_of_empty_window() {
        assert!(super::Root::should_open_default_after_initial(
            true, false, false, true
        ));
        assert!(super::Root::should_open_default_after_initial(
            true, true, true, true
        ));
        // Valid `--dir` already opened a tab (`ws_empty == false`).
        assert!(!super::Root::should_open_default_after_initial(
            false, true, true, true
        ));
        // Async URL/bookmark/connect waits for user confirmation or lookup; don't add a local tab.
        assert!(!super::Root::should_open_default_after_initial(
            true, true, false, true
        ));
        // Store failed; wait until store is ready.
        assert!(!super::Root::should_open_default_after_initial(
            true, true, true, false
        ));
    }

    #[test]
    fn deferred_only_dir_from_store_failure_recovers_to_default_tab_when_bad_dir_fails() {
        use super::external::{DirTarget, ExternalQueue, resolve_dir_target};
        use crate::deep_link::Open;

        // Simulate cold start on StorePhase::Failed with `--dir <nonexistent>`.
        let missing = std::env::temp_dir().join("nekoterm-missing-deferred-dir-test");
        let _ = std::fs::remove_dir_all(&missing);
        let mut queue = ExternalQueue::default();
        assert!(queue.push(Open::Dir(missing.to_string_lossy().into_owned())));
        // StorePhase::Failed: `services_ready == false`, so `only_dir_initial` is deferred.
        let mut only_dir_initial = true;
        let mut ws_empty = true;
        assert!(!super::Root::should_open_default_after_initial(
            ws_empty,
            true,
            only_dir_initial,
            false
        ));
        assert!(queue.next(false).is_none());
        assert!(!queue.is_idle());

        // User switches to Temporary Profile -> Store becomes ready -> pump_external runs.
        while let Some(o) = queue.next(true) {
            if let Open::Dir(raw) = o
                && let DirTarget::Open(_) = resolve_dir_target(&raw)
            {
                ws_empty = false;
            }
        }
        assert!(ws_empty, "bad --dir opened no tab");
        assert!(queue.is_idle());
        assert!(super::Root::should_finish_deferred_only_dir(
            only_dir_initial,
            ws_empty,
            true,
            queue.is_idle()
        ));
        only_dir_initial = false;
        assert!(!super::Root::should_finish_deferred_only_dir(
            only_dir_initial,
            ws_empty,
            true,
            queue.is_idle()
        ));

        // If the deferred `--dir` succeeded, no extra default tab is opened.
        let existing = tempfile::tempdir().expect("tempdir");
        assert!(queue.push(Open::Dir(existing.path().to_string_lossy().into_owned())));
        ws_empty = true;
        while let Some(Open::Dir(raw)) = queue.next(true) {
            if let DirTarget::Open(_) = resolve_dir_target(&raw) {
                ws_empty = false;
            }
        }
        assert!(!ws_empty);
        assert!(!super::Root::should_finish_deferred_only_dir(
            true,
            ws_empty,
            true,
            queue.is_idle()
        ));

        // If a pending URL dialog is active (`!queue.is_idle()`), do not inject a local tab behind it.
        assert!(queue.push(Open::Url("ssh://host.example".into())));
        assert!(queue.next(true).is_some());
        assert!(!queue.is_idle());
        assert!(!super::Root::should_finish_deferred_only_dir(
            true,
            true,
            true,
            queue.is_idle()
        ));
        queue.finish();
        assert!(queue.is_idle());
    }

    #[test]
    fn start_up_writes_the_migration_once() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_setting_raw("ui.window_backdrop", serde_json::json!("mica"))
            .unwrap();
        let o = load_opened(store.clone(), std::path::Path::new("x"))
            .ok()
            .unwrap();
        assert_eq!(crate::bg_effect::opacity(&o.settings), 85);
        assert_eq!(
            store.settings().unwrap().extra.get("ui.window_opacity"),
            Some(&serde_json::json!(85))
        );
        store.reset_setting("ui.window_opacity").unwrap();
        let o = load_opened(store, std::path::Path::new("x")).ok().unwrap();
        assert_eq!(
            crate::bg_effect::opacity(&o.settings),
            100,
            "a reset stays reset"
        );
    }

    #[test]
    fn a_failed_migration_write_does_not_stop_the_store_opening() {
        let store = Store::open_in_memory().unwrap();
        store
            .set_setting_raw("ui.window_backdrop", serde_json::json!("mica"))
            .unwrap();
        // Writing the marker fails (a read-only or locked database, in effect).
        store
            .with_raw_for_tests(|c| {
                c.execute_batch(
                    "CREATE TRIGGER no_marker BEFORE INSERT ON settings
                     WHEN NEW.key = 'appearance.migrated'
                     BEGIN SELECT RAISE(ABORT, 'read only'); END;",
                )
            })
            .unwrap();
        let Ok(o) = load_opened(store, std::path::Path::new("x")) else {
            panic!("opens anyway");
        };
        assert_eq!(
            crate::bg_effect::opacity(&o.settings),
            85,
            "the migrated values are used for this run"
        );
    }

    #[test]
    fn altgr_digit_on_an_unrecognised_layout_is_text() {
        // German AltGr+7 = `{`, AltGr+Q = `@`; reported as ctrl+alt.
        assert!(super::ctrl_alt_is_text("7", Some("{"), true, true, false));
        assert!(super::ctrl_alt_is_text("q", Some("@"), true, true, false));
        // The digit itself (US layout) stays a shortcut, and so does a key with no text.
        assert!(!super::ctrl_alt_is_text("3", Some("3"), true, true, false));
        assert!(!super::ctrl_alt_is_text("pageup", None, true, true, false));
        // Only Ctrl+Alt without Shift; a control or empty text is not a character.
        assert!(!super::ctrl_alt_is_text("7", Some("{"), true, false, false));
        assert!(!super::ctrl_alt_is_text("7", Some("{"), false, true, false));
        // Shift does not make a character a shortcut (AltGr+Shift+7), a real chord still is one.
        assert!(super::ctrl_alt_is_text("7", Some("{"), true, true, true));
        for (key, text) in [
            ("a", "\u{104}"),
            ("s", "\u{15a}"),
            ("x", "\u{179}"),
            ("d", "\u{110}"),
        ] {
            assert!(
                super::ctrl_alt_is_text(key, Some(text), true, true, true),
                "AltGr+Shift+{key}"
            );
        }
        for (key, text) in [("a", "A"), ("s", "S"), ("x", "X")] {
            assert!(
                !super::ctrl_alt_is_text(key, Some(text), true, true, true),
                "Ctrl+Alt+Shift+{key}"
            );
        }
        assert!(!super::ctrl_alt_is_text(
            "7",
            Some("\u{1b}"),
            true,
            true,
            false
        ));
        assert!(!super::ctrl_alt_is_text("7", Some(""), true, true, false));
        assert!(!super::ctrl_alt_is_text("7", Some("ab"), true, true, false));
    }

    #[test]
    fn plain_esc_is_never_bound_so_it_reaches_the_terminal_while_the_keychain_bar_shows() {
        // The key handler only consumes a key that the keymap binds (or a dialog/sidebar owner
        // takes): with the terminal owning the keyboard and the bar showing, Esc is neither.
        let k = crate::actions::Keymap::from_overrides(&Default::default());
        assert_eq!(
            k.lookup(&crate::actions::Chord::from_modifiers(
                "escape", false, false, false, false
            )),
            None
        );
        for a in crate::actions::listed() {
            for d in a.defaults() {
                assert_ne!(*d, "escape", "{a:?} must not take plain Esc");
            }
        }
        assert!(
            crate::actions::Action::CancelKeychainWait
                .defaults()
                .is_empty(),
            "the cancel action has no default chord: the Cancel button and the palette are the way"
        );
    }

    use super::*;
    struct Flag(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn prefetched_shell_is_used_only_for_the_default_shell() {
        let mut s = AppSettings::default();
        assert!(prefetch_usable(&s));
        s.default_shell = Some("  ".into());
        assert!(prefetch_usable(&s), "a blank shell means the default");
        s.default_shell = Some("cmd.exe".into());
        assert!(!prefetch_usable(&s));
        s.default_shell = None;
        s.default_shell_args = vec!["-l".into()];
        assert!(!prefetch_usable(&s));
        let mut s = AppSettings::default();
        crate::inband_ui::set_enabled(&mut s, false);
        assert!(!prefetch_usable(&s));
        let mut s = AppSettings::default();
        crate::tmux_ui::set_mode(&mut s, crate::tmux_ui::TmuxCcMode::Off);
        assert!(!prefetch_usable(&s));
        crate::tmux_ui::set_mode(&mut s, crate::tmux_ui::TmuxCcMode::Auto);
        assert!(!prefetch_usable(&s));
    }

    #[test]
    fn plain_local_spec_equals_the_default_shell_spec() {
        let a = nekoterm_core::SpawnSpec::default_shell(80, 24);
        let b = flow::local_spawn_spec(None, &AppSettings::default(), 80, 24);
        assert_eq!(a.exec, b.exec);
        // Not equal to the profile's own arguments (e.g. PowerShell's `-NoLogo`): the tab path
        // replaces them with `default_shell_args`, so the prefetch must use `local_spawn_spec` too.
        assert_eq!(b.args, AppSettings::default().default_shell_args);
        assert_eq!(a.cwd, b.cwd);
        assert_eq!(a.env, b.env);
    }

    #[test]
    fn hand_over_keeps_a_match_and_drops_a_mismatch() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dropped = std::sync::Arc::new(AtomicBool::new(false));
        let kept = hand_over(Some(Flag(dropped.clone())), true);
        assert!(kept.is_some());
        assert!(!dropped.load(Ordering::SeqCst), "a match is not killed");
        drop(kept);
        assert!(dropped.load(Ordering::SeqCst));

        let dropped = std::sync::Arc::new(AtomicBool::new(false));
        assert!(hand_over(Some(Flag(dropped.clone())), false).is_none());
        assert!(
            dropped.load(Ordering::SeqCst),
            "a mismatch is dropped at once"
        );
        assert!(hand_over::<Flag>(None, true).is_none());
    }

    #[test]
    fn reconnecting_a_live_session_always_asks_whatever_confirm_on_close_says() {
        // A key can reconnect a session that works fine (it ends it): ask. A session that is down
        // reconnects at once. The "confirm on close" setting is about closing, not about this.
        assert!(reconnect_asks(true));
        assert!(!reconnect_asks(false));
    }

    #[test]
    fn a_theme_preview_does_not_pass_to_the_tab_that_takes_the_closed_ones_place() {
        assert!(!preview_survives_close(2, 2), "its own tab closed");
        assert!(preview_survives_close(0, 2), "another tab closed");
    }

    /// Stable test ids: the same number is the same pane within one test.
    fn pid(n: usize) -> PaneId {
        use std::sync::{Mutex, OnceLock};
        static IDS: OnceLock<Mutex<Vec<PaneId>>> = OnceLock::new();
        let mut ids = IDS.get_or_init(Default::default).lock().expect("ids");
        while ids.len() <= n {
            ids.push(PaneId::alloc());
        }
        ids[n]
    }

    fn pend(b: &str, d: Dest) -> PendingConnect {
        PendingConnect {
            bookmark_id: b.into(),
            dest: d,
            label: b.into(),
            expect: None,
        }
    }

    #[test]
    fn two_connects_waiting_for_an_unlock_are_both_kept() {
        let mut q = PendingQueue::default();
        assert!(q.push(pend("a", Dest::NewTab)));
        assert!(
            q.push(pend(
                "b",
                Dest::Pane {
                    id: pid(7),
                    fresh: false
                }
            )),
            "a second request no longer overwrites the first"
        );
        assert_eq!(q.len(), 2);
        assert!(
            !q.push(pend("a", Dest::NewTab)),
            "an identical request is not queued twice"
        );
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn a_refused_split_names_its_real_reason() {
        use tiles::Rect;
        // A tall, narrow pane (a Files pane beside a shell): side by side does not fit, down does.
        let tall = Rect::new(0.0, 0.0, 365.0, 590.0);
        assert_eq!(
            split_refusal(tall, Axis::Horizontal),
            Some(SplitRefusal::TooNarrow)
        );
        assert_eq!(split_refusal(tall, Axis::Vertical), None);
        // A wide, flat pane the other way round.
        let flat = Rect::new(0.0, 0.0, 900.0, 150.0);
        assert_eq!(
            split_refusal(flat, Axis::Vertical),
            Some(SplitRefusal::TooShort)
        );
        assert_eq!(split_refusal(flat, Axis::Horizontal), None);
        // Neither fits: the general message.
        let small = Rect::new(0.0, 0.0, 365.0, 150.0);
        assert_eq!(
            split_refusal(small, Axis::Horizontal),
            Some(SplitRefusal::NoRoom)
        );
        assert!(SplitRefusal::TooNarrow.message().contains("narrow"));
        assert!(SplitRefusal::TooShort.message().contains("short"));
    }

    #[test]
    fn a_files_pane_waiting_for_an_unlock_goes_with_its_target_pane_and_places_like_a_split() {
        let at = |t: usize| Placement::Split {
            target: pid(t),
            axis: Axis::Horizontal,
        };
        assert_eq!(Dest::Files(at(1)).placement(), at(1));
        assert_eq!(
            Dest::Files(Placement::NewTab).placement(),
            Placement::NewTab
        );
        assert_eq!(split_target(&Dest::Files(at(2))), Some(pid(2)));
        assert_eq!(split_target(&Dest::Files(Placement::NewTab)), None);
        assert_eq!(split_target(&Dest::NewTab), None);
        let mut q = PendingQueue::default();
        assert!(q.push(pend("a", Dest::Files(at(1)))));
        assert!(q.push(pend("b", Dest::Files(at(2)))));
        assert!(q.push(pend("c", Dest::Files(Placement::NewTab))));
        q.drop_pane(pid(1));
        assert_eq!(
            q.take_all(),
            vec![
                pend("b", Dest::Files(at(2))),
                pend("c", Dest::Files(Placement::NewTab))
            ]
        );
    }

    #[test]
    fn a_split_waiting_for_an_unlock_goes_with_its_target_pane() {
        let split = |t: usize, axis| Dest::Split {
            target: pid(t),
            axis,
        };
        let mut q = PendingQueue::default();
        assert!(q.push(pend("a", split(1, Axis::Horizontal))));
        assert!(q.push(pend("b", split(2, Axis::Vertical))));
        assert!(q.push(pend(
            "c",
            Dest::Pane {
                id: pid(1),
                fresh: false
            }
        )));
        // The target closes while the unlock dialog is up: its split and its reconnect are
        // dropped, the other pane's split stays.
        q.drop_pane(pid(1));
        assert_eq!(q.take_all(), vec![pend("b", split(2, Axis::Vertical))]);
    }

    #[test]
    fn a_destination_names_where_the_new_pane_goes() {
        let t = pid(3);
        assert_eq!(Dest::NewTab.placement(), Placement::NewTab);
        assert_eq!(Dest::ActiveIfDead.placement(), Placement::NewTab);
        assert_eq!(
            Dest::Pane {
                id: t,
                fresh: false
            }
            .placement(),
            Placement::NewTab
        );
        assert_eq!(
            Dest::Pane { id: t, fresh: true }.placement(),
            Placement::NewTab
        );
        assert_eq!(
            Dest::Split {
                target: t,
                axis: Axis::Vertical
            }
            .placement(),
            Placement::Split {
                target: t,
                axis: Axis::Vertical
            }
        );
    }

    #[test]
    fn a_newer_reconnect_of_the_same_tab_replaces_the_older() {
        let mut q = PendingQueue::default();
        q.push(pend(
            "a",
            Dest::Pane {
                id: pid(1),
                fresh: false,
            },
        ));
        q.push(pend(
            "b",
            Dest::Pane {
                id: pid(1),
                fresh: true,
            },
        ));
        let all = q.take_all();
        assert_eq!(
            all,
            vec![pend(
                "b",
                Dest::Pane {
                    id: pid(1),
                    fresh: true
                }
            )]
        );
        assert_eq!(
            q.len(),
            0,
            "taking the queue empties it: an unlock for another purpose finds nothing"
        );
    }

    #[test]
    fn cancelling_or_closing_a_tab_clears_what_waited_for_it() {
        let mut q = PendingQueue::default();
        q.push(pend(
            "a",
            Dest::Pane {
                id: pid(1),
                fresh: false,
            },
        ));
        q.push(pend(
            "b",
            Dest::Pane {
                id: pid(2),
                fresh: false,
            },
        ));
        q.push(pend("c", Dest::NewTab));
        q.drop_pane(pid(1));
        assert_eq!(q.len(), 2);
        q.clear();
        assert_eq!(q.len(), 0);
        assert!(q.take_all().is_empty());
    }

    #[test]
    fn a_save_offer_waits_in_the_same_queue_and_goes_with_its_tab() {
        let mut q = PendingQueue::default();
        assert!(q.push(pend("bm", Dest::SaveOffer(pid(4)))));
        assert!(
            !q.push(pend("bm", Dest::SaveOffer(pid(4)))),
            "one wait per offer"
        );
        q.push(pend(
            "bm",
            Dest::Pane {
                id: pid(4),
                fresh: false,
            },
        ));
        assert_eq!(
            q.len(),
            2,
            "a reconnect and an offer of the same tab are different purposes"
        );
        q.drop_pane(pid(4));
        assert_eq!(q.len(), 0, "closing the tab drops both");
    }

    #[test]
    fn the_temporary_profile_never_uses_the_os_keychain() {
        let o = open_temporary().expect("temporary profile");
        assert_eq!(
            o.settings.secret_backend,
            nekoterm_store::settings::SecretBackendChoice::Vault
        );
    }

    #[test]
    fn function_keys_are_recognised() {
        assert!(is_function_key("f1"));
        assert!(is_function_key("f12"));
        assert!(!is_function_key("f"));
        assert!(!is_function_key("fa"));
    }

    #[test]
    fn open_failure_for_a_newer_database_is_flagged() {
        let dir = std::env::temp_dir().join(format!("nekoterm-root-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let db = dir.join(nekoterm_store::store::DB_FILE_NAME);
        {
            let c = rusqlite_probe::set_user_version(&db, 999);
            assert!(c, "could not prepare the fixture database");
        }
        let before = std::fs::read(&db).expect("read");
        let e = Store::open_in_dir(&dir).expect_err("must refuse");
        assert!(matches!(
            e,
            nekoterm_store::Error::SchemaTooNew { found: 999, .. }
        ));
        assert!(app::describe_store_error(&e).contains("nothing was changed"));
        // The refused database is not modified.
        assert_eq!(std::fs::read(&db).expect("read again"), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Minimal helper that sets `PRAGMA user_version` without a rusqlite dependency in this
    /// crate: it uses the store's own error path by writing the SQLite header field directly.
    mod rusqlite_probe {
        pub fn set_user_version(path: &std::path::Path, v: u32) -> bool {
            // A fresh database created by the store, then the header's user_version (offset 60) patched.
            let Ok(s) = nekoterm_store::Store::open(path) else {
                return false;
            };
            drop(s);
            let Ok(mut bytes) = std::fs::read(path) else {
                return false;
            };
            if bytes.len() < 100 {
                return false;
            }
            bytes[60..64].copy_from_slice(&v.to_be_bytes());
            // The WAL may hold the page; checkpointing happened on drop of the last connection.
            std::fs::write(path, bytes).is_ok()
        }
    }

    #[test]
    fn a_withdrawn_offer_takes_its_wait_with_it_and_the_dialog_has_nothing_left_to_do() {
        let mut q = PendingQueue::default();
        q.push(pend("bm", Dest::SaveOffer(pid(4))));
        q.push(pend(
            "other",
            Dest::Pane {
                id: pid(2),
                fresh: false,
            },
        ));
        q.drop_offer(pid(4));
        assert_eq!(q.len(), 1, "the reconnect stays: it still needs the unlock");
        assert!(!q.is_empty());
        q.drop_offer(pid(4));
        q.drop_pane(pid(2));
        assert!(
            q.is_empty(),
            "nothing waits: the Unlock dialog opened for the queue closes itself"
        );
    }

    #[test]
    fn the_unlock_dialog_lists_every_purpose_in_queue_order() {
        use crate::secrets_ui::UnlockPurpose as P;
        let mut q = PendingQueue::default();
        q.push(PendingConnect {
            bookmark_id: "a".into(),
            dest: Dest::NewTab,
            label: "alpha".into(),
            expect: None,
        });
        q.push(PendingConnect {
            bookmark_id: "b".into(),
            dest: Dest::SaveOffer(pid(1)),
            label: "beta".into(),
            expect: None,
        });
        assert_eq!(
            q.purposes(),
            vec![P::Use("alpha".into()), P::Save("beta".into())]
        );
    }

    // ---- Reconnect tabs after an update

    struct Stub(String);
    impl PaneEntry for Stub {
        fn pane_title(&self) -> &str {
            &self.0
        }
        fn set_pane_title(&mut self, t: String) {
            self.0 = t;
        }
    }

    #[test]
    fn the_placeholder_closes_only_when_the_new_pane_was_placed() {
        let (old, new) = (pid(11), pid(12));
        let dest = Dest::Replace(old);
        assert_eq!(placeholder_to_close(&dest, Some(new)), Some(old));
        // A cancelled unlock, a deleted bookmark, a failed prepare or a placement that failed:
        // nothing was opened, so the placeholder stays.
        assert_eq!(placeholder_to_close(&dest, None), None);
        // Other destinations never close anything; a pane never closes itself.
        for d in [
            Dest::NewTab,
            Dest::ActiveIfDead,
            Dest::Pane {
                id: old,
                fresh: false,
            },
            Dest::SaveOffer(old),
        ] {
            assert_eq!(placeholder_to_close(&d, Some(new)), None, "{d:?}");
        }
        assert_eq!(placeholder_to_close(&dest, Some(old)), None);
    }

    #[test]
    fn opening_before_closing_keeps_the_window_when_the_placeholder_is_the_last_tab() {
        let (old, new) = (pid(13), pid(14));
        let dest = Dest::Replace(old);
        // The fixed order: the new tab first, then the placeholder.
        let mut ws: Workspace<Stub> = Workspace::default();
        ws.push_tab(1, "Reconnect".into(), old, Stub("Reconnect".into()));
        ws.push_tab(2, "prod".into(), new, Stub("prod".into()));
        if let Some(gone) = placeholder_to_close(&dest, Some(new)) {
            ws.close_pane(gone);
        }
        assert!(
            !ws.is_empty(),
            "the window must stay (an empty one quits the app)"
        );
        assert_eq!(ws.tabs.len(), 1);
        // The old order left nothing: closing first empties the workspace.
        let mut ws: Workspace<Stub> = Workspace::default();
        ws.push_tab(1, "Reconnect".into(), old, Stub("Reconnect".into()));
        ws.close_pane(old);
        assert!(ws.is_empty());
    }

    #[test]
    fn a_pending_replace_goes_with_its_placeholder_and_only_with_it() {
        let mut q = PendingQueue::default();
        q.push(pend("a", Dest::Replace(pid(15))));
        q.push(pend("b", Dest::Replace(pid(16))));
        q.drop_pane(pid(15));
        assert_eq!(q.take_all(), vec![pend("b", Dest::Replace(pid(16)))]);
        // It places like a new tab.
        assert_eq!(Dest::Replace(pid(1)).placement(), Placement::NewTab);
    }

    #[test]
    fn a_connect_for_a_vanished_placeholder_opens_nothing() {
        let old = pid(17);
        assert!(stale_replace(&Dest::Replace(old), false));
        assert!(!stale_replace(&Dest::Replace(old), true));
        assert!(stale_replace(&Dest::ReplaceInPlace(old), false));
        assert!(!stale_replace(&Dest::ReplaceInPlace(old), true));
        // Only a replace can be stale this way.
        assert!(!stale_replace(&Dest::NewTab, false));
        assert!(!stale_replace(
            &Dest::Pane {
                id: old,
                fresh: false
            },
            false
        ));
    }

    #[test]
    fn replace_in_place_places_in_place_and_drops_with_pane() {
        let id = pid(22);
        let dest = Dest::ReplaceInPlace(id);
        assert_eq!(dest.placement(), Placement::ReplaceInPlace(id));
        assert_eq!(placeholder_to_close(&dest, Some(pid(23))), None);
        let mut q = PendingQueue::default();
        q.push(pend("a", Dest::ReplaceInPlace(id)));
        q.push(pend("b", Dest::ReplaceInPlace(pid(24))));
        q.drop_pane(id);
        assert_eq!(q.take_all(), vec![pend("b", Dest::ReplaceInPlace(pid(24)))]);
    }

    #[test]
    fn concurrent_shortcut_trust_checks_do_not_clobber_each_other() {
        let mut lookups = std::collections::HashSet::new();
        let mut modal_roles: Vec<ModalRole> = Vec::new();
        lookups.insert("ctrl-1 open-a".into());
        lookups.insert("ctrl-2 open-b".into());
        assert!(shortcut_is_pending(
            &lookups,
            modal_roles.iter(),
            "ctrl-1 open-a"
        ));
        assert!(shortcut_is_pending(
            &lookups,
            modal_roles.iter(),
            "ctrl-2 open-b"
        ));

        // Shortcut A finishes lookup and opens its modal: shortcut B remains guarded in flight.
        lookups.remove("ctrl-1 open-a");
        modal_roles.push(ModalRole::ShortcutTrust("ctrl-1 open-a".into()));
        assert!(shortcut_is_pending(
            &lookups,
            modal_roles.iter(),
            "ctrl-1 open-a"
        ));
        assert!(shortcut_is_pending(
            &lookups,
            modal_roles.iter(),
            "ctrl-2 open-b"
        ));

        // Closing shortcut A's modal unblocks only shortcut A while shortcut B is still pending.
        modal_roles.clear();
        assert!(!shortcut_is_pending(
            &lookups,
            modal_roles.iter(),
            "ctrl-1 open-a"
        ));
        assert!(shortcut_is_pending(
            &lookups,
            modal_roles.iter(),
            "ctrl-2 open-b"
        ));
    }

    #[test]
    fn preview_drops_when_last_modal_or_last_settings_modal_closes() {
        assert!(should_drop_preview(&ModalRole::General, [].iter()));
        assert!(!should_drop_preview(
            &ModalRole::General,
            [ModalRole::Settings].iter()
        ));
        assert!(should_drop_preview(
            &ModalRole::Settings,
            [ModalRole::General].iter()
        ));
        assert!(!should_drop_preview(
            &ModalRole::Settings,
            [ModalRole::Settings].iter()
        ));
    }

    #[cfg(not(windows))]
    fn add_test_notice_tab(
        r: &mut super::Root,
        title: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<super::Root>,
    ) -> crate::ui::panes::PaneId {
        use crate::notice_view::{NoticeEvent, NoticeKind, NoticeView};
        use crate::whats_new::WhatsNew;
        let id = crate::ui::panes::PaneId::alloc();
        let view = cx.new(|cx| {
            NoticeView::new(
                NoticeKind::WhatsNew(WhatsNew {
                    version: "test".into(),
                    notes: String::new(),
                }),
                cx,
            )
        });
        let sub = cx.subscribe_in(&view, window, |_, _, _: &NoticeEvent, _, _| {});
        assert!(r.push_tab(
            id,
            super::Pane::Notice(view),
            title.into(),
            None,
            Default::default(),
            Default::default(),
            None,
            sub,
            super::Placement::NewTab,
            window,
            cx,
        ));
        id
    }

    #[cfg(not(windows))]
    fn add_test_notice_split(
        r: &mut super::Root,
        target: crate::ui::panes::PaneId,
        title: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<super::Root>,
    ) -> crate::ui::panes::PaneId {
        use crate::notice_view::{NoticeEvent, NoticeKind, NoticeView};
        use crate::whats_new::WhatsNew;
        let id = crate::ui::panes::PaneId::alloc();
        let view = cx.new(|cx| {
            NoticeView::new(
                NoticeKind::WhatsNew(WhatsNew {
                    version: "test".into(),
                    notes: String::new(),
                }),
                cx,
            )
        });
        let sub = cx.subscribe_in(&view, window, |_, _, _: &NoticeEvent, _, _| {});
        assert!(r.push_tab(
            id,
            super::Pane::Notice(view),
            title.into(),
            None,
            Default::default(),
            Default::default(),
            None,
            sub,
            super::Placement::Split {
                target,
                axis: crate::ui::panes::Axis::Horizontal,
            },
            window,
            cx,
        ));
        id
    }

    #[cfg(not(windows))]
    fn test_ssh_start(target: &str, bookmark_id: Option<&str>) -> SshStart {
        let mut s = SshStart::from_args_in(
            &crate::ssh_view::SshArgs {
                target: target.into(),
                ..Default::default()
            },
            || Ok(Arc::new(nekoterm_core::ssh::SshConfig::default())),
        )
        .expect("start");
        s.bookmark_id = bookmark_id.map(str::to_string);
        s
    }

    #[cfg(not(windows))]
    fn test_telnet_plan(host: &str, bookmark_id: Option<&str>) -> StreamPlan {
        StreamPlan {
            target: crate::streams::plan::StreamTarget::Telnet {
                session: nekoterm_store::model::TelnetSession {
                    host: host.into(),
                    port: 23,
                    ..Default::default()
                },
                password: None,
            },
            label: host.into(),
            bookmark_id: bookmark_id.map(str::to_string),
            trust: None,
            log: None,
            terminal: Default::default(),
            notices: Vec::new(),
            private: false,
        }
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn root_drop_pane_on_tab_and_new_tab_clears_drag_hover_and_snap_state(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{FloatDragKind, FloatDragSession, tab_menu::PaneDragHover};
        use crate::ui::floating::{FloatRect, SnapZone};
        use gpui::{VisualTestContext, px, size};

        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(super::Root::new_ready_for_test);
        cx.simulate_resize(size(px(1200.0), px(700.0)));
        cx.run_until_parked();

        root.update_in(cx, |r, window, cx| {
            let p1 = add_test_notice_tab(r, "t1", window, cx);
            let p2 = add_test_notice_split(r, p1, "t1b", window, cx);
            let _p3 = add_test_notice_tab(r, "t2", window, cx);
            let tab2_id = r.ws.tabs[1].id;
            r.select(0, window, cx);
            r.toggle_float_pane(p2, window, cx);

            // Simulate active FloatMoveDrag + SnapPreview + Tab hover, then drop onto Tab 2.
            r.float_drag = Some(FloatDragSession {
                pane_id: p2,
                kind: FloatDragKind::Move,
                start_rect: FloatRect::new(0.2, 0.2, 0.5, 0.5),
                start_x: 300.0,
                start_y: 200.0,
            });
            r.snap_preview = Some((p2, SnapZone::RightHalf));
            r.pane_drag_hover = Some(PaneDragHover::Tab {
                pane: p2,
                tab_id: tab2_id,
            });
            r.drop_pane_on_tab(p2, tab2_id, window, cx);
            assert!(r.float_drag.is_none());
            assert!(r.snap_preview.is_none());
            assert!(r.pane_drag_hover.is_none());
            assert_eq!(r.ws.tab_index_of(p2), Some(1));

            // Float p2 in Tab 2, simulate NewTab drop, verify all drag/hover/snap state clears.
            r.toggle_float_pane(p2, window, cx);
            r.float_drag = Some(FloatDragSession {
                pane_id: p2,
                kind: FloatDragKind::Move,
                start_rect: FloatRect::new(0.2, 0.2, 0.5, 0.5),
                start_x: 300.0,
                start_y: 200.0,
            });
            r.snap_preview = Some((p2, SnapZone::LeftHalf));
            r.pane_drag_hover = Some(PaneDragHover::NewTab { pane: p2 });
            r.drop_pane_on_new_tab(p2, window, cx);
            assert!(r.float_drag.is_none());
            assert!(r.snap_preview.is_none());
            assert!(r.pane_drag_hover.is_none());
            assert_eq!(r.ws.tabs.len(), 3);
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn root_closing_dragged_pane_or_switching_tabs_cancels_drag_and_snap_state(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::{FloatDragKind, FloatDragSession, tab_menu::PaneDragHover};
        use crate::ui::floating::{FloatRect, SnapZone};
        use gpui::{VisualTestContext, px, size};

        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(super::Root::new_ready_for_test);
        cx.simulate_resize(size(px(1200.0), px(700.0)));
        cx.run_until_parked();

        root.update_in(cx, |r, window, cx| {
            let p1 = add_test_notice_tab(r, "t1", window, cx);
            let p2 = add_test_notice_split(r, p1, "t1b", window, cx);
            let _p3 = add_test_notice_tab(r, "t2", window, cx);
            r.select(0, window, cx);
            r.toggle_float_pane(p2, window, cx);

            let seed = |r: &mut super::Root| {
                r.float_drag = Some(FloatDragSession {
                    pane_id: p2,
                    kind: FloatDragKind::Move,
                    start_rect: FloatRect::new(0.2, 0.2, 0.5, 0.5),
                    start_x: 300.0,
                    start_y: 200.0,
                });
                r.snap_preview = Some((p2, SnapZone::TopHalf));
                r.pane_drag_hover = Some(PaneDragHover::NewTab { pane: p2 });
            };

            // Switching tabs mid-drag clears drag/snap/hover state.
            seed(r);
            r.select(1, window, cx);
            assert!(r.float_drag.is_none());
            assert!(r.snap_preview.is_none());
            assert!(r.pane_drag_hover.is_none());

            // Guard in update_float_drag clears stale drag for non-active tab.
            r.float_drag = Some(FloatDragSession {
                pane_id: p2,
                kind: FloatDragKind::Move,
                start_rect: FloatRect::new(0.2, 0.2, 0.5, 0.5),
                start_x: 300.0,
                start_y: 200.0,
            });
            r.snap_preview = Some((p2, SnapZone::TopHalf));
            r.update_float_drag(320.0, 210.0, 100.0, 100.0, false, true, window, cx);
            assert!(r.float_drag.is_none());
            assert!(r.snap_preview.is_none());

            // Switching back and arranging or toggling float cancels drag.
            r.select(0, window, cx);
            seed(r);
            r.arrange_tab(0, crate::ui::arrange::ArrangeMode::Cascade, window, cx);
            assert!(r.float_drag.is_none());
            assert!(r.snap_preview.is_none());
            assert!(r.pane_drag_hover.is_none());

            // Closing the dragged floating pane cancels drag/snap/hover state.
            seed(r);
            r.close_pane(p2, window, cx);
            assert!(r.float_drag.is_none());
            assert!(r.snap_preview.is_none());
            assert!(r.pane_drag_hover.is_none());
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn auto_reconnect_never_opens_unlock_or_bookmark_changed_dialogs(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Store::open_in_memory().expect("mem");
        let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));

        let ssh_id = cx.update(|w, app| {
            root.update(app, |r, cx| {
                let id = r
                    .open_ssh_at(
                        test_ssh_start("alice@one.example", Some("bm-1")),
                        SavedSecrets::default(),
                        Layers::default(),
                        None,
                        Placement::NewTab,
                        w,
                        cx,
                    )
                    .expect("ssh pane");
                if let Some(ps) = r.ws.pane_mut(id) {
                    ps.fingerprint = Some("old-fp".into());
                    if let Pane::Ssh(v) = &ps.view {
                        v.update(cx, |v, _| v.test_enter_attempting());
                    }
                }
                id
            })
        });

        // 1. Auto-reconnect hitting NeedsUnlock must NOT open UnlockDialog, and cancels cleanly.
        cx.update(|w, app| {
            root.update(app, |r, cx| {
                r.on_prepared(
                    "bm-1".into(),
                    Dest::Pane {
                        id: ssh_id,
                        fresh: false,
                    },
                    None,
                    true,
                    crate::connect::flow::Prepared::NeedsUnlock {
                        bookmark_title: "bm-1".into(),
                    },
                    w,
                    cx,
                );
            });
        });
        root.read_with(cx, |r, app| {
            assert!(
                r.modals.is_empty(),
                "auto-reconnect must not open UnlockDialog"
            );
            assert!(r.pending.is_empty());
            let Pane::Ssh(v) = &r.ws.pane(ssh_id).expect("pane").view else {
                panic!("ssh pane");
            };
            assert!(!v.read(app).is_auto_reconnect_attempting());
            assert!(!v.read(app).is_auto_reconnect_counting_down());
        });

        // 2. Auto-reconnect encountering a changed bookmark fingerprint must NOT open Confirm dialog.
        cx.update(|w, app| {
            root.update(app, |r, cx| {
                if let Some(ps) = r.ws.pane(ssh_id)
                    && let Pane::Ssh(v) = &ps.view
                {
                    let v = v.clone();
                    v.update(cx, |v, _| v.test_enter_attempting());
                }
                let mut bm = nekoterm_store::Bookmark::new(
                    "bm-1",
                    nekoterm_store::Session::Ssh(nekoterm_store::model::SshSession {
                        host: "two.example".into(),
                        username: "alice".into(),
                        ..Default::default()
                    }),
                );
                bm.id = "bm-1".into();
                let plan =
                    crate::connect::plan_from_bookmark(&bm, &|_| None, &PlanDefaults::default())
                        .expect("plan");
                let trust = Box::new(binding_trust::Trust {
                    title: "bm-1".into(),
                    fingerprint: "new-fp".into(),
                    lines: Vec::new(),
                });
                r.on_prepared(
                    "bm-1".into(),
                    Dest::Pane {
                        id: ssh_id,
                        fresh: false,
                    },
                    None,
                    true,
                    crate::connect::flow::Prepared::Ssh {
                        bookmark: Box::new(bm),
                        plan: Box::new(plan),
                        saved: SavedSecrets::default(),
                        trust,
                        notes: Vec::new(),
                        degraded_secrets: false,
                    },
                    w,
                    cx,
                );
            });
        });
        root.read_with(cx, |r, app| {
            assert!(
                r.modals.is_empty(),
                "auto-reconnect must not open 'This bookmark changed' dialog"
            );
            let Pane::Ssh(v) = &r.ws.pane(ssh_id).expect("pane").view else {
                panic!("ssh pane");
            };
            assert!(!v.read(app).is_auto_reconnect_attempting());
            assert!(!v.read(app).is_auto_reconnect_counting_down());
        });

        // 3. Same guarantee for StreamView: auto-reconnect hitting NeedsUnlock never opens UnlockDialog.
        let stream_id = cx.update(|w, app| {
            root.update(app, |r, cx| {
                let id = r
                    .open_stream_at(
                        test_telnet_plan("telnet.example", Some("bm-stream")),
                        Placement::NewTab,
                        w,
                        cx,
                    )
                    .expect("stream pane");
                if let Some(ps) = r.ws.pane(id)
                    && let Pane::Stream(v) = &ps.view
                {
                    let v = v.clone();
                    v.update(cx, |v, _| v.test_enter_attempting());
                }
                r.on_prepared(
                    "bm-stream".into(),
                    Dest::Pane { id, fresh: false },
                    None,
                    true,
                    crate::connect::flow::Prepared::NeedsUnlock {
                        bookmark_title: "bm-stream".into(),
                    },
                    w,
                    cx,
                );
                id
            })
        });
        root.read_with(cx, |r, app| {
            assert!(r.modals.is_empty());
            let Pane::Stream(v) = &r.ws.pane(stream_id).expect("pane").view else {
                panic!("stream pane");
            };
            assert!(!v.read(app).is_auto_reconnect_attempting());
            assert!(!v.read(app).is_auto_reconnect_counting_down());
        });
    }

    #[test]
    fn edited_tab_does_not_keep_its_original_bookmark() {
        assert_eq!(super::live_bookmark(Some("bm-a"), false), Some("bm-a"));
        assert_eq!(super::live_bookmark(Some("bm-a"), true), None);
        assert_eq!(super::live_bookmark(None, true), None);
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn root_focus_pane_move_resize_active_and_border_inset(cx: &mut gpui::TestAppContext) {
        use crate::ui::floating::SnapZone;
        use crate::ui::tiles::{Dir, FocusTarget};
        use gpui::{VisualTestContext, px, size};

        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(super::Root::new_ready_for_test);
        cx.simulate_resize(size(px(1200.0), px(700.0)));
        cx.run_until_parked();

        root.update_in(cx, |r, window, cx| {
            let p1a = add_test_notice_tab(r, "t1a", window, cx);
            let _p1b = add_test_notice_split(r, p1a, "t1b", window, cx);
            let p2 = add_test_notice_tab(r, "t2", window, cx);
            r.snap_pane(p2, SnapZone::RightHalf, window, cx);
            assert_eq!(r.ws.active, 1);
            assert_eq!(r.ws.active_pane_id(), Some(p2));

            // Focus move Toward(Left) in Tab 2 must stay in Tab 2 and never jump to Tab 1's p1a.
            r.focus_pane_move(FocusTarget::Toward(Dir::Left), window, cx);
            assert_eq!(r.ws.active, 1);
            assert_eq!(r.ws.active_pane_id(), Some(p2));

            // Floating non-zoomed pane reserves 4px border inset; tiled pane reserves 0px.
            assert_eq!(r.pane_border_inset(p2), 4.0);
            assert_eq!(r.pane_border_inset(p1a), 0.0);

            // Keyboard ResizePane grows on Right/Down (from RightHalf right edge 1.0 -> shifts left
            // edge) and shrinks on Left.
            let before = r.ws.tabs[1].floating_pane(p2).unwrap().rect;
            assert!((before.w - 0.5).abs() < 1e-5);
            r.resize_active(Dir::Right, 5, window, cx);
            let grown = r.ws.tabs[1].floating_pane(p2).unwrap().rect;
            assert!((grown.w - 0.55).abs() < 1e-5);
            r.resize_active(Dir::Left, 5, window, cx);
            let shrunk = r.ws.tabs[1].floating_pane(p2).unwrap().rect;
            assert!((shrunk.w - 0.50).abs() < 1e-5);
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn store_ready_reloads_the_saved_marks_of_an_open_discovery_dialog(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Store::open_in_memory().expect("mem");
        let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
        cx.update(|w, app| {
            root.update(app, |r, cx| r.open_dialog(DialogKind::HostDiscovery, w, cx));
        });
        cx.run_until_parked();
        // A bookmark the open dialog has not loaded, as when it was opened before the store was
        // ready (its load then found no store and nothing asked again).
        cx.update(|_, app| {
            let bm = nekoterm_store::Bookmark::new(
                "saved box",
                nekoterm_store::Session::Ssh(nekoterm_store::model::SshSession {
                    host: "100.64.0.5".into(),
                    port: 22,
                    ..Default::default()
                }),
            );
            crate::app::services(app)
                .expect("services")
                .store()
                .create_bookmark(bm)
                .expect("bookmark");
        });
        let dialog = root.read_with(cx, |r, _| {
            r.modals
                .iter()
                .find_map(|m| {
                    m.view
                        .clone()
                        .downcast::<crate::host_discovery_ui::HostDiscoveryDialog>()
                        .ok()
                })
                .expect("discovery dialog open")
        });
        assert!(dialog.read_with(cx, |d, _| d.saved_titles()).is_empty());

        cx.update(|w, app| root.update(app, |r, cx| r.apply_runtime_store_ready(w, cx)));
        cx.run_until_parked();
        assert_eq!(
            dialog.read_with(cx, |d, _| d.saved_titles()),
            vec!["saved box".to_string()],
            "the store becoming ready must load the open dialog's saved marks"
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn an_edited_stream_tab_no_longer_belongs_to_its_bookmark(cx: &mut gpui::TestAppContext) {
        let store = Store::open_in_memory().expect("mem");
        let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));
        cx.update(|w, app| {
            root.update(app, |r, cx| {
                let id = r
                    .open_stream_at(
                        test_telnet_plan("one.example", Some("bm-a")),
                        Placement::NewTab,
                        w,
                        cx,
                    )
                    .expect("stream pane");
                let view = match r.ws.pane(id).map(|ps| &ps.view) {
                    Some(Pane::Stream(v)) => v.clone(),
                    _ => panic!("not a stream pane"),
                };
                if let Some(ps) = r.ws.pane_mut(id) {
                    ps.quick_text = Some("telnet one.example".into());
                }
                {
                    let ps = r.ws.pane(id).expect("pane");
                    assert_eq!(ps.live_bookmark_id(cx), Some("bm-a"));
                    assert_eq!(ps.live_quick_text(cx), Some("telnet one.example"));
                }
                view.update(cx, |v, cx| v.edit_target_for_test("two.example", 1, w, cx));
                let ps = r.ws.pane(id).expect("pane");
                // The root's own copies stay, but nothing that reconnects, tints, saves a layout or
                // restores after an update may read them for an edited tab.
                assert_eq!(ps.live_bookmark_id(cx), None);
                assert_eq!(ps.live_quick_text(cx), None);
            });
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    async fn on_vault_locked_cancels_auto_reconnect_across_tabs_and_docks(
        cx: &mut gpui::TestAppContext,
    ) {
        let store = Store::open_in_memory().expect("mem");
        let (root, cx) = cx.add_window_view(|w, cx| Root::new_in_memory_for_test(store, w, cx));

        let (ssh_id, stream_id, dock_view) = cx.update(|w, app| {
            root.update(app, |r, cx| {
                let ssh_id = r
                    .open_ssh_at(
                        test_ssh_start("alice@one.example", None),
                        SavedSecrets::default(),
                        Layers::default(),
                        None,
                        Placement::NewTab,
                        w,
                        cx,
                    )
                    .expect("ssh pane");
                let stream_id = r
                    .open_stream_at(
                        test_telnet_plan("telnet.example", None),
                        Placement::NewTab,
                        w,
                        cx,
                    )
                    .expect("stream pane");

                let dock_id = PaneId::alloc();
                let dock_ssh = cx.new(|cx| {
                    SshView::new(
                        test_ssh_start("alice@dock.example", None),
                        SavedSecrets::default(),
                        TermSettings::default(),
                        Arc::new(Theme::default()),
                        None,
                        w,
                        cx,
                    )
                });
                let dock_sub = cx.subscribe(&dock_ssh, |_, _, _, _| {});
                r.docks.push(left::Dock {
                    id: dock_id,
                    owner: None,
                    host: files_toggle::HostKey::Target {
                        user: "alice".into(),
                        host: "dock.example".into(),
                        port: 22,
                        private: false,
                    },
                    state: PaneState {
                        view: Pane::Ssh(dock_ssh.clone()),
                        title: "dock".into(),
                        osc: String::new(),
                        bookmark_id: None,
                        quick_text: None,
                        private: false,
                        layers: Layers::default(),
                        log: crate::streams::logging::LogMeta {
                            overrides: None,
                            host: "dock.example".into(),
                            kind: "ssh",
                            title: "dock".into(),
                            stopped: false,
                        },
                        fingerprint: None,
                        open_label: "dock".into(),
                        activity: Default::default(),
                        history_target: None,
                        broadcast_opt_out: false,
                        origin: LocalOrigin::DefaultShell,
                        _sub: Some(dock_sub),
                    },
                });

                if let Some(ps) = r.ws.pane(ssh_id)
                    && let Pane::Ssh(v) = &ps.view
                {
                    let v = v.clone();
                    v.update(cx, |v, _| {
                        v.test_arm_countdown();
                    });
                }
                if let Some(ps) = r.ws.pane(stream_id)
                    && let Pane::Stream(v) = &ps.view
                {
                    let v = v.clone();
                    v.update(cx, |v, _| {
                        v.test_arm_countdown();
                    });
                }
                dock_ssh.update(cx, |v, _| {
                    v.test_arm_countdown();
                });

                (ssh_id, stream_id, dock_ssh)
            })
        });

        root.read_with(cx, |r, app| {
            let Pane::Ssh(s) = &r.ws.pane(ssh_id).unwrap().view else {
                panic!("ssh");
            };
            let Pane::Stream(st) = &r.ws.pane(stream_id).unwrap().view else {
                panic!("stream");
            };
            assert!(s.read(app).is_auto_reconnect_counting_down());
            assert!(st.read(app).is_auto_reconnect_counting_down());
            assert!(dock_view.read(app).is_auto_reconnect_counting_down());
        });

        cx.update(|_, app| {
            root.update(app, |r, cx| r.on_vault_locked(cx));
        });

        root.read_with(cx, |r, app| {
            let Pane::Ssh(s) = &r.ws.pane(ssh_id).unwrap().view else {
                panic!("ssh");
            };
            let Pane::Stream(st) = &r.ws.pane(stream_id).unwrap().view else {
                panic!("stream");
            };
            assert!(!s.read(app).is_auto_reconnect_counting_down());
            assert!(!st.read(app).is_auto_reconnect_counting_down());
            assert!(!dock_view.read(app).is_auto_reconnect_counting_down());
        });
    }

    #[test]
    fn ai_insert_triggers_confirm_for_bidi_and_combines_private_multiline_warnings() {
        let bidi = "echo hi\u{202E}txt";
        let bidi_clean = crate::view::quick_text_bytes(bidi);
        assert!(super::ai_insert_needs_confirm(false, bidi, &bidi_clean));
        let bidi_msg = super::ai_insert_warning_message(false, bidi, &bidi_clean);
        assert!(bidi_msg.contains("bidirectional") || bidi_msg.contains("invisible"));

        let plain = "ls -la";
        let plain_clean = crate::view::quick_text_bytes(plain);
        assert!(!super::ai_insert_needs_confirm(false, plain, &plain_clean));
        assert!(super::ai_insert_needs_confirm(true, plain, &plain_clean));

        let multi = "echo one\necho two";
        let multi_clean = crate::view::quick_text_bytes(multi);
        let combined = super::ai_insert_warning_message(true, multi, &multi_clean);
        assert!(combined.contains("Private"), "{combined}");
        assert!(combined.contains("multiple lines"), "{combined}");
    }

    #[test]
    fn right_drawer_width_scales_within_bounds_for_small_and_large_viewports() {
        assert_eq!(super::right_drawer_width(640.0), 640.0 * 0.42);
        assert_eq!(super::right_drawer_width(780.0), 280.0);
        assert_eq!(super::right_drawer_width(1280.0), 340.0);
        assert_eq!(super::right_drawer_width(400.0), 240.0);
    }

    #[test]
    fn new_tab_fresh_places_as_new_tab_and_does_not_replace() {
        assert_eq!(Dest::NewTabFresh.placement(), Placement::NewTab);
        assert_eq!(placeholder_to_close(&Dest::NewTabFresh, Some(pid(5))), None);
        assert!(!stale_replace(&Dest::NewTabFresh, false));
    }

    #[test]
    fn dest_is_files_preserves_existing_files_pane_on_reconnect() {
        let p = pid(9);
        assert!(dest_is_files(&Dest::Files(Placement::NewTab), false));
        assert!(dest_is_files(
            &Dest::Pane {
                id: p,
                fresh: false
            },
            true
        ));
        assert!(!dest_is_files(
            &Dest::Pane {
                id: p,
                fresh: false
            },
            false
        ));
        assert!(!dest_is_files(&Dest::NewTab, false));
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn toggle_quick_commands_focuses_drawer_restores_after_dialog_esc_and_sidebar_symmetry(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::session::{Connected, EventSource, Session, SessionEvent};
        use crate::view::TerminalView;
        use gpui::{VisualTestContext, size};
        use nekoterm_store::{QuickCommandInput, Store};
        use std::sync::mpsc::channel;

        struct NullSession;
        impl Session for NullSession {
            fn write(&self, _data: &[u8]) {}
            fn resize(&self, _cols: u16, _rows: u16) {}
            fn close(&self) {}
        }
        struct Events(std::sync::mpsc::Receiver<SessionEvent>);
        impl EventSource for Events {
            fn recv(&mut self) -> Option<SessionEvent> {
                self.0.recv().ok()
            }
        }

        let store = Store::open_in_memory().unwrap();
        store
            .create_quick_command(&QuickCommandInput {
                name: "Echo".into(),
                text: "echo hi".into(),
                ..Default::default()
            })
            .unwrap();

        let (root, cx): (Entity<Root>, &mut VisualTestContext) =
            cx.add_window_view(|window, cx| {
                let mut r = Root::new_in_memory_for_test(store, window, cx);
                let (_tx, rx) = channel();
                let term = cx.new(|cx| {
                    TerminalView::from_connected_with(
                        Default::default(),
                        Arc::new(crate::theme::Theme::default()),
                        "local".into(),
                        Connected {
                            session: Arc::new(NullSession),
                            events: Box::new(Events(rx)),
                        },
                        None,
                        80,
                        24,
                        cx,
                    )
                });
                let pid = PaneId::alloc();
                let sub = cx.subscribe(&term, |_, _, _, _| {});
                let ps = PaneState {
                    view: Pane::Local(term),
                    title: "local".into(),
                    osc: String::new(),
                    bookmark_id: None,
                    fingerprint: None,
                    layers: Default::default(),
                    log: Default::default(),
                    private: false,
                    quick_text: None,
                    open_label: "local".into(),
                    activity: Default::default(),
                    history_target: None,
                    broadcast_opt_out: false,
                    origin: LocalOrigin::DefaultShell,
                    _sub: Some(sub),
                };
                r.ws.push_tab(1, "local".into(), pid, ps);
                r.intent = Some(Intent::ActivePane);
                r.sync_focus(window, cx);
                r
            });
        cx.simulate_resize(size(px(1200.0), px(720.0)));
        cx.run_until_parked();

        // Hide the sidebar on a wide window first to test symmetry.
        cx.update(|window, cx| {
            root.update(cx, |r, cx| {
                r.set_sidebar_visible(false, window, cx);
                assert!(!r.sidebar_visible);
                assert!(!r.sidebar_pref);
            });
        });
        cx.run_until_parked();

        // 1) ToggleQuickCommands auto-opens sidebar (without setting sidebar_pref) and focuses QuickDrawer.
        cx.update(|window, cx| {
            root.update(cx, |r, cx| {
                r.run_action(Action::ToggleQuickCommands, window, cx);
                assert!(r.sidebar_visible);
                assert!(r.quick_drawer_shown());
                assert!(
                    !r.sidebar_pref,
                    "auto-opening QuickDrawer must not overwrite SIDEBAR_VISIBLE pref"
                );
                assert_eq!(r.focus_state(window, cx).owner(), Layer::Sidebar);
                let qd_search = r.quick_drawer.read(cx).focus_handle(cx);
                assert!(qd_search.is_focused(window));
            });
        });
        cx.run_until_parked();

        // 2) Open a dialog from QuickDrawer (focus on + New button via Tab) and close it -> restores focus to QuickDrawer.
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        cx.update(|window, cx| {
            root.update(cx, |r, cx| {
                assert!(r.quick_drawer.read(cx).has_focus(window, cx));
                assert!(!r.quick_drawer.read(cx).focus_handle(cx).is_focused(window));
                r.open_dialog(DialogKind::About, window, cx);
                assert_eq!(r.modals.len(), 1);
            });
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            root.update(cx, |r, cx| {
                let id = r.modals[0].id;
                r.remove_modal(id, window, cx);
                assert!(r.modals.is_empty());
                assert!(
                    r.quick_drawer.read(cx).has_focus(window, cx),
                    "closing dialog opened from QuickDrawer must restore focus to QuickDrawer"
                );
                assert_eq!(r.focus_state(window, cx).owner(), Layer::Sidebar);
            });
        });
        cx.run_until_parked();

        // 3) Set non-empty search while focus is on + New button (not search), press Esc once -> clears
        // search & stays in QuickDrawer; press Esc a second time -> returns focus to terminal pane.
        root.update(cx, |r, cx| {
            r.quick_drawer.update(cx, |qd, cx| {
                qd.search_field()
                    .update(cx, |tf, cx| tf.set_text("Echo", cx));
            });
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let r = root.read(cx);
            assert!(r.quick_drawer.read(cx).search_empty(cx));
            assert!(r.quick_drawer.read(cx).has_focus(window, cx));
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Sidebar);
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, cx| {
            let r = root.read(cx);
            assert!(!r.quick_drawer.read(cx).has_focus(window, cx));
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Terminal);
        });

        // 4) Re-focus QuickDrawer via ToggleQuickCommands, then toggle off -> sidebar hides symmetrically.
        cx.update(|window, cx| {
            root.update(cx, |r, cx| {
                r.run_action(Action::ToggleQuickCommands, window, cx);
                assert!(!r.quick_drawer_shown());
                assert!(
                    !r.sidebar_visible,
                    "second ToggleQuickCommands must hide auto-opened sidebar"
                );
                assert!(!r.sidebar_pref);
                assert_eq!(r.focus_state(window, cx).owner(), Layer::Terminal);
            });
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn floating_session_reconnect_plan_placement_and_needs_unlock_gate(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::notice_view::{NoticeEvent, NoticeKind, NoticeView};
        use crate::update::restore::{TabKind, TabRecord};
        use gpui::{VisualTestContext, px, size};

        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(super::Root::new_ready_for_test);
        cx.simulate_resize(size(px(1200.0), px(700.0)));
        cx.run_until_parked();

        root.update_in(cx, |r, window, cx| {
            let p1 = add_test_notice_tab(r, "tiled", window, cx);
            let notice = cx.new(|cx| {
                NoticeView::new(
                    NoticeKind::SessionReconnect {
                        record: TabRecord {
                            title: "srv".into(),
                            name: None,
                            kind: TabKind::Bookmark { id: "bm-1".into() },
                        },
                        error: None,
                    },
                    cx,
                )
            });
            let sub = cx.subscribe_in(&notice, window, |_, _, _: &NoticeEvent, _, _| {});
            let fp_id = crate::ui::panes::PaneId::alloc();
            assert!(r.push_tab(
                fp_id,
                super::Pane::Notice(notice.clone()),
                "srv".into(),
                None,
                Default::default(),
                Default::default(),
                None,
                sub,
                super::Placement::Split {
                    target: p1,
                    axis: super::Axis::Horizontal,
                },
                window,
                cx,
            ));
            r.toggle_float_pane(fp_id, window, cx);
            assert!(r.ws.tabs[0].floating_pane(fp_id).is_some());

            // D5a: plan_placement for ReplaceInPlace on a floating pane must succeed with its rect.
            let sz = r.plan_placement(
                crate::ui::panes::PaneId::alloc(),
                super::Placement::ReplaceInPlace(fp_id),
                window,
                cx,
            );
            assert!(sz.is_some(), "floating ReplaceInPlace must resolve size");

            // D5c: NeedsUnlock in on_prepared keeps ReconnectGate busy while queued in pending,
            // and cancel_pending releases it.
            assert!(notice.update(cx, |v, cx| v.begin_reconnect(cx)));
            r.on_prepared(
                "bm-1".into(),
                super::Dest::ReplaceInPlace(fp_id),
                None,
                false,
                super::Prepared::NeedsUnlock {
                    bookmark_title: "srv".into(),
                },
                window,
                cx,
            );
            assert!(!r.pending.is_empty());
            assert!(
                !notice.update(cx, |v, cx| v.begin_reconnect(cx)),
                "ReconnectGate must remain busy while waiting in pending"
            );
            r.cancel_pending(cx);
            assert!(
                notice.update(cx, |v, cx| v.begin_reconnect(cx)),
                "cancel_pending must clear ReconnectGate"
            );
            r.end_reconnect(fp_id, cx);
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn push_modal_cancels_float_drag_and_blocks_pane_drops(cx: &mut gpui::TestAppContext) {
        use super::{FloatDragKind, FloatDragSession, tab_menu::PaneDragHover};
        use crate::ui::floating::{FloatRect, SnapZone};
        use gpui::{VisualTestContext, px, size};

        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(super::Root::new_ready_for_test);
        cx.simulate_resize(size(px(1200.0), px(700.0)));
        cx.run_until_parked();

        root.update_in(cx, |r, window, cx| {
            let p1 = add_test_notice_tab(r, "t1", window, cx);
            let p2 = add_test_notice_split(r, p1, "t1b", window, cx);
            let _p3 = add_test_notice_tab(r, "t2", window, cx);
            let tab2_id = r.ws.tabs[1].id;
            r.select(0, window, cx);
            r.toggle_float_pane(p2, window, cx);

            r.float_drag = Some(FloatDragSession {
                pane_id: p2,
                kind: FloatDragKind::Move,
                start_rect: FloatRect::new(0.2, 0.2, 0.4, 0.4),
                start_x: 100.0,
                start_y: 100.0,
            });
            r.snap_preview = Some((p2, SnapZone::LeftHalf));
            r.pane_drag_hover = Some(PaneDragHover::Tab {
                pane: p2,
                tab_id: tab2_id,
            });

            // Opening a modal cancels active float/pane drags.
            r.run_action(Action::ShowAbout, window, cx);
            assert!(r.float_drag.is_none());
            assert!(r.snap_preview.is_none());
            assert!(r.pane_drag_hover.is_none());

            // While modal is open, drop_pane_on_tab / drop_pane_on_new_tab must be refused.
            r.drop_pane_on_tab(p2, tab2_id, window, cx);
            assert_eq!(r.ws.tab_index_of(p2), Some(0));
            r.drop_pane_on_new_tab(p2, window, cx);
            assert_eq!(r.ws.tabs.len(), 2);
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn unlock_elsewhere_resumes_pending_and_closes_standalone_unlock_dialog(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{VisualTestContext, px, size};

        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(super::Root::new_ready_for_test);
        cx.simulate_resize(size(px(1200.0), px(700.0)));
        cx.run_until_parked();

        let p1 = root.update_in(cx, |r, window, cx| add_test_notice_tab(r, "t1", window, cx));
        cx.run_until_parked();

        // 1) Queue an UnlockQueue pending item, then simulate another window unlocking.
        root.update_in(cx, |r, window, cx| {
            r.on_prepared(
                "missing-bm".into(),
                super::Dest::ReplaceInPlace(p1),
                None,
                false,
                super::Prepared::NeedsUnlock {
                    bookmark_title: "missing".into(),
                },
                window,
                cx,
            );
            assert!(r.unlock_queue_modal().is_some());
            assert!(!r.pending.is_empty());

            r.on_vault_unlocked_elsewhere(window, cx);
            assert!(r.unlock_queue_modal().is_none());
            assert!(r.pending.is_empty());
        });
        cx.run_until_parked();

        // 2) A standalone Unlock dialog (not an UnlockQueue) also closes on unlock elsewhere.
        root.update_in(cx, |r, window, cx| {
            r.open_dialog(
                DialogKind::Unlock {
                    reason: "unlock".into(),
                },
                window,
                cx,
            );
            assert_eq!(r.modals.len(), 1);
            r.on_vault_unlocked_elsewhere(window, cx);
        });
        cx.run_until_parked();
        root.read_with(cx, |r, _| {
            assert_eq!(
                r.modals.len(),
                0,
                "D7a: standalone Unlock dialog must close when vault unlocks elsewhere"
            );
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn unrelated_same_window_vault_unlocked_keeps_unlock_queue_and_pending(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{VisualTestContext, px, size};

        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(super::Root::new_ready_for_test);
        cx.simulate_resize(size(px(1200.0), px(700.0)));
        cx.run_until_parked();

        let p1 = root.update_in(cx, |r, window, cx| add_test_notice_tab(r, "t1", window, cx));
        cx.run_until_parked();

        let (queue_id, standalone_id) = root.update_in(cx, |r, window, cx| {
            // Queue a connect that needs vault unlock -> opens ModalRole::UnlockQueue.
            r.on_prepared(
                "missing-bm".into(),
                super::Dest::ReplaceInPlace(p1),
                None,
                false,
                super::Prepared::NeedsUnlock {
                    bookmark_title: "missing".into(),
                },
                window,
                cx,
            );
            let queue_id = r
                .unlock_queue_modal()
                .expect("UnlockQueue modal should be open")
                .0;
            assert!(!r.pending.is_empty());

            // Open an unrelated standalone Unlock dialog in the same window.
            let standalone_id = r
                .open_dialog_id(
                    DialogKind::Unlock {
                        reason: "unrelated unlock".into(),
                    },
                    window,
                    cx,
                )
                .expect("standalone Unlock modal should open");
            assert_ne!(standalone_id, queue_id);
            assert_eq!(r.modals.len(), 2);

            // Emit VaultUnlocked from the unrelated modal (source != queue_id).
            r.handle_request(
                crate::app::AppRequest::VaultUnlocked,
                Some(standalone_id),
                window,
                cx,
            );
            (queue_id, standalone_id)
        });
        cx.run_until_parked();

        root.read_with(cx, |r, _| {
            assert_eq!(
                r.unlock_queue_modal().map(|(id, _)| id),
                Some(queue_id),
                "unrelated same-window VaultUnlocked must not close UnlockQueue modal"
            );
            assert!(
                !r.pending.is_empty(),
                "unrelated same-window VaultUnlocked must not cancel queued pending connects"
            );
            assert!(
                !r.modals.iter().any(|m| m.id == standalone_id),
                "standalone Unlock modal must still close on same-window VaultUnlocked"
            );
            assert_eq!(r.modals.len(), 1);
        });

        // Unlocking from the UnlockQueue modal itself must still resume pending and close it.
        root.update_in(cx, |r, window, cx| {
            r.handle_request(
                crate::app::AppRequest::VaultUnlocked,
                Some(queue_id),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        root.read_with(cx, |r, _| {
            assert!(r.unlock_queue_modal().is_none());
            assert!(r.pending.is_empty());
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn background_window_modal_or_deactivation_preserves_other_window_drag(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{VisualTestContext, px, size};

        let w1 = cx.add_window(super::Root::new_ready_for_test);
        let w2 = cx.add_window(|w, cx| {
            let mut r = super::Root::new(w, cx, Vec::new(), true);
            r.initial = None;
            r.sidebar_visible = false;
            r
        });
        cx.run_until_parked();

        let _ = w1.update(cx, |r, window, cx| {
            add_test_notice_tab(r, "w1-t1", window, cx);
            add_test_notice_tab(r, "w1-t2", window, cx);
        });
        let _ = w2.update(cx, |r, window, cx| {
            add_test_notice_tab(r, "w2-t1", window, cx);
            window.activate_window();
        });
        cx.run_until_parked();

        let mut vcx1 = VisualTestContext::from_window(w1.into(), cx);
        vcx1.simulate_resize(size(px(1200.0), px(700.0)));
        vcx1.refresh().expect("draw w1");

        let tab0_center = vcx1.read(|app| {
            let r1 = w1.entity(app).expect("r1").read(app);
            r1.tab_bounds_for_test(0).expect("tab 0 bounds").center()
        });

        // Start an active GPUI TabDrag owned by Window 1 while Window 2 is active, then activate
        // Window 1 so Window 2's `observe_window_activation` deactivation branch runs.
        vcx1.simulate_mouse_down(
            tab0_center,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx1.simulate_mouse_move(
            gpui::point(tab0_center.x + px(16.0), tab0_center.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        assert!(
            vcx1.read(|app| app.has_active_drag()),
            "Window 1 tab drag must be active"
        );
        let _ = w1.update(&mut vcx1, |_, window, _| {
            window.activate_window();
        });
        vcx1.run_until_parked();
        assert!(
            vcx1.read(|app| app.has_active_drag()),
            "deactivating non-owning Window 2 must not cancel Window 1's active drag"
        );

        // Opening a modal in background Window 2 must NOT cancel Window 1's active drag.
        let _ = w2.update(&mut vcx1, |r2, window, cx| {
            r2.open_dialog(DialogKind::About, window, cx);
            assert_eq!(r2.modals.len(), 1);
        });
        assert!(
            vcx1.read(|app| app.has_active_drag()),
            "push_modal in background Window 2 must not cancel Window 1's active drag"
        );

        // Calling cancel_pane_drag on background Window 2 must NOT cancel Window 1's active drag.
        let _ = w2.update(&mut vcx1, |r2, window, cx| {
            r2.cancel_pane_drag(window, cx);
        });
        assert!(
            vcx1.read(|app| app.has_active_drag()),
            "cancel_pane_drag in background Window 2 must not cancel Window 1's active drag"
        );

        // Opening a modal in the drag-owning Window 1 MUST cancel its own active drag.
        let _ = w1.update(&mut vcx1, |r1, window, cx| {
            r1.open_dialog(DialogKind::About, window, cx);
            assert_eq!(r1.modals.len(), 1);
        });
        assert!(
            !vcx1.read(|app| app.has_active_drag()),
            "push_modal in drag-owning Window 1 must cancel its active drag"
        );

        // Dismiss Window 1's modal, start a fresh drag in Window 1, and verify that deactivating
        // the drag-owning Window 1 itself still cancels its own drag.
        let _ = w1.update(&mut vcx1, |r1, window, cx| {
            let id = r1.modals[0].id;
            r1.remove_modal(id, window, cx);
        });
        vcx1.refresh().expect("redraw w1");
        vcx1.simulate_mouse_down(
            tab0_center,
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        vcx1.simulate_mouse_move(
            gpui::point(tab0_center.x + px(16.0), tab0_center.y),
            gpui::MouseButton::Left,
            gpui::Modifiers::none(),
        );
        assert!(
            vcx1.read(|app| app.has_active_drag()),
            "second Window 1 tab drag must be active"
        );
        vcx1.deactivate_window();
        vcx1.run_until_parked();
        assert!(
            !vcx1.read(|app| app.has_active_drag()),
            "deactivating drag-owning Window 1 must cancel its own active drag"
        );
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn c7_split_of_independent_non_files_ssh_pane_stays_independent(cx: &mut gpui::TestAppContext) {
        use gpui::{VisualTestContext, px, size};
        use nekoterm_store::model::SshSession;
        use nekoterm_store::{Bookmark, Session};

        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(super::Root::new_ready_for_test);
        cx.simulate_resize(size(px(1200.0), px(700.0)));
        cx.run_until_parked();

        root.update_in(cx, |r, window, cx| {
            let bm = Bookmark::new(
                "host.example",
                Session::Ssh(SshSession {
                    host: "host.example".into(),
                    port: 22,
                    username: "user".into(),
                    ..Default::default()
                }),
            );
            let bm = crate::app::services(cx)
                .unwrap()
                .store()
                .create_bookmark(bm)
                .unwrap();

            let mut start = test_ssh_start("host.example", Some(&bm.id));
            start.force_new_connection = true;
            let parent_id = r
                .open_ssh_at(
                    start,
                    Default::default(),
                    Default::default(),
                    None,
                    super::Placement::NewTab,
                    window,
                    cx,
                )
                .expect("open parent ssh");
            let parent_view = match &r.ws.pane(parent_id).unwrap().view {
                super::Pane::Ssh(v) => v.clone(),
                _ => panic!("expected ssh pane"),
            };
            assert!(parent_view.read(cx).is_independent());

            let svc = crate::app::services(cx).unwrap();
            let prepared = crate::connect::flow::prepare(&svc, &bm.id, &Default::default(), None);
            let fp = prepared.trust().map(|t| t.fingerprint.clone());
            if let Some(ps) = r.pane_any_mut(parent_id) {
                ps.fingerprint = fp.clone();
            }
            let before_count = r.ws.tabs[0].all_panes().len();
            r.on_prepared(
                bm.id.clone(),
                super::Dest::Split {
                    target: parent_id,
                    axis: super::Axis::Horizontal,
                },
                fp,
                false,
                prepared,
                window,
                cx,
            );
            let panes = r.ws.tabs[0].all_panes();
            assert_eq!(panes.len(), before_count + 1);
            let child_id = panes.into_iter().find(|id| *id != parent_id).unwrap();
            let child_view = match &r.ws.pane(child_id).unwrap().view {
                super::Pane::Ssh(v) => v.clone(),
                _ => panic!("expected child ssh pane"),
            };
            assert!(
                child_view.read(cx).is_independent(),
                "C7: split of independent SSH pane must stay independent even when non-Files"
            );
        });
    }

    #[cfg(not(windows))]
    #[gpui::test]
    fn g5_connect_pane_with_mode_marks_remote_desktop_for_reconnect(cx: &mut gpui::TestAppContext) {
        use crate::remote_desktop_view::{
            RemoteDesktopPlan, RemoteDesktopView, RemoteDesktopViewEvent,
        };
        use gpui::{VisualTestContext, px, size};
        use nekoterm_core::remote_desktop::RemoteDesktopProtocol;

        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(super::Root::new_ready_for_test);
        cx.simulate_resize(size(px(1200.0), px(700.0)));
        cx.run_until_parked();

        let pane_and_view = root.update_in(cx, |r, window, cx| {
            let bm = nekoterm_store::Bookmark::new(
                "rdp",
                nekoterm_store::Session::Vnc(nekoterm_store::model::VncSession {
                    host: "127.0.0.1".into(),
                    port: 5900,
                    ..Default::default()
                }),
            );
            let bm = crate::app::services(cx)
                .unwrap()
                .store()
                .create_bookmark(bm)
                .unwrap();

            // Start as RDP with a username and no password -> enters Phase::NeedPassword (live,
            // non-down, with restart_guard disarmed) so restart() is rejected unless mark_reconnect()
            // was called.
            let plan = RemoteDesktopPlan {
                protocol: RemoteDesktopProtocol::Rdp,
                host: "127.0.0.1".into(),
                port: 3389,
                username: "alice".into(),
                domain: None,
                password: None,
                width: 800,
                height: 600,
                view_only: false,
                scale_to_fit: false,
                tls_accept_self_signed: false,
                security_mode: nekoterm_core::remote_desktop::RdpSecurityMode::Auto,
                clipboard_mode: nekoterm_core::remote_desktop::RdpClipboardMode::Off,
                dynamic_resize: true,
                label: "rdp".into(),
                bookmark_id: Some(bm.id.clone()),
                trust: None,
                terminal: Default::default(),
                notices: Vec::new(),
                private: false,
            };
            let settings = r.term_settings(&Default::default(), cx);
            let tid = r.theme_id_of(&Default::default(), None, true).to_string();
            let theme = r.renderer_theme(&tid, settings.min_contrast);
            let view = cx.new(|cx| RemoteDesktopView::new(plan, settings, theme, None, window, cx));
            let id = crate::ui::panes::PaneId::alloc();
            let sub = cx.subscribe_in(&view, window, |_, _, _: &RemoteDesktopViewEvent, _, _| {});
            let svc = crate::app::services(cx).unwrap();
            let fp = crate::connect::flow::prepare(&svc, &bm.id, &Default::default(), None)
                .trust()
                .map(|t| t.fingerprint.clone());
            assert!(r.push_tab(
                id,
                super::Pane::RemoteDesktop(view.clone()),
                "rdp".into(),
                Some(bm.id.clone()),
                Default::default(),
                Default::default(),
                None,
                sub,
                super::Placement::NewTab,
                window,
                cx,
            ));
            if let Some(ps) = r.pane_any_mut(id) {
                ps.fingerprint = fp;
            }
            assert!(view.read(cx).has_prompt());
            r.connect_pane_with_mode(id, false, false, window, cx);
            (id, view)
        });
        cx.run_until_parked();
        root.read_with(cx, |_, cx| {
            assert!(
                !pane_and_view.1.read(cx).has_prompt(),
                "G5: connect_pane_with_mode must call mark_reconnect so restart transitions off NeedPassword"
            );
        });
    }
}

#[cfg(all(test, not(windows)))]
mod cmd_f_routing_tests {
    use super::*;
    use crate::session::{EventSource, Session, SessionEvent};
    use gpui::{KeyDownEvent, Keystroke, Modifiers, TestAppContext, VisualTestContext, size};
    use nekoterm_core::ssh::sftp::TransferQueue;
    use std::sync::mpsc::{Receiver, channel};

    struct NullSession;
    impl Session for NullSession {
        fn write(&self, _data: &[u8]) {}
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {}
    }

    struct NullEvents(Receiver<SessionEvent>);
    impl EventSource for NullEvents {
        fn recv(&mut self) -> Option<SessionEvent> {
            self.0.recv().ok()
        }
    }

    #[gpui::test]
    fn cmd_f_routes_to_focused_files_filter_and_not_terminal_find(cx: &mut TestAppContext) {
        let (root, cx): (_, &mut VisualTestContext) = cx.add_window_view(Root::new_for_test);
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();

        // 1. Add a terminal tab, docked LocalView, and a tabbed Files pane.
        let (_tx, rx) = channel();
        let (term, local_view, tabbed_files, tabbed_files_pane_id, term_pane_id) =
            cx.update(|window, cx| {
                let term = cx.new(|cx| {
                    TerminalView::from_connected_with(
                        crate::view::TermSettings::default(),
                        Arc::new(Theme::default()),
                        "term".into(),
                        Connected {
                            session: Arc::new(NullSession),
                            events: Box::new(NullEvents(rx)),
                        },
                        None,
                        80,
                        24,
                        cx,
                    )
                });
                let queue = TransferQueue::new(Default::default()).expect("queue");
                let tabbed_files = cx.new(|cx| {
                    crate::files::FilesView::new("tab-host".into(), queue, false, None, cx)
                });
                let start = SshStart::from_args_in(
                    &SshArgs {
                        target: "tab-host".into(),
                        ..Default::default()
                    },
                    || Ok(Arc::new(nekoterm_core::ssh::SshConfig::default())),
                )
                .expect("ssh start");
                let ssh_files =
                    cx.new(|cx| SshView::new_files_for_test(start, tabbed_files.clone(), cx));

                let (term_id, files_id, local_view) = root.update(cx, |r, cx| {
                    let term_id = PaneId::alloc();
                    let t_sub = cx.subscribe(&term, |_, _, _, _| {});
                    r.push_tab(
                        term_id,
                        Pane::Local(term.clone()),
                        "term".into(),
                        None,
                        Layers::default(),
                        LogMeta::default(),
                        None,
                        t_sub,
                        Placement::NewTab,
                        window,
                        cx,
                    );
                    let files_id = PaneId::alloc();
                    let f_sub = cx.subscribe(&ssh_files, |_, _, _, _| {});
                    r.push_tab(
                        files_id,
                        Pane::Ssh(ssh_files.clone()),
                        "files".into(),
                        None,
                        Layers::default(),
                        LogMeta::default(),
                        None,
                        f_sub,
                        Placement::NewTab,
                        window,
                        cx,
                    );
                    r.panel.sides = crate::left_panel::Sides {
                        left: Some(crate::left_panel::PanelMode::LOCAL_FILES),
                        right: None,
                        bottom: None,
                    };
                    r.sidebar_visible = true;
                    r.ensure_local(window, cx);
                    let local_view = r.local.as_ref().expect("local view").0.clone();
                    (term_id, files_id, local_view)
                });
                window.refresh();
                (term, local_view, tabbed_files, files_id, term_id)
            });
        cx.run_until_parked();

        let cmd_f = || KeyDownEvent {
            keystroke: Keystroke {
                modifiers: if cfg!(target_os = "macos") {
                    Modifiers::command()
                } else {
                    Modifiers {
                        control: true,
                        shift: true,
                        ..Modifiers::none()
                    }
                },
                key: "f".into(),
                key_char: None,
            },
            is_held: false,
        };

        // Case A: Docked LocalView focused -> Find action focuses LocalView filter, NOT terminal Find.
        cx.update(|window, cx| {
            let term_tab = root
                .read(cx)
                .ws
                .tab_index_of(term_pane_id)
                .expect("term tab");
            root.update(cx, |r, cx| {
                r.select(term_tab, window, cx);
                r.focus_dock(window, cx);
            });
            window.refresh();
        });
        cx.run_until_parked();

        cx.simulate_event(cmd_f());
        cx.run_until_parked();
        cx.update(|window, cx| {
            let local_filter = local_view.read(cx).filter_focus(cx);
            assert!(
                local_filter.is_focused(window),
                "Find in docked LocalView must focus its filter field"
            );
            assert!(
                !term.read(cx).find_open(),
                "Terminal Find must stay closed when dock LocalView is focused"
            );
            assert!(
                root.read(cx).toasts.read(cx).items().is_empty(),
                "No 'no terminal text' toast should appear"
            );
        });

        // Case B: Tabbed Files pane active & focused -> Find action focuses tabbed Files filter.
        cx.update(|window, cx| {
            let files_tab = root
                .read(cx)
                .ws
                .tab_index_of(tabbed_files_pane_id)
                .expect("files tab");
            root.update(cx, |r, cx| {
                r.select(files_tab, window, cx);
                r.intent = Some(Intent::ActivePane);
                r.sync_focus(window, cx);
            });
            window.refresh();
        });
        cx.run_until_parked();

        cx.simulate_event(cmd_f());
        cx.run_until_parked();
        cx.update(|window, cx| {
            let files_filter = tabbed_files.read(cx).filter_focus(cx);
            assert!(
                files_filter.is_focused(window),
                "Find in tabbed Files pane must focus its filter field"
            );
            assert!(!term.read(cx).find_open());
            assert!(
                root.read(cx).toasts.read(cx).items().is_empty(),
                "No 'no terminal text' toast should appear in tabbed Files pane"
            );
        });

        // Case C: Terminal tab active & focused -> Find action opens terminal Find.
        cx.update(|window, cx| {
            let term_tab = root
                .read(cx)
                .ws
                .tab_index_of(term_pane_id)
                .expect("term tab");
            root.update(cx, |r, cx| {
                r.select(term_tab, window, cx);
                r.intent = Some(Intent::ActivePane);
                r.sync_focus(window, cx);
            });
            window.refresh();
        });
        cx.run_until_parked();

        cx.simulate_event(cmd_f());
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert!(
                term.read(cx).find_open(),
                "Find in a terminal tab must still open terminal Find"
            );
        });
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_regressions {
    use super::*;
    use crate::app::{KeymapGlobal, ProfilesGlobal, SettingsGlobal, ThemesGlobal};
    use crate::session::{EventSource, Session, SessionEvent};
    use alacritty_terminal::grid::Dimensions;
    use std::sync::mpsc::{Receiver, Sender, channel};

    struct NullSession;
    impl Session for NullSession {
        fn write(&self, _data: &[u8]) {}
        fn resize(&self, _cols: u16, _rows: u16) {}
        fn close(&self) {}
    }

    struct Events(Receiver<SessionEvent>);
    impl EventSource for Events {
        fn recv(&mut self) -> Option<SessionEvent> {
            self.0.recv().ok()
        }
    }

    fn make_test_root(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<Root>, &mut gpui::VisualTestContext) {
        let store = nekoterm_store::Store::open_in_memory().expect("in-memory store");
        let services = Services::new(store);
        let themes = Arc::new(nekoterm_store::theme::builtin_themes());
        let palette = Palette::from_theme(&themes[0]);
        cx.update(|cx| {
            cx.set_global(services);
            cx.set_global(palette);
            cx.set_global(SettingsGlobal(Arc::new(AppSettings::default())));
            cx.set_global(ThemesGlobal(themes.clone()));
            cx.set_global(ProfilesGlobal(Arc::new(Vec::new())));
            cx.set_global(KeymapGlobal(Keymap::default()));
        });
        let (root, vcx): (Entity<Root>, &mut gpui::VisualTestContext) =
            cx.add_window_view(Root::new_for_test);
        vcx.simulate_resize(gpui::size(px(1000.0), px(640.0)));
        vcx.update(|w, _| w.activate_window());
        vcx.run_until_parked();
        (root, vcx)
    }

    fn add_null_terminal_tab(
        root: &Entity<Root>,
        vcx: &mut gpui::VisualTestContext,
        title: &str,
    ) -> (PaneId, Entity<TerminalView>, Sender<SessionEvent>) {
        let (tx, rx) = channel();
        let mut term_out = None;
        let pane_id = PaneId::alloc();
        root.update_in(vcx, |r, window, cx| {
            let settings = r.term_settings(&Layers::default(), cx);
            let theme = r.renderer_theme(&r.settings.theme_id.clone(), settings.min_contrast);
            let view = cx.new(|cx| {
                TerminalView::from_connected_with(
                    settings,
                    theme,
                    title.into(),
                    crate::session::Connected {
                        session: Arc::new(NullSession),
                        events: Box::new(Events(rx)),
                    },
                    None,
                    80,
                    24,
                    cx,
                )
            });
            term_out = Some(view.clone());
            let sub = cx.subscribe_in(&view, window, move |this, _v, ev, window, cx| match ev {
                ViewEvent::TitleChanged => this.pane_title_changed(pane_id, window, cx),
                ViewEvent::ScrollChanged
                    if this.ws.is_active(pane_id) && crate::status_bar::enabled(&this.settings) =>
                {
                    cx.notify();
                }
                _ => {}
            });
            r.push_tab(
                pane_id,
                Pane::Local(view),
                title.into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::NewTab,
                window,
                cx,
            );
        });
        (pane_id, term_out.expect("term"), tx)
    }

    fn split_null_terminal_pane(
        root: &Entity<Root>,
        vcx: &mut gpui::VisualTestContext,
        target: PaneId,
        title: &str,
    ) -> (PaneId, Sender<SessionEvent>) {
        let (tx, rx) = channel();
        let pane_id = PaneId::alloc();
        root.update_in(vcx, |r, window, cx| {
            let settings = r.term_settings(&Layers::default(), cx);
            let theme = r.renderer_theme(&r.settings.theme_id.clone(), settings.min_contrast);
            let view = cx.new(|cx| {
                TerminalView::from_connected_with(
                    settings,
                    theme,
                    title.into(),
                    crate::session::Connected {
                        session: Arc::new(NullSession),
                        events: Box::new(Events(rx)),
                    },
                    None,
                    80,
                    24,
                    cx,
                )
            });
            let sub = cx.subscribe_in(&view, window, move |_this, _v, _ev, _w, _cx| {});
            r.push_tab(
                pane_id,
                Pane::Local(view),
                title.into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::Split {
                    target,
                    axis: Axis::Horizontal,
                },
                window,
                cx,
            );
        });
        (pane_id, tx)
    }

    #[gpui::test]
    fn pane_close_on_unfocused_pane_in_broadcast_keeps_active_and_broadcast(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, vcx) = make_test_root(cx);
        let (a, _, _tx_a) = add_null_terminal_tab(&root, vcx, "A");
        let (b, _tx_b) = split_null_terminal_pane(&root, vcx, a, "B");
        let (c, _tx_c) = split_null_terminal_pane(&root, vcx, b, "C");
        root.update_in(vcx, |r, window, cx| {
            r.pane_clicked(a, window, cx);
            r.toggle_broadcast(crate::ui::broadcast::Scope::Tab, window, cx);
            assert_eq!(r.ws.active_pane_id(), Some(a));
            assert_eq!(
                crate::window_hub::global_broadcast(cx).scope(),
                Some(crate::ui::broadcast::Scope::Tab)
            );
            // Disable confirm_on_close so clicking pane-close closes B directly.
            let mut s = (*r.settings).clone();
            s.confirm_on_close = false;
            r.settings = Arc::new(s);
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let close_b = vcx
            .debug_bounds(Box::leak(
                format!("pane-close-{}", b.raw()).into_boxed_str(),
            ))
            .expect("pane-close button bounds for B");
        vcx.simulate_click(close_b.center(), gpui::Modifiers::none());
        vcx.run_until_parked();

        root.read_with(vcx, |r, app| {
            assert!(r.ws.pane(b).is_none(), "pane B should be closed");
            assert!(r.ws.pane(c).is_some(), "pane C should remain");
            assert_eq!(
                r.ws.active_pane_id(),
                Some(a),
                "active pane A must not lose focus when closing unfocused B"
            );
            assert_eq!(
                crate::window_hub::global_broadcast(app).scope(),
                Some(crate::ui::broadcast::Scope::Tab),
                "broadcast must remain running"
            );
        });
    }

    #[gpui::test]
    fn pane_zoom_on_unfocused_pane_while_prompt_active_refuses_without_stealing_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, vcx) = make_test_root(cx);
        let a = PaneId::alloc();
        root.update_in(vcx, |r, window, cx| {
            let ssh = cx.new(|cx| SshView::new_with_prompt_for_test("host-a", window, cx));
            let sub = cx.subscribe_in(&ssh, window, |_, _, _, _, _| {});
            r.push_tab(
                a,
                Pane::Ssh(ssh),
                "A".into(),
                None,
                Layers::default(),
                LogMeta::default(),
                None,
                sub,
                Placement::NewTab,
                window,
                cx,
            );
        });
        let (b, _tx_b) = split_null_terminal_pane(&root, vcx, a, "B");
        root.update_in(vcx, |r, window, cx| {
            r.pane_clicked(a, window, cx);
            assert_eq!(r.ws.active_pane_id(), Some(a));
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        let zoom_b = vcx
            .debug_bounds(Box::leak(format!("pane-zoom-{}", b.raw()).into_boxed_str()))
            .expect("pane-zoom button bounds for B");
        vcx.simulate_click(zoom_b.center(), gpui::Modifiers::none());
        vcx.run_until_parked();

        root.read_with(vcx, |r, _| {
            assert_eq!(
                r.ws.active_pane_id(),
                Some(a),
                "refused zoom on B must not steal focus from prompt pane A"
            );
            assert_eq!(r.ws.tabs[r.ws.active].zoomed, None);
        });
    }

    #[gpui::test]
    fn tab_picker_updates_keyboard_gate_on_open_and_escape(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (_id, _term, _tx) = add_null_terminal_tab(&root, vcx, "one");
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            assert!(crate::ui::focus::terminal_accepts_input(window, cx));
            assert!(crate::ui::focus::terminal_accepts_click(window, cx));
        });

        root.update_in(vcx, |r, window, cx| {
            r.open_tab_picker(gpui::point(px(20.0), px(20.0)), window, cx);
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            assert!(
                !crate::ui::focus::terminal_accepts_click(window, cx),
                "terminal must not accept clicks while tab picker is open"
            );
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();

        vcx.update(|window, cx| {
            assert!(
                crate::ui::focus::terminal_accepts_input(window, cx),
                "terminal must accept input immediately after Escape closes tab picker"
            );
            assert!(
                crate::ui::focus::terminal_accepts_click(window, cx),
                "terminal must accept clicks immediately after Escape closes tab picker"
            );
        });
    }

    #[gpui::test]
    fn a_dialog_publishes_its_own_windows_gate_and_closing_it_clears_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, vcx) = make_test_root(cx);
        let (_id, _term, _tx) = add_null_terminal_tab(&root, vcx, "one");
        vcx.run_until_parked();
        root.update_in(vcx, |r, window, cx| {
            r.open_dialog(DialogKind::About, window, cx);
        });
        vcx.update(|window, cx| {
            let (owner, modals_open, dialog_open) =
                crate::ui::focus::WindowGates::read(window, cx, |g| {
                    let g = g.expect("this window published a gate");
                    (g.owner, g.modals_open, g.dialog_open)
                });
            assert!(matches!(owner, Some(Layer::Modal(_))));
            assert!(modals_open && dialog_open);
            assert!(!crate::ui::focus::terminal_accepts_input(window, cx));
            // Another window's gate is not this one's: a window that never published accepts.
            let other =
                crate::ui::focus::WindowGates::read_id(gpui::WindowId::from(u64::MAX), cx, |g| {
                    g.is_none()
                });
            assert!(other);
        });
        let id = root.read_with(vcx, |r, _| r.modals[0].id);
        root.update_in(vcx, |r, window, cx| r.remove_modal(id, window, cx));
        vcx.update(|window, cx| {
            assert!(crate::ui::focus::terminal_accepts_input(window, cx));
            let open = crate::ui::focus::WindowGates::read(window, cx, |g| {
                g.is_some_and(|g| g.modals_open || g.dialog_open)
            });
            assert!(!open);
        });
    }

    #[gpui::test]
    fn a_press_in_the_panes_takes_the_keyboard_from_the_sidebar_even_when_it_focuses_nothing(
        cx: &mut gpui::TestAppContext,
    ) {
        let (root, vcx) = make_test_root(cx);
        let (_id, _term, _tx) = add_null_terminal_tab(&root, vcx, "one");
        vcx.run_until_parked();
        root.update_in(vcx, |r, window, cx| {
            // The user has the keyboard in the sidebar (a click or the focus-sidebar shortcut).
            r.sidebar_visible = true;
            r.key_home = Home::Sidebar;
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Sidebar);
            // A press on a divider or a float header: no view takes gpui focus.
            r.pointer_in(Region::Panes, window, cx);
            assert_eq!(r.key_home, Home::Panes);
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Terminal);
            // A press on a label in the AI drawer puts it there; one in the panes takes it back.
            r.ai_panel_visible = true;
            r.pointer_in(Region::AiPanel, window, cx);
            assert_eq!(r.focus_state(window, cx).owner(), Layer::AiPanel);
            r.pointer_in(Region::Panes, window, cx);
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Terminal);
        });
        vcx.run_until_parked();
        root.read_with(vcx, |r, _| assert_eq!(r.key_home, Home::Panes));
    }

    #[gpui::test]
    fn a_press_in_the_panes_under_a_dialog_leaves_the_home_alone(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (_id, _term, _tx) = add_null_terminal_tab(&root, vcx, "one");
        vcx.run_until_parked();
        root.update_in(vcx, |r, window, cx| {
            r.sidebar_visible = true;
            r.key_home = Home::Sidebar;
            r.open_dialog(DialogKind::About, window, cx);
            let before = r.key_home;
            r.pointer_in(Region::Panes, window, cx);
            assert_eq!(r.key_home, before, "the dialog keeps the keyboard");
            assert!(matches!(r.focus_state(window, cx).owner(), Layer::Modal(_)));
        });
    }

    #[gpui::test]
    fn focus_state_reads_the_shown_home_not_the_raw_one(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (_id, _term, _tx) = add_null_terminal_tab(&root, vcx, "one");
        vcx.run_until_parked();
        root.update_in(vcx, |r, window, cx| {
            r.key_home = Home::Sidebar;
            r.sidebar_visible = false;
            assert_eq!(
                r.focus_state(window, cx).owner(),
                Layer::Terminal,
                "a hidden sidebar cannot keep the keyboard"
            );
            r.ai_panel_visible = false;
            r.key_home = Home::AiPanel;
            assert_eq!(r.focus_state(window, cx).owner(), Layer::Terminal);
        });
    }

    #[gpui::test]
    fn status_bar_updates_scrollback_and_clears_on_bottom(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (id, term, tx) = add_null_terminal_tab(&root, vcx, "scroll");
        root.update_in(vcx, |r, window, cx| {
            let mut s = (*r.settings).clone();
            crate::status_bar::set_enabled(&mut s, true);
            r.settings = Arc::new(s);
            r.pane_clicked(id, window, cx);
            cx.notify();
        });
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();
        // Feed enough lines so the terminal builds scrollback history.
        let mut payload = String::new();
        for i in 0..80 {
            payload.push_str(&format!("line {i}\r\n"));
        }
        let _ = tx.send(SessionEvent::Output(payload.into_bytes().into()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ready = term.read_with(vcx, |t, _| {
                t.terminal()
                    .is_some_and(|tv| tv.term.lock().grid().history_size() >= 20)
            });
            if ready {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "scrollback history did not arrive"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
            vcx.run_until_parked();
        }
        vcx.run_until_parked();
        vcx.update(|w, _| w.refresh());
        vcx.run_until_parked();

        root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            assert_eq!(m.scrollback, None);
        });
        assert!(vcx.debug_bounds("sb-scrollback").is_none());

        // Scroll up via Shift+PageUp -> ViewEvent::ScrollChanged triggers status bar update
        // without any manual refresh.
        vcx.simulate_keystrokes("shift-pageup");
        vcx.run_until_parked();

        let off = term.read_with(vcx, |t, _| t.scrollback_offset());
        assert!(off > 0, "expected positive scrollback offset, got {off}");
        root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            assert_eq!(
                m.scrollback.as_deref(),
                Some(format!("\u{2191}{off}").as_str())
            );
        });
        assert!(
            vcx.debug_bounds("sb-scrollback").is_some(),
            "scrollback badge must render in status bar after scrolling up"
        );

        // Return to bottom by sending a key -> scrollback badge clears.
        vcx.simulate_keystrokes("a");
        vcx.run_until_parked();

        assert_eq!(term.read_with(vcx, |t, _| t.scrollback_offset()), 0);
        root.read_with(vcx, |r, cx| {
            let m = r.status_bar_model(cx).expect("status bar enabled");
            assert_eq!(m.scrollback, None);
        });
    }

    #[gpui::test]
    fn batch_close_aborts_when_anchor_tab_closes_before_confirm(cx: &mut gpui::TestAppContext) {
        let (root, vcx) = make_test_root(cx);
        let (_p1, _, _tx1) = add_null_terminal_tab(&root, vcx, "T1");
        let (_p2, _, _tx2) = add_null_terminal_tab(&root, vcx, "T2");
        let (_p3, _, _tx3) = add_null_terminal_tab(&root, vcx, "T3");

        let t1_id = root.read_with(vcx, |r, _| r.ws.tabs[0].id);
        let t2_id = root.read_with(vcx, |r, _| r.ws.tabs[1].id);
        let t3_id = root.read_with(vcx, |r, _| r.ws.tabs[2].id);

        // Open confirm dialog for closing others while keeping T1.
        root.update_in(vcx, |r, window, cx| {
            r.request_close_tabs(t1_id, vec![t2_id, t3_id], "Close other tabs", window, cx);
            assert_eq!(r.modals.len(), 1);
            // T1 closes before user confirms.
            r.close_tab(0, window, cx);
            assert_eq!(r.ws.tabs.len(), 2);
        });
        vcx.run_until_parked();

        // User confirms the stale dialog (Enter confirms the ConfirmDialog).
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();

        root.read_with(vcx, |r, _| {
            assert_eq!(
                r.ws.tabs.len(),
                2,
                "remaining tabs must not be closed if anchor tab T1 vanished"
            );
        });
        vcx.read(|cx| {
            assert!(!crate::window_hub::is_quitting(cx), "app must not quit");
        });
    }
}

#[cfg(all(test, not(windows)))]
mod gpui_tests {
    use super::*;
    use gpui::{MouseButton, TestAppContext, VisualTestContext, point, size};

    fn open_test_root(cx: &mut TestAppContext) -> (Entity<Root>, &mut VisualTestContext) {
        let (root, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|w, cx| Root::new_shell_init(w, cx, true));
        let store = Store::open_in_memory().expect("store");
        let svc = Services::new(store);
        cx.update(|window, app| {
            app.set_global(svc);
            root.update(app, |r, cx| {
                r.phase = Phase::Ready;
                r.sync_focus(window, cx);
            });
        });
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        cx.run_until_parked();
        (root, cx)
    }

    #[gpui::test]
    fn dialogs_open_matches_backdrop_dismisses_policy(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        let confirm = DialogKind::Confirm(app::ConfirmSpec {
            title: "Confirm".into(),
            message: "Proceed?".into(),
            confirm_label: "OK".into(),
            danger: false,
            starts_on_confirm: false,
            unattended: false,
            quiet_period: false,
            alt: None,
            details: Vec::new(),
            require_phrase: None,
            then: Rc::new(|_, _| {}),
        });
        let unlock = DialogKind::Unlock {
            reason: "Unlock".into(),
        };
        let editor = DialogKind::Editor(EditTarget::New {
            group_id: None,
            prefill: None,
        });
        let about = DialogKind::About;
        let settings = DialogKind::Settings(SettingsSection::Appearance);
        let settings_quick_new = DialogKind::SettingsQuickNew;
        let drop_upload = DialogKind::DropUpload(crate::drop_upload_dialog::DropUploadSpec {
            host_label: "web-01".into(),
            summary: "notes.txt".into(),
            folder_count: 0,
            initial_dir: crate::drop_escape::DropTargetDir {
                path: "/tmp".into(),
                source: crate::drop_escape::DropDirSource::ReportedCwd,
            },
            on_upload: Rc::new(|_, _, _| {}),
            on_paste: Rc::new(|_, _| {}),
        });

        for (label, expected, kind) in [
            (
                "confirm",
                crate::dialogs::backdrop_dismisses(&confirm),
                confirm,
            ),
            (
                "unlock",
                crate::dialogs::backdrop_dismisses(&unlock),
                unlock,
            ),
            (
                "editor",
                crate::dialogs::backdrop_dismisses(&editor),
                editor,
            ),
            ("about", crate::dialogs::backdrop_dismisses(&about), about),
            (
                "settings",
                crate::dialogs::backdrop_dismisses(&settings),
                settings,
            ),
            (
                "settings-quick-new",
                crate::dialogs::backdrop_dismisses(&settings_quick_new),
                settings_quick_new,
            ),
            (
                "drop-upload",
                crate::dialogs::backdrop_dismisses(&drop_upload),
                drop_upload,
            ),
        ] {
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    r.open_dialog(kind, window, cx);
                    let top = r.modals.last().expect(label);
                    assert_eq!(
                        top.dismiss.is_some(),
                        expected,
                        "{label} dismiss hook mismatch"
                    );
                    let id = top.id;
                    r.remove_modal(id, window, cx);
                });
            });
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn reveal_dock_files_preserves_saved_preferences(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.sidebar_pref = false;
                r.sidebar_visible = false;
                let local_with_bookmarks = crate::left_panel::PanelMode::pair(
                    crate::left_panel::View::Bookmarks,
                    crate::left_panel::View::LocalFiles,
                );
                let saved = crate::left_panel::Sides {
                    left: Some(local_with_bookmarks),
                    right: None,
                    bottom: None,
                };
                r.panel.sides = saved;
                r.panel_saved = saved;
                r.prefer_bookmarks = true;

                r.reveal_dock_files(window, cx);

                assert!(r.sidebar_visible);
                assert!(r.files_reveal_opened_sidebar);
                assert!(!r.sidebar_pref, "saved sidebar_pref must stay false");
                // This computer stays on screen with Server under it, for now only.
                assert_eq!(
                    r.panel.sides.left,
                    Some(crate::left_panel::PanelMode::BOTH_BROWSERS)
                );
                assert_eq!(r.panel_saved, saved);
                assert!(
                    !r.prefer_bookmarks,
                    "Files must not be folded in short windows"
                );
            });
        });
    }

    #[gpui::test]
    fn pending_drop_uploads_surface_in_close_decisions_and_last_tab_check(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        let host = files_toggle::HostKey::Target {
            user: "ops".into(),
            host: "web.example".into(),
            port: 22,
            private: false,
        };
        let dest = nekoterm_store::Destination::new("web.example", 22, "ops");

        cx.update(|_window, app| {
            root.update(app, |r, cx| {
                // Baseline: nothing queued -> Close / false / None.
                assert_eq!(
                    board::CloseDecision::merge(r.transfer_close_decisions(cx)),
                    board::CloseDecision::Close
                );
                assert!(!r.has_active_docked_transfers_on_last_tab(cx));
                assert!(r.transfers_note(&[], cx).is_none());

                // 1) A PendingDropUpload queued in Root::pending_drop_uploads blocks silent close
                //    in quit/window-close decisions, last-tab transfer check, and transfers_note.
                r.pending_drop_uploads
                    .entry(host.clone())
                    .or_default()
                    .push(left::PendingDropUpload {
                        expected_dest: dest.clone(),
                        target_dir: Some("/tmp".into()),
                        paths: vec![std::path::PathBuf::from("/local/file.txt")],
                        route: crate::transfer_strip::StripRoute::Server(None),
                    });
                assert_eq!(
                    board::CloseDecision::merge(r.transfer_close_decisions(cx)),
                    board::CloseDecision::Ask {
                        running: 0,
                        queued: 1,
                        paused: 0,
                        waiting: 0,
                        failed: 0,
                        edits: 0,
                        places: Vec::new(),
                    }
                );
                assert!(r.has_active_docked_transfers_on_last_tab(cx));
                assert!(
                    r.transfers_note(&[], cx)
                        .is_some_and(|s| s.contains("1 waiting"))
                );

                // Clear Root::pending_drop_uploads and attach a connecting dock whose FilesView
                // has not attached yet (`files: None`) with a queued PendingSshDropUpload.
                r.pending_drop_uploads.clear();
                let dock_ssh = cx.new(move |cx| {
                    let mut v = SshView::new_connecting_files_for_test("web.example", "ops", cx);
                    assert!(v.queue_drop_upload_for_reconnect(
                        dest,
                        Some("/tmp".into()),
                        vec![std::path::PathBuf::from("/local/file2.txt")],
                        crate::transfer_strip::StripRoute::Server(None),
                        cx,
                    ));
                    v
                });
                let dock_id = PaneId::alloc();
                r.docks.push(left::Dock {
                    id: dock_id,
                    owner: None,
                    host,
                    state: PaneState {
                        view: Pane::Ssh(dock_ssh.clone()),
                        title: "web.example".into(),
                        osc: String::new(),
                        bookmark_id: None,
                        fingerprint: None,
                        layers: Layers::default(),
                        log: LogMeta::default(),
                        private: false,
                        quick_text: None,
                        open_label: "web.example".into(),
                        activity: Default::default(),
                        history_target: None,
                        broadcast_opt_out: false,
                        origin: LocalOrigin::DefaultShell,
                        _sub: None,
                    },
                });
                assert!(dock_ssh.read(cx).files_view().is_none());
                assert_eq!(
                    board::CloseDecision::merge(r.transfer_close_decisions(cx)),
                    board::CloseDecision::Ask {
                        running: 0,
                        queued: 1,
                        paused: 0,
                        waiting: 0,
                        failed: 0,
                        edits: 0,
                        places: Vec::new(),
                    }
                );
                assert!(r.has_active_docked_transfers_on_last_tab(cx));
                assert!(
                    r.transfers_note(&[dock_id], cx)
                        .is_some_and(|s| s.contains("1 waiting"))
                );

                // Cancelling the queued upload restores clean close decisions.
                dock_ssh.update(cx, |v, cx| v.cancel_pending_drop_uploads(cx));
                assert_eq!(
                    board::CloseDecision::merge(r.transfer_close_decisions(cx)),
                    board::CloseDecision::Close
                );
                assert!(!r.has_active_docked_transfers_on_last_tab(cx));
                assert!(r.transfers_note(&[dock_id], cx).is_none());
            });
        });
    }

    #[gpui::test]
    fn left_click_inside_dismissable_modal_touches_idle_timer(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.open_dialog(DialogKind::About, window, cx);
            });
            crate::window_hub::set_idle_state_for_test(
                Instant::now() - Duration::from_secs(120),
                true,
                app,
            );
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();

        // Click near the center of the 1000x640 window (inside modal-dialog-wrap, which calls stop_propagation).
        cx.simulate_mouse_down(
            point(px(500.0), px(320.0)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.simulate_mouse_up(
            point(px(500.0), px(320.0)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();

        cx.read(|app| {
            let (last_activity, idle_locked) = crate::window_hub::idle_state_for_test(app);
            assert!(!idle_locked, "left click inside modal must call touch()");
            assert!(
                last_activity.elapsed() < Duration::from_secs(5),
                "last_activity must be refreshed"
            );
        });
        root.read_with(cx, |r, _| {
            assert_eq!(
                r.modals.len(),
                1,
                "click inside modal wrap must not dismiss modal"
            );
        });
    }

    #[gpui::test]
    fn connect_request_closes_quick_connect_underneath(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.open_quick_connect(None, window, cx);
                assert!(r.quick.is_some());
                r.open_dialog(
                    DialogKind::Editor(EditTarget::New {
                        group_id: None,
                        prefill: None,
                    }),
                    window,
                    cx,
                );
                r.handle_request(
                    AppRequest::Connect {
                        bookmark_id: "nonexistent".into(),
                        new_tab: true,
                    },
                    None,
                    window,
                    cx,
                );
                r.handle_request(AppRequest::CloseDialog, None, window, cx);
                assert!(
                    r.quick.is_none(),
                    "Quick Connect underneath must close on Connect"
                );
                assert_ne!(
                    r.focus_state(window, cx).owner(),
                    Layer::QuickConnect,
                    "Quick Connect must no longer own focus"
                );
            });
        });
    }

    #[gpui::test]
    fn e2e_paths_click_coordinates_hit_targets_at_1000x640(cx: &mut TestAppContext) {
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };

        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.open_dialog(
                    DialogKind::Settings(SettingsSection::Appearance),
                    window,
                    cx,
                );
            });
        });
        refresh(cx);
        // The page list positions the end-to-end scripts click before the list is scrolled
        // (e2e-paths, e2e-bindings, e2e-logging, e2e-quick-commands).
        for (name, x, y) in [
            ("Appearance", 159.0, 151.0),
            ("Background", 159.0, 184.0),
            ("Terminal", 159.0, 217.0),
            ("Shell", 159.0, 250.0),
            ("Window", 159.0, 283.0),
            ("Connections", 159.0, 316.0),
            ("Quick commands", 165.0, 392.0),
            ("Profiles", 159.0, 436.0),
            ("Logging", 161.0, 469.0),
            ("Security", 159.0, 502.0),
        ] {
            let at = cx
                .debug_bounds(Box::leak(format!("sec-{name}").into_boxed_str()))
                .unwrap_or_else(|| panic!("sec-{name} drawn"));
            assert!(at.contains(&point(px(x), px(y))), "sec-{name} {at:?}");
        }
        let kb = cx.debug_bounds("sec-Keybindings").expect("sec-Keybindings");
        assert!(kb.contains(&point(px(173.0), px(349.0))));

        cx.simulate_click(point(px(173.0), px(349.0)), gpui::Modifiers::none());
        refresh(cx);

        let chg_new_tab = cx
            .debug_bounds("key-change-new_tab")
            .expect("key-change-new_tab");
        assert!(chg_new_tab.contains(&point(px(756.0), px(288.0))));

        cx.simulate_click(point(px(756.0), px(288.0)), gpui::Modifiers::none());
        refresh(cx);
        cx.simulate_keystrokes("ctrl-shift-w");
        refresh(cx);
        let keep = cx.debug_bounds("key-keep").expect("key-keep");
        assert!(keep.contains(&point(px(577.0), px(223.0))));
        cx.simulate_click(point(px(577.0), px(223.0)), gpui::Modifiers::none());
        refresh(cx);

        let chg_new_tab2 = cx
            .debug_bounds("key-change-new_tab")
            .expect("key-change-new_tab after keep");
        assert!(chg_new_tab2.contains(&point(px(756.0), px(288.0))));
        cx.simulate_click(point(px(756.0), px(288.0)), gpui::Modifiers::none());
        refresh(cx);
        cx.simulate_keystrokes("alt-x");
        refresh(cx);
        let anyway = cx.debug_bounds("key-anyway").expect("key-anyway");
        assert!(anyway.contains(&point(px(327.0), px(242.0))));
        cx.simulate_click(point(px(327.0), px(242.0)), gpui::Modifiers::none());
        refresh(cx);

        let reset = cx
            .debug_bounds("key-reset-new_tab")
            .expect("key-reset-new_tab");
        assert!(reset.contains(&point(px(833.0), px(313.0))));
        cx.simulate_click(point(px(833.0), px(313.0)), gpui::Modifiers::none());
        refresh(cx);

        let wheel_pos = point(px(560.0), px(400.0));
        for _ in 0..60 {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: wheel_pos,
                delta: gpui::ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: gpui::Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
            });
        }
        refresh(cx);
        let chg_settings = cx
            .debug_bounds("key-change-settings")
            .expect("key-change-settings");
        assert!(chg_settings.size.width > px(0.0) && chg_settings.size.height > px(0.0));
        cx.simulate_click(chg_settings.center(), gpui::Modifiers::none());
        refresh(cx);
        cx.simulate_keystrokes("backspace");
        refresh(cx);
        for _ in 0..60 {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: wheel_pos,
                delta: gpui::ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: gpui::Modifiers::none(),
                touch_phase: gpui::TouchPhase::Moved,
            });
        }
        refresh(cx);
        let chg_palette = cx
            .debug_bounds("key-change-command_palette")
            .expect("key-change-command_palette");
        assert!(chg_palette.size.width > px(0.0) && chg_palette.size.height > px(0.0));

        cx.update(|window, app| {
            root.update(app, |r, cx| {
                if let Some(id) = r.modals.last().map(|m| m.id) {
                    r.remove_modal(id, window, cx);
                }
                if let Some(svc) = app::services(cx) {
                    let _ = svc.store().record_quick_connect("tester@127.0.0.1:2201");
                }
                r.open_quick_connect(None, window, cx);
            });
        });
        refresh(cx);
        let qc_save = cx.debug_bounds("qc-save").expect("qc-save");
        let qc_close = cx.debug_bounds("qc-close").expect("qc-close");
        assert!(qc_save.contains(&point(px(887.0), px(52.0))));
        assert!(qc_save.contains(&point(px(925.0), px(51.0))));
        assert!(!qc_close.contains(&point(px(925.0), px(51.0))));
    }

    /// The owner's report: on the right side, an icon dragged onto the lower half of the view
    /// there replaced it instead of stacking below it. Dragged with the mouse, as on screen. With
    /// tabs the lower quarter of a view stacks below it (the middle half makes a tab or replaces).
    #[gpui::test]
    fn an_icon_dropped_on_the_lower_quarter_of_a_right_view_stacks_below_it(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let none = gpui::Modifiers::none;
        let drag =
            |icon: &'static str, to: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext| {
                let from = cx.debug_bounds(icon).expect("icon drawn").center();
                cx.simulate_mouse_down(from, MouseButton::Left, none());
                cx.simulate_mouse_move(
                    point(from.x + px(20.0), from.y),
                    Some(MouseButton::Left),
                    none(),
                );
                refresh(cx);
                let mid = point((from.x + to.x) / 2.0, to.y);
                cx.simulate_mouse_move(mid, Some(MouseButton::Left), none());
                refresh(cx);
                cx.simulate_mouse_move(to, Some(MouseButton::Left), none());
                refresh(cx);
                cx.simulate_mouse_up(to, MouseButton::Left, none());
                refresh(cx);
            };
        // The file views have no icon of their own (the Files icon stands for all three): one of
        // them is dragged by its tab, from a place on the left where it has a sibling tab.
        let file_view = |v: View| v.family() == crate::left_panel::Family::Files;
        let left_of = |dragged: View, from_left: bool| {
            if file_view(dragged) {
                let sib = if dragged == View::Transfers {
                    View::LocalFiles
                } else {
                    View::Transfers
                };
                Some(
                    PanelMode::alone(sib)
                        .with_tab(sib, dragged)
                        .activate(dragged),
                )
            } else {
                from_left.then(|| PanelMode::alone(dragged))
            }
        };
        for (alone, dragged, from_left) in [
            (View::LocalFiles, View::Files, true),
            (View::Files, View::LocalFiles, true),
            (View::Bookmarks, View::Transfers, true),
            (View::Bookmarks, View::QuickCommands, true),
            (View::Bookmarks, View::QuickCommands, false),
        ] {
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    r.set_sides(
                        Sides {
                            left: left_of(dragged, from_left),
                            right: Some(PanelMode::alone(alone)),
                            bottom: None,
                        },
                        window,
                        cx,
                    )
                })
            });
            refresh(cx);
            let (vw, top, h) = cx.update(|window, app| {
                let r = root.read(app);
                let b = r.body_rect(window);
                (f32::from(window.viewport_size().width), b.y, b.h)
            });
            let (_, rw) = cx.update(|window, app| root.read(app).drawn_side_widths(window));
            assert!(rw > 150.0, "right side drawn ({rw})");
            // The middle of the right view's lower quarter (stack below; the middle half makes a
            // tab or replaces), clear of the 56 px edge strip.
            let x = vw - left_panel_strip() - (rw - left_panel_strip()) / 2.0;
            let y = top + h * 0.875;
            let icon: &'static str = Box::leak(
                if file_view(dragged) {
                    format!("panel-tab-{}", dragged.key())
                } else {
                    format!("rail-{}", dragged.key())
                }
                .into_boxed_str(),
            );
            drag(icon, point(px(x), px(y)), cx);
            let browsers = alone == View::LocalFiles || alone == View::Files;
            root.read_with(cx, |r, _| {
                assert_eq!(
                    r.panel.sides.right,
                    Some(PanelMode::pair(alone, dragged)),
                    "{dragged:?} dropped below {alone:?} on the right (from the left: {from_left})"
                );
            });
            // Both browsers drawn, one above the other (not one at a time behind a switch).
            if browsers {
                let local = cx
                    .debug_bounds("files-local-side")
                    .expect("This computer drawn");
                let remote = cx.debug_bounds("files-remote-side").expect("Server drawn");
                assert!(
                    cx.debug_bounds("files-short-switch").is_none(),
                    "one at a time"
                );
                assert!(local.size.height > px(100.0) && remote.size.height > px(100.0));
                assert_eq!(local.origin.x, remote.origin.x, "stacked");
                assert!(local.origin.y != remote.origin.y, "stacked");
            }
            // The owner's steps: the same view let go on the right edge strip (which overlaps
            // the side) is added alongside instead of replacing.
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    r.set_sides(
                        Sides {
                            left: left_of(dragged, from_left),
                            right: Some(PanelMode::alone(alone)),
                            bottom: None,
                        },
                        window,
                        cx,
                    )
                })
            });
            refresh(cx);
            let ins = cx.update(|_, app| root.read(app).rail_insets());
            let strip_x = vw - ins.right - left_panel_strip() / 2.0;
            drag(icon, point(px(strip_x), px(y)), cx);
            root.read_with(cx, |r, _| {
                // The two browsers side by side (the arrangement is the side's); anything else
                // stacked.
                let arrange = if browsers {
                    crate::left_panel::Arrange::SideBySide
                } else {
                    crate::left_panel::Arrange::Stacked
                };
                assert_eq!(
                    r.panel.sides.right,
                    Some(PanelMode::pair(alone, dragged).arranged(arrange)),
                    "{dragged:?} dropped on the right edge strip next to {alone:?}"
                );
                if browsers {
                    assert!(r.right_width >= crate::left_panel::side_by_side_width());
                }
            });
            // Side by side: the dropped one to the right of the other, both drawn.
            if browsers {
                let local = cx
                    .debug_bounds("files-local-side")
                    .expect("This computer drawn");
                let remote = cx.debug_bounds("files-remote-side").expect("Server drawn");
                assert_eq!(local.origin.y, remote.origin.y, "side by side");
                let (outer, inner) = if dragged == View::Files {
                    (remote, local)
                } else {
                    (local, remote)
                };
                assert!(outer.origin.x > inner.origin.x, "the dropped one outermost");
            }
        }
    }

    /// Panel tabs (the owner's design): an icon let go on the middle of a docked view of its
    /// family joins it as a tab; the tab row shows both, a click on a tab draws it, its x hides
    /// it. Dragged with the mouse, as on screen. (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn an_icon_dropped_on_the_middle_of_a_view_of_its_family_joins_it_as_a_tab(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{Browsers, PanelMode, Side, Sides, Slot, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let none = gpui::Modifiers::none;
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        // This computer is dragged by its tab (the Files icon stands for the
                        // three file views; a tab moves one alone).
                        left: Some(
                            PanelMode::alone(View::Transfers)
                                .with_tab(View::Transfers, View::LocalFiles)
                                .activate(View::LocalFiles),
                        ),
                        right: Some(PanelMode::alone(View::Files)),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        let (vw, top, h) = cx.update(|window, app| {
            let r = root.read(app);
            let b = r.body_rect(window);
            (f32::from(window.viewport_size().width), b.y, b.h)
        });
        let (_, rw) = cx.update(|window, app| root.read(app).drawn_side_widths(window));
        assert!(rw > 150.0, "right side drawn ({rw})");
        // The middle of the right view, clear of the edge strip.
        let to = point(
            px(vw - left_panel_strip() - (rw - left_panel_strip()) / 2.0),
            px(top + h * 0.5),
        );
        let from = cx
            .debug_bounds("panel-tab-local_files")
            .expect("This computer's tab drawn")
            .center();
        cx.simulate_mouse_down(from, MouseButton::Left, none());
        cx.simulate_mouse_move(
            point(from.x + px(20.0), from.y),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_move(
            point((from.x + to.x) / 2.0, to.y),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_move(to, Some(MouseButton::Left), none());
        refresh(cx);
        cx.simulate_mouse_up(to, MouseButton::Left, none());
        refresh(cx);
        let tabs = PanelMode::alone(View::Files).with_tab(View::Files, View::LocalFiles);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.right, Some(tabs), "a tab with Server");
        });
        assert!(cx.debug_bounds("tab-row-local_files").is_some(), "tab row");
        assert!(
            cx.debug_bounds("files-local-side").is_some(),
            "This computer drawn"
        );
        // Debug bounds outlive the frame that drew them: what is not drawn is read from state.
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.right.expect("right side");
            assert_eq!(m.browsers(), Some(Browsers::Local), "one browser at a time");
            let plan = r.side_plan(Side::Right).expect("right side planned");
            assert!(!plan.remote.is_shown(), "Server not drawn");
        });
        // A click on the Server tab draws it.
        let tab = cx.debug_bounds("panel-tab-files").expect("Server tab");
        cx.simulate_click(tab.center(), none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.right, Some(tabs.activate(View::Files)));
        });
        // The x on This computer's tab hides it: Server alone, no tab row.
        let x = cx
            .debug_bounds("panel-tab-close-local_files")
            .expect("x on This computer");
        cx.simulate_click(x.center(), none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.right, Some(PanelMode::alone(View::Files)));
            assert!(!r.panel.sides.holds(View::LocalFiles));
        });
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.right.expect("right side");
            assert!(
                m.tab_rows(Slot::Files).is_empty(),
                "no tab row for one view"
            );
        });
    }

    /// Any two places side by side (the owner's design, step 4): an icon let go on the left
    /// quarter of a docked view goes beside it on its left, on the right quarter on its right;
    /// the side is widened to fit both, and gets its width back when the pair breaks. Dragged
    /// with the mouse, as on screen. (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn an_icon_dropped_on_a_side_quarter_of_a_view_sits_beside_it(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, PanelMode, Side, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let none = gpui::Modifiers::none;
        let drag =
            |icon: &'static str, to: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext| {
                let from = cx.debug_bounds(icon).expect("icon drawn").center();
                cx.simulate_mouse_down(from, MouseButton::Left, none());
                cx.simulate_mouse_move(
                    point(from.x + px(20.0), from.y),
                    Some(MouseButton::Left),
                    none(),
                );
                refresh(cx);
                cx.simulate_mouse_move(
                    point((from.x + to.x) / 2.0, to.y),
                    Some(MouseButton::Left),
                    none(),
                );
                refresh(cx);
                cx.simulate_mouse_move(to, Some(MouseButton::Left), none());
                refresh(cx);
                cx.simulate_mouse_up(to, MouseButton::Left, none());
                refresh(cx);
            };
        let need = crate::left_panel::side_by_side_width();

        // The left quarter of Bookmarks on the right side, the Files icon: the file views as one
        // place on its left.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: None,
                        right: Some(PanelMode::alone(View::Bookmarks)),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        let (sx, sy, sw, sh) = root
            .read_with(cx, |r, _| r.right_stack.get())
            .expect("right side drawn");
        assert!(
            sw < need,
            "the right side starts narrower than two lists ({sw})"
        );
        let before_w = root.read_with(cx, |r, _| r.right_width);
        drag(
            "rail-files",
            point(px(sx + sw * 0.1), px(sy + sh * 0.5)),
            cx,
        );
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.right.expect("right side");
            assert_eq!(m.arrange(), Arrange::SideBySide, "{m:?}");
            assert_eq!(m.second(), Some(View::Bookmarks), "{m:?}");
            for v in [View::LocalFiles, View::Files, View::Transfers] {
                assert_eq!(m.cell_of(v), Some(0), "{v:?} in the first place: {m:?}");
            }
            assert!(r.right_width >= need, "widened ({})", r.right_width);
        });
        let (a, b) = (
            cx.debug_bounds("right-beside-0").expect("first column"),
            cx.debug_bounds("right-beside-1").expect("second column"),
        );
        assert_eq!(a.origin.y, b.origin.y, "side by side");
        assert!(a.origin.x < b.origin.x, "the first column on the left");
        assert!(a.size.width > px(150.0) && b.size.width > px(150.0));
        let (t, bm) = (
            cx.debug_bounds("left-files").expect("the file views drawn"),
            cx.debug_bounds("left-bookmarks").expect("Bookmarks drawn"),
        );
        assert!(t.origin.x < bm.origin.x, "the dropped one on the left");
        assert!(t.size.height > px(200.0) && bm.size.height > px(200.0));

        // The right quarter of Server on the left side: Quick commands on its right.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::alone(View::Files)),
                        right: None,
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        // The pair on the right broke: its side has its width back.
        root.read_with(cx, |r, _| {
            assert_eq!(r.right_width, before_w, "the right side's width given back");
        });
        let left_before = root.read_with(cx, |r, _| r.sidebar_width);
        let (sx, sy, sw, sh) = root
            .read_with(cx, |r, _| r.left_stack.get())
            .expect("left side drawn");
        drag(
            "rail-quick_commands",
            point(px(sx + sw * 0.9), px(sy + sh * 0.5)),
            cx,
        );
        root.read_with(cx, |r, _| {
            assert_eq!(
                r.panel.sides.left,
                Some(
                    PanelMode::pair(View::Files, View::QuickCommands).arranged(Arrange::SideBySide)
                ),
                "Quick commands beside Server, on its right"
            );
            assert!(r.sidebar_width >= need, "widened ({})", r.sidebar_width);
        });
        let (files, quick) = (
            cx.debug_bounds("left-files").expect("Server drawn"),
            cx.debug_bounds("left-quick-commands-body")
                .expect("Quick commands drawn"),
        );
        assert!(
            files.origin.x < quick.origin.x,
            "the dropped one on the right"
        );
        assert_eq!(files.origin.y, quick.origin.y, "side by side");
        // A click on Quick commands shows it alone: the pair breaks, stacked, and the left side
        // is as wide as it was.
        let icon = cx
            .debug_bounds("rail-quick_commands")
            .expect("icon drawn")
            .center();
        cx.simulate_click(icon, none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.left.expect("left side");
            assert_eq!(m.arrange(), Arrange::Stacked);
            assert_eq!(
                r.sidebar_width, left_before,
                "the left side's width given back"
            );
            assert_eq!(r.panel.sides.get(Side::Right), None);
        });
        // The Quick commands shortcut (review finding 1): with a pair side by side on the left,
        // the drawer comes up alone in its place and the side gets its width back; off again,
        // the pair is back and the side is widened again.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides::left_only(
                        PanelMode::pair(View::Bookmarks, View::Files).arranged(Arrange::SideBySide),
                    ),
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert!(r.sidebar_width >= need, "widened ({})", r.sidebar_width);
        });
        let toggle = |cx: &mut VisualTestContext| {
            cx.update(|window, app| root.update(app, |r, cx| r.toggle_quick_commands(window, cx)));
            refresh(cx);
        };
        toggle(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.left, Some(PanelMode::QUICK_COMMANDS));
            assert_eq!(r.sidebar_width, left_before, "narrow again");
        });
        toggle(cx);
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.left.expect("left side");
            assert_eq!(m.arrange(), Arrange::SideBySide, "the pair is back");
            assert!(
                r.sidebar_width >= need,
                "widened again ({})",
                r.sidebar_width
            );
        });
    }

    /// The bottom dock (the owner's design, step 5): a rail icon dragged onto the band along the
    /// window's bottom edge docks its view there, drawn under the terminal area from the toolbar
    /// (attached left, the default) to the window's right edge; its grip changes its height (saved); dragged back to the left edge strip it
    /// leaves the bottom. Dragged with the mouse, as on screen. (A gpui test: runs on Linux, not
    /// on Windows.) `debug_bounds` keeps entries of earlier frames, so what is gone is checked in
    /// the state.
    #[gpui::test]
    fn an_icon_dropped_on_the_bottom_band_docks_along_the_bottom(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Side, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let none = gpui::Modifiers::none;
        // Press on `from`, move a little (the drag starts), then to `to`, and let go there.
        // `to` is asked for once the drag is under way (the bands are drawn only then).
        let drag = |from: gpui::Point<gpui::Pixels>,
                    to: &dyn Fn(&mut VisualTestContext) -> gpui::Point<gpui::Pixels>,
                    cx: &mut VisualTestContext| {
            cx.simulate_mouse_down(from, MouseButton::Left, none());
            cx.simulate_mouse_move(
                point(from.x + px(20.0), from.y + px(4.0)),
                Some(MouseButton::Left),
                none(),
            );
            refresh(cx);
            let to = to(cx);
            cx.simulate_mouse_move(
                point((from.x + to.x) / 2.0, (from.y + to.y) / 2.0),
                Some(MouseButton::Left),
                none(),
            );
            refresh(cx);
            cx.simulate_mouse_move(to, Some(MouseButton::Left), none());
            refresh(cx);
            cx.simulate_mouse_up(to, MouseButton::Left, none());
            refresh(cx);
        };
        let vw = cx.update(|window, _| f32::from(window.viewport_size().width));
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.bottom, None, "empty at first")
        });

        // Quick commands onto the band along the bottom.
        let icon = cx
            .debug_bounds("rail-quick_commands")
            .expect("icon drawn")
            .center();
        drag(
            icon,
            &|cx| {
                cx.debug_bounds("dock-bottom-band")
                    .expect("the bottom band is drawn while an icon is dragged")
                    .center()
            },
            cx,
        );
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.bottom, Some(PanelMode::QUICK_COMMANDS));
            assert_eq!(
                r.panel_saved.bottom,
                Some(PanelMode::QUICK_COMMANDS),
                "saved"
            );
            assert_eq!(
                r.panel.sides.side_of(View::QuickCommands),
                Some(Side::Bottom)
            );
        });
        let dock = cx.debug_bounds("side-bottom").expect("bottom dock drawn");
        let bm = cx
            .debug_bounds("left-bookmarks")
            .expect("Bookmarks still on the left");
        // The toolbar is attached left (the default): it runs the whole height beside the dock,
        // which goes from it to the window's right edge.
        let ins = cx.update(|_, app| root.read(app).rail_insets());
        assert!(ins.left > 0.0, "{ins:?}");
        assert!(
            (f32::from(dock.origin.x) - ins.left).abs() < 0.5,
            "from the toolbar ({:?})",
            dock.origin.x
        );
        assert!(
            (f32::from(dock.size.width) - (vw - ins.left)).abs() < 1.0,
            "to the window's right edge ({:?})",
            dock.size.width
        );
        let rail = cx.debug_bounds("left-rail").expect("toolbar drawn");
        assert!(
            rail.origin.y + rail.size.height >= dock.origin.y + dock.size.height - px(0.5),
            "the toolbar beside the dock: {rail:?} / {dock:?}"
        );
        assert!(
            dock.origin.y >= bm.origin.y + bm.size.height,
            "under the left side"
        );
        let h0 = f32::from(dock.size.height);
        assert!(
            (h0 - crate::left_panel::BOTTOM_DEFAULT_H).abs() < 1.0,
            "its default height ({h0})"
        );
        let quick = cx
            .debug_bounds("left-quick-commands-body")
            .expect("Quick commands drawn");
        assert!(quick.origin.y >= dock.origin.y, "drawn in the dock");
        // The terminal area gave up the dock's height.
        let tile_bottom = cx.update(|window, app| {
            root.update(app, |r, _| {
                let t = r.tile_rect(window);
                t.y + t.h
            })
        });
        assert!(tile_bottom <= f32::from(dock.origin.y), "{tile_bottom}");

        // The grip on its top edge: 60 px up makes the dock 60 px taller, and is saved.
        let grip = cx
            .debug_bounds("bottom-dock-grip")
            .expect("grip drawn")
            .center();
        cx.simulate_mouse_down(grip, MouseButton::Left, none());
        cx.simulate_mouse_move(
            point(grip.x, grip.y - px(30.0)),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_move(
            point(grip.x, grip.y - px(60.0)),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_up(point(grip.x, grip.y - px(60.0)), MouseButton::Left, none());
        refresh(cx);
        let h1 = root.read_with(cx, |r, _| r.bottom_height);
        assert!((h1 - (h0 + 60.0)).abs() < 3.0, "{h0} -> {h1}");
        let dock = cx.debug_bounds("side-bottom").expect("bottom dock drawn");
        assert!((f32::from(dock.size.height) - h1).abs() < 1.0);
        let stored = cx.update(|_, app| {
            app.global::<Services>()
                .store()
                .settings()
                .ok()
                .and_then(|s| {
                    s.extra
                        .get(crate::left_panel::keys::BOTTOM_HEIGHT)
                        .and_then(|v| v.as_f64())
                })
        });
        assert!(
            stored.is_some_and(|s| (s as f32 - h1).abs() < 1.0),
            "saved: {stored:?}"
        );

        // Back to the left edge strip: off the bottom, onto the left side.
        let icon = cx
            .debug_bounds("rail-quick_commands")
            .expect("icon drawn")
            .center();
        let left_strip = cx.update(|window, app| {
            root.update(app, |r, _| {
                let ins = r.rail_insets();
                let body = r.body_rect(window);
                point(px(ins.left + 10.0), px(body.y + 80.0))
            })
        });
        drag(icon, &|_| left_strip, cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.bottom, None, "left the bottom");
            assert!(
                r.panel
                    .sides
                    .left
                    .is_some_and(|m| m.holds(View::QuickCommands)),
                "{:?}",
                r.panel.sides
            );
        });
        // The terminal has its height back.
        let tile_h = cx.update(|window, app| root.update(app, |r, _| r.tile_rect(window).h));
        assert!(tile_h > h1, "{tile_h}");
    }

    /// Helpers for the bottom dock's tests: draw again, and put `bottom` along the bottom
    /// (Bookmarks on the left) at the stored height `h`.
    fn bottom_refresh(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    }

    fn with_bottom_dock(
        root: &Entity<Root>,
        bottom: crate::left_panel::PanelMode,
        h: f32,
        cx: &mut VisualTestContext,
    ) {
        use crate::left_panel::{PanelMode, Sides};
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.bottom_height = h;
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: None,
                        bottom: Some(bottom),
                    }
                    .normalized(),
                    window,
                    cx,
                );
                r.resize_all(window, cx);
            })
        });
        bottom_refresh(cx);
    }

    /// The owner's layout: a toolbar attached left or right runs the body's whole height (from
    /// under the tab bar down to the status bar) and the bottom dock sits between it and the
    /// other edge; the dock's height no longer leaves the toolbar's length above it. With names
    /// on the buttons (the wider, longer toolbar) and the dock as tall as it goes, on the left
    /// and on the right: every button and the grip are drawn, the toolbar takes its drops (none)
    /// beside the dock, the dock's zones start at the toolbar, the sides keep their height.
    #[gpui::test]
    fn a_side_toolbar_runs_the_whole_height_beside_the_bottom_dock(cx: &mut TestAppContext) {
        use crate::left_panel::{BOTTOM_KEEP_ABOVE, Icon, PanelMode, Side, View, Zone};
        use crate::rail_place::{Edge, Place};
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let mut s = (*r.settings).clone();
                s.extra
                    .insert(crate::rail_place::keys::LABELS.to_string(), true.into());
                r.settings = Arc::new(s);
                assert!(r.rail_labels());
                r.resize_all(window, cx);
            })
        });
        let vw = cx.update(|window, _| f32::from(window.viewport_size().width));
        let labelled = crate::rail_place::length(
            crate::rail_place::Orientation::Vertical,
            true,
            &crate::rail_window::names(),
        );
        for edge in [Edge::Left, Edge::Right] {
            cx.update(|window, app| {
                root.update(app, |r, cx| r.rail_moved(Place::Attached(edge), window, cx))
            });
            with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 100_000.0, cx);
            let (body, ins, side_h) = cx.update(|window, app| {
                let r = root.read(app);
                let b = r.body_rect(window);
                let side_h = b.h - r.bottom_taken(window);
                (b, r.rail_insets(), side_h)
            });
            let t = if edge == Edge::Left {
                ins.left
            } else {
                ins.right
            };
            assert_eq!(t, crate::rail_place::metrics::LABELED_W, "{edge:?}");
            // As tall as it goes: the terminal's share above it, not the toolbar's length.
            let room = body.h - crate::ui::split::GRIP_WIDTH;
            let h = cx.update(|window, app| root.read(app).bottom_drawn_height(window));
            assert_eq!(h, room - BOTTOM_KEEP_ABOVE, "{edge:?}");
            assert!(h > room - labelled, "{edge:?}: {h}");
            // The toolbar: the body's whole height, at its edge.
            let rail = cx.debug_bounds("left-rail").expect("toolbar drawn");
            assert!((f32::from(rail.origin.y) - body.y).abs() < 0.5, "{rail:?}");
            assert!(
                (f32::from(rail.size.height) - body.h).abs() < 0.5,
                "{rail:?}"
            );
            assert!((f32::from(rail.size.width) - t).abs() < 0.5, "{rail:?}");
            let rail_x = if edge == Edge::Left { 0.0 } else { vw - t };
            assert!((f32::from(rail.origin.x) - rail_x).abs() < 0.5, "{rail:?}");
            for icon in Icon::RAIL {
                let b = cx
                    .debug_bounds(Box::leak(format!("rail-{}", icon.key()).into_boxed_str()))
                    .unwrap_or_else(|| panic!("{icon:?} drawn"));
                assert!(b.origin.y + b.size.height <= rail.origin.y + rail.size.height);
            }
            let grip = cx.debug_bounds("rail-grip").expect("grip");
            assert!(grip.origin.y + grip.size.height <= rail.origin.y + rail.size.height);
            // The dock: from the toolbar to the other edge, under the sides.
            let dock = cx.debug_bounds("side-bottom").expect("dock drawn");
            let dock_x = if edge == Edge::Left { t } else { 0.0 };
            assert!((f32::from(dock.origin.x) - dock_x).abs() < 0.5, "{dock:?}");
            assert!(
                (f32::from(dock.size.width) - (vw - t)).abs() < 0.5,
                "{edge:?}: {dock:?}"
            );
            assert!((f32::from(dock.size.height) - h).abs() < 0.5, "{dock:?}");
            let bm = cx
                .debug_bounds("left-bookmarks")
                .expect("Bookmarks on the left");
            assert!(
                dock.origin.y >= bm.origin.y + bm.size.height,
                "under the left side"
            );
            // The left side keeps the body's height less the dock's.
            let side = cx.debug_bounds("side-left").expect("left side");
            assert!(
                (f32::from(side.size.height) - side_h).abs() < 0.5,
                "{side:?} / {side_h}"
            );
            // Drops: on the toolbar beside the dock, nothing; in the dock, its quarters and
            // middle counted from where it is drawn (a fifth of its width in from either end
            // is beside its view; counted across the whole window it would be its middle);
            // the edge strip of the body row inside the toolbar.
            let y_dock = f32::from(dock.origin.y) + h / 2.0;
            let zone = |x: f32, y: f32, cx: &mut VisualTestContext| {
                cx.update(|window, app| root.read(app).zone_at((x, y), window))
            };
            assert_eq!(zone(rail_x + t / 2.0, y_dock, cx), None, "{edge:?}");
            let (dx, dw) = (f32::from(dock.origin.x), f32::from(dock.size.width));
            assert_eq!(
                zone(dx + dw * 0.2, y_dock, cx),
                Some(Zone::Left(View::QuickCommands)),
                "{edge:?}"
            );
            assert_eq!(
                zone(dx + dw * 0.8, y_dock, cx),
                Some(Zone::Right(View::QuickCommands)),
                "{edge:?}"
            );
            assert_eq!(
                zone(dx + dw * 0.5, y_dock, cx),
                Some(Zone::Middle(View::QuickCommands)),
                "{edge:?}"
            );
            let strip_y = body.y + 40.0;
            assert_eq!(
                zone(
                    if edge == Edge::Left {
                        t + 10.0
                    } else {
                        vw - t - 10.0
                    },
                    strip_y,
                    cx
                ),
                Some(Zone::Edge(if edge == Edge::Left {
                    Side::Left
                } else {
                    Side::Right
                })),
                "{edge:?}"
            );
        }
        // At the bottom or floating: across the whole width again.
        for place in [Place::Attached(Edge::Bottom), Place::Floating] {
            cx.update(|window, app| root.update(app, |r, cx| r.rail_moved(place, window, cx)));
            bottom_refresh(cx);
            let dock = cx.debug_bounds("side-bottom").expect("dock drawn");
            assert_eq!(dock.origin.x, px(0.0), "{place:?}");
            assert!(
                (f32::from(dock.size.width) - vw).abs() < 0.5,
                "{place:?}: {dock:?}"
            );
            if place == Place::Attached(Edge::Bottom) {
                // The toolbar at the bottom stays under the dock.
                let rail = cx.debug_bounds("left-rail").expect("toolbar drawn");
                assert!(
                    dock.origin.y + dock.size.height <= rail.origin.y + px(0.5),
                    "dock above the toolbar: {dock:?} / {rail:?}"
                );
            }
        }
    }

    /// Review hardening: the band along the bottom and the side edge strips are drawn in the
    /// column beside a toolbar attached left or right (placed from window x less the toolbar),
    /// while `zone_at` hit-tests in window x. With the toolbar on the left and on the right, names
    /// on, no dock along the bottom: points inside each drawn band get that band's zone, and a
    /// point just outside the bottom band does not.
    #[gpui::test]
    fn the_drawn_bands_beside_a_side_toolbar_match_their_drop_zones(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Side, Sides, Zone};
        use crate::rail_place::{Edge, Place};
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                let mut s = (*r.settings).clone();
                s.extra
                    .insert(crate::rail_place::keys::LABELS.to_string(), true.into());
                r.settings = Arc::new(s);
                r.set_sides(Sides::left_only(PanelMode::BOOKMARKS), window, cx);
                r.resize_all(window, cx);
            })
        });
        bottom_refresh(cx);
        let none = gpui::Modifiers::none;
        let zone = |p: (f32, f32), cx: &mut VisualTestContext| {
            cx.update(|window, app| root.read(app).zone_at(p, window))
        };
        for edge in [Edge::Left, Edge::Right] {
            cx.update(|window, app| {
                root.update(app, |r, cx| r.rail_moved(Place::Attached(edge), window, cx))
            });
            bottom_refresh(cx);
            assert_eq!(
                cx.update(|window, app| root.read(app).bottom_drawn_height(window)),
                0.0
            );
            // An icon held and moved: the bands are drawn.
            let icon = cx
                .debug_bounds("rail-quick_commands")
                .expect("icon drawn")
                .center();
            cx.simulate_mouse_down(icon, MouseButton::Left, none());
            let away = if edge == Edge::Left {
                px(30.0)
            } else {
                px(-30.0)
            };
            cx.simulate_mouse_move(
                point(icon.x + away, icon.y + px(4.0)),
                Some(MouseButton::Left),
                none(),
            );
            bottom_refresh(cx);
            let checks = [
                ("dock-bottom-band", Zone::Edge(Side::Bottom)),
                ("dock-edge-left", Zone::Edge(Side::Left)),
                ("dock-edge-right", Zone::Edge(Side::Right)),
            ];
            for (name, want) in checks {
                let b = cx
                    .debug_bounds(name)
                    .unwrap_or_else(|| panic!("{name} drawn ({edge:?})"));
                let (x0, y0) = (f32::from(b.origin.x), f32::from(b.origin.y));
                let (x1, y1) = (x0 + f32::from(b.size.width), y0 + f32::from(b.size.height));
                for (x, y) in [
                    ((x0 + x1) / 2.0, (y0 + y1) / 2.0),
                    (x0 + 2.0, y1 - 2.0),
                    (x1 - 2.0, y1 - 2.0),
                    (x0 + 2.0, y0 + 2.0),
                ] {
                    assert_eq!(
                        zone((x, y), cx),
                        Some(want),
                        "{edge:?}: {name} {b:?} at ({x}, {y})"
                    );
                }
                if want == Zone::Edge(Side::Bottom) {
                    for x in [x0 - 2.0, x1 + 2.0] {
                        assert_ne!(
                            zone((x, y1 - 2.0), cx),
                            Some(want),
                            "{edge:?}: just outside the band at {x}"
                        );
                    }
                }
            }
            // Let go over the toolbar: nothing happens.
            let on_rail = cx.debug_bounds("left-rail").expect("toolbar").center();
            cx.simulate_mouse_move(on_rail, Some(MouseButton::Left), none());
            cx.simulate_mouse_up(on_rail, MouseButton::Left, none());
            bottom_refresh(cx);
            root.read_with(cx, |r, _| {
                assert_eq!(r.panel.sides.bottom, None, "{edge:?}");
                assert!(r.rail_drag.is_none(), "{edge:?}");
            });
        }
    }

    /// Review finding: the band along the bottom stole other zones. Over the sides it is gone
    /// (the lower quarter of a short lowest place stacks below it), and over a drawn dock the
    /// dock's own zones take the drop.
    #[gpui::test]
    fn the_bottom_band_leaves_the_sides_and_a_drawn_dock_their_zones(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Sides, View, Zone};
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::pair(View::Bookmarks, View::QuickCommands)),
                        right: None,
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        bottom_refresh(cx);
        let (x, y) = cx.update(|window, app| {
            let r = root.read(app);
            let ins = r.rail_insets();
            let body = r.body_rect(window);
            let (l, _) = r.drawn_side_widths(window);
            (ins.left + l * 0.6, body.y + body.h - ins.bottom - 10.0)
        });
        let z = cx.update(|window, app| root.read(app).zone_at((x, y), window));
        assert_eq!(z, Some(Zone::Below(View::QuickCommands)), "lower quarter");

        // A dock 120 px high: its own zones all the way down, the band is not drawn over it.
        with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 120.0, cx);
        let dock = cx.debug_bounds("side-bottom").expect("dock drawn");
        assert!((f32::from(dock.size.height) - 120.0).abs() < 1.0);
        let cx_ = f32::from(dock.origin.x + dock.size.width / 2.0);
        for fy in [0.1, 0.5, 0.95] {
            let y = f32::from(dock.origin.y) + 120.0 * fy;
            let z = cx.update(|window, app| root.read(app).zone_at((cx_, y), window));
            assert_eq!(z, Some(Zone::Middle(View::QuickCommands)), "at {fy}");
        }
        let span = cx.update(|window, app| root.read(app).bottom_band_span(window));
        assert_eq!(span, None, "no band over a drawn dock");
    }

    /// Review finding: a dock a very short window draws at 0 px still counted as on screen, so
    /// This computer's strip went under a list that was not drawn. Not drawn: not on screen, and
    /// its strip goes under the Server list.
    #[gpui::test]
    fn a_dock_drawn_at_no_height_holds_nothing_on_screen(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Sides, View};
        use crate::transfer_strip::LocalStripAt;
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::FILES),
                        right: None,
                        bottom: Some(PanelMode::LOCAL_FILES),
                    }
                    .normalized(),
                    window,
                    cx,
                )
            })
        });
        bottom_refresh(cx);
        root.read_with(cx, |r, _| {
            assert!(r.view_on_screen(View::LocalFiles));
            assert_eq!(r.local_strip_at(), LocalStripAt::Local);
        });
        cx.simulate_resize(size(px(1000.0), px(170.0)));
        bottom_refresh(cx);
        let h = cx.update(|window, app| root.read(app).bottom_drawn_height(window));
        assert_eq!(h, 0.0, "too short to draw the dock");
        root.read_with(cx, |r, _| {
            assert!(!r.view_on_screen(View::LocalFiles));
            assert!(r.view_on_screen(View::Files));
            assert_eq!(r.local_strip_at(), LocalStripAt::Server);
        });
        // Taller again: drawn, on screen.
        cx.simulate_resize(size(px(1000.0), px(640.0)));
        bottom_refresh(cx);
        root.read_with(cx, |r, _| {
            assert!(r.view_on_screen(View::LocalFiles));
            assert_eq!(r.local_strip_at(), LocalStripAt::Local);
        });
    }

    /// The Files icon's memory is saved with the panel: what the settings hold is what the
    /// window knows (also after a placement on purpose, `show_local_instead`, which forgets
    /// where the file views were hidden from), and a fresh window that reads it brings the pair
    /// back side by side on the right with the bookmarks staying left. (A gpui test: runs on
    /// Linux, not on Windows.)
    #[gpui::test]
    fn the_files_icon_memory_is_saved_with_the_panel_and_read_by_a_fresh_window(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{
            Arrange, Docking, PanelMemory, PanelMode, Side, Sides, View, keys,
        };
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let stored = |cx: &mut VisualTestContext| {
            cx.update(|_, app| {
                app.global::<Services>()
                    .store()
                    .settings()
                    .expect("settings")
            })
        };
        // The memory in the settings, read for the sides in the settings.
        let saved_memory = |cx: &mut VisualTestContext| {
            let s = stored(cx);
            let sides = Docking::from_settings(
                |k| s.extra.get(k).and_then(|v| v.as_str()).map(str::to_string),
                |k| s.extra.get(k).and_then(|v| v.as_f64()),
            )
            .sides;
            let word = s
                .extra
                .get(keys::MEMORY)
                .and_then(|v| v.as_str())?
                .to_string();
            PanelMemory::parse(&word, sides)
        };
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: Some(pair),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        // The Files icon hides the pair: the settings hold where it was.
        let at = cx.debug_bounds("rail-files").expect("icon drawn").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        refresh(cx);
        let (live, widened) = root.read_with(cx, |r, _| {
            assert!(!r.panel.sides.holds(View::Files), "{:?}", r.panel.sides);
            (r.view_last, r.widened)
        });
        let m = saved_memory(cx).expect("the memory is saved with the sides");
        assert_eq!(m.last, live);
        assert_eq!(m.widened, widened);
        // A fresh window (nothing remembered, nothing loaded yet) reads the settings.
        let s = stored(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.view_last = Default::default();
                r.widened = Default::default();
                r.panel_loaded = false;
                r.load_panel(&s, None, window, cx);
            })
        });
        refresh(cx);
        root.read_with(cx, |r, _| assert_eq!(r.view_last, live));
        let at = cx.debug_bounds("rail-files").expect("icon drawn").center();
        cx.simulate_click(at, gpui::Modifiers::none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            let m = r.panel.sides.right.expect("the right side");
            assert_eq!(m.arrange(), Arrange::SideBySide, "{m:?}");
            assert_eq!(m.cell_of(View::LocalFiles), Some(0), "{m:?}");
            assert_eq!(m.cell_of(View::Files), Some(1), "{m:?}");
            assert_eq!(r.panel.sides.left, Some(PanelMode::BOOKMARKS));
            assert_eq!(r.view_last.get(View::Bookmarks), Side::Left);
        });
        // A placement on purpose: what the window decided is what is saved.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: Some(PanelMode::FILES),
                        bottom: None,
                    },
                    window,
                    cx,
                );
                r.show_local_instead(window, cx);
            })
        });
        refresh(cx);
        let live = root.read_with(cx, |r, _| r.view_last);
        let m = saved_memory(cx).expect("the memory is saved with the sides");
        assert_eq!(m.last, live, "the disk keeps what the window dropped");
    }

    /// The owner's report (rc.9): This computer and Server side by side on the right, then the
    /// rail clicked around (Files, Bookmarks, Recent); the pair came back as one place with the
    /// two as tabs. The Files icon hid the only views on screen (the sides collapse and keep
    /// them), the settings reload that follows recorded the collapsed sides and forgot where the
    /// icon had hidden them, and the Bookmarks icon then opened the list alone, so the next
    /// Files click built its first-time place of tabs. Clicked with the mouse, a reload between
    /// every click. (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn a_pair_side_by_side_survives_clicks_on_the_rail_and_reloads(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, Docking, PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        // What the panel saved, read back as a settings reload does.
        let reload = |cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    let mut kept = r.panel;
                    kept.sides = r.panel_saved;
                    let mut s = AppSettings::default();
                    for (k, v) in Docking::to_settings(kept) {
                        if let Some(v) = v {
                            s.extra.insert(k.to_string(), v);
                        }
                    }
                    r.load_panel(&s, None, window, cx);
                })
            });
            refresh(cx);
        };
        let click = |icon: &'static str, cx: &mut VisualTestContext| {
            let at = cx.debug_bounds(icon).expect("icon drawn").center();
            cx.simulate_click(at, gpui::Modifiers::none());
            refresh(cx);
        };
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: None,
                        right: Some(pair),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        let kept = |cx: &mut VisualTestContext, step: &str| {
            root.read_with(cx, |r, _| {
                // This computer left of Server, each in its own place (History, which the Files
                // icon always brings, may join This computer's place as a tab).
                let m = r.panel.sides.right.expect("the right side");
                assert_eq!(m.arrange(), Arrange::SideBySide, "{step}: {m:?}");
                assert_eq!(m.cell_of(View::LocalFiles), Some(0), "{step}: {m:?}");
                assert_eq!(m.cell_of(View::Files), Some(1), "{step}: {m:?}");
            });
        };
        kept(cx, "start");
        for (i, icon) in [
            "rail-files",
            "rail-bookmarks",
            "rail-files",
            "rail-recent",
            "rail-recent",
            "rail-files",
            "rail-bookmarks",
            "rail-files",
            "rail-files",
        ]
        .into_iter()
        .enumerate()
        {
            click(icon, cx);
            reload(cx);
            let shown = root.read_with(cx, |r, _| {
                r.sidebar_visible && r.panel.sides.holds(View::Files)
            });
            if shown {
                kept(cx, &format!("click {i} ({icon})"));
            }
        }
        // Collapsed with Ctrl+Shift+B, then the Recent icon: the list opens alone; the Files
        // icon brings the pair back beside each other.
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: None,
                        right: Some(pair),
                        bottom: None,
                    },
                    window,
                    cx,
                );
                r.set_sidebar_visible(false, window, cx);
            })
        });
        refresh(cx);
        reload(cx);
        click("rail-recent", cx);
        reload(cx);
        click("rail-files", cx);
        kept(cx, "after the sides were collapsed");
    }

    /// Review finding: one rail change is recorded twice in the app (`RailState::with`, then
    /// `show_sides` from the sides it had), and the second pass forgot what the first had
    /// merged. Bookmarks on the left (the sides never collapse), the pair on the right: This
    /// computer's tab x, then the Files icon twice; History twice, then the Files icon twice;
    /// Server revealed for a file drop while hidden, then the Files icon twice. The pair comes
    /// back side by side each time. (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn a_pair_hidden_bit_by_bit_beside_bookmarks_comes_back_side_by_side(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let click = |id: &'static str, cx: &mut VisualTestContext| {
            let at = cx.debug_bounds(id).expect("drawn").center();
            cx.simulate_click(at, gpui::Modifiers::none());
            refresh(cx);
        };
        let set = |right: PanelMode, cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    r.set_sides(
                        Sides {
                            left: Some(PanelMode::BOOKMARKS),
                            right: Some(right),
                            bottom: None,
                        },
                        window,
                        cx,
                    )
                })
            });
            refresh(cx);
        };
        let kept = |cx: &mut VisualTestContext, step: &str| {
            root.read_with(cx, |r, _| {
                let m = r.panel.sides.right.expect("the right side");
                assert_eq!(m.arrange(), Arrange::SideBySide, "{step}: {m:?}");
                assert_eq!(m.cell_of(View::LocalFiles), Some(0), "{step}: {m:?}");
                assert_eq!(m.cell_of(View::Files), Some(1), "{step}: {m:?}");
                assert_eq!(r.panel.sides.left, Some(PanelMode::BOOKMARKS), "{step}");
            });
        };
        let with_history = PanelMode::alone(View::LocalFiles)
            .with_tab(View::LocalFiles, View::Transfers)
            .activate(View::LocalFiles)
            .next_to(View::LocalFiles, View::Files, false, Arrange::SideBySide);
        // This computer's tab x, then the Files icon twice.
        set(with_history, cx);
        click("panel-tab-close-local_files", cx);
        root.read_with(cx, |r, _| {
            assert!(
                !r.panel.sides.holds(View::LocalFiles),
                "{:?}",
                r.panel.sides
            )
        });
        click("rail-files", cx);
        root.read_with(cx, |r, _| {
            assert!(!r.panel.sides.holds(View::Files), "{:?}", r.panel.sides)
        });
        click("rail-files", cx);
        kept(cx, "after the tab's x");
        // History twice (its place hidden, Server stays), then the Files icon twice.
        let toggle_history = |cx: &mut VisualTestContext| {
            cx.update(|window, app| root.update(app, |r, cx| r.toggle_transfers_view(window, cx)));
            refresh(cx);
        };
        set(with_history, cx);
        toggle_history(cx);
        toggle_history(cx);
        click("rail-files", cx);
        click("rail-files", cx);
        kept(cx, "after History");
        // Hidden by the Files icon, Server revealed for a file drop, then the Files icon twice.
        set(with_history, cx);
        click("rail-files", cx);
        cx.update(|window, app| root.update(app, |r, cx| r.reveal_dock_files(window, cx)));
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert!(r.panel.sides.holds(View::Files), "{:?}", r.panel.sides)
        });
        click("rail-files", cx);
        click("rail-files", cx);
        kept(cx, "after a reveal");
    }

    /// The owner's decision: the Files icon's hide, then its show, brings back exactly what was
    /// on screen at the hide. Bookmarks on the left, the pair side by side on the right: This
    /// computer's tab x, then "Show local files" on Server (a placement on purpose), then the
    /// Files icon twice: what was on screen comes back (History beside This computer), not the
    /// places remembered from before.
    /// Then three tabs in one place, Server drawn: the same tabs and drawn tab come back. (A
    /// gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn the_files_icon_brings_back_exactly_what_was_on_screen(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let click = |id: &'static str, cx: &mut VisualTestContext| {
            let Some(at) = cx.debug_bounds(id) else {
                panic!("{id} is not drawn");
            };
            let at = at.center();
            cx.simulate_click(at, gpui::Modifiers::none());
            refresh(cx);
        };
        let set = |right: PanelMode, cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                root.update(app, |r, cx| {
                    r.set_sides(
                        Sides {
                            left: Some(PanelMode::BOOKMARKS),
                            right: Some(right),
                            bottom: None,
                        },
                        window,
                        cx,
                    )
                })
            });
            refresh(cx);
        };
        let sides = |cx: &mut VisualTestContext| root.read_with(cx, |r, _| r.panel.sides);
        // History a tab of This computer's place (a tab row: its x is drawn).
        let with_history = PanelMode::alone(View::LocalFiles)
            .with_tab(View::LocalFiles, View::Transfers)
            .activate(View::LocalFiles)
            .next_to(View::LocalFiles, View::Files, false, Arrange::SideBySide);
        set(with_history, cx);
        click("panel-tab-close-local_files", cx);
        click("files-show-local", cx);
        let shown = sides(cx);
        let m = shown.right.expect("the right side");
        assert_eq!(m.cell_of(View::LocalFiles), Some(1), "{shown:?}");
        assert!(!m.holds(View::Files), "{shown:?}");
        click("rail-files", cx);
        assert!(!sides(cx).holds(View::LocalFiles), "{:?}", sides(cx));
        click("rail-files", cx);
        assert_eq!(sides(cx), shown, "after Show local files");
        // Three tabs in one place, Server drawn.
        let tabs = PanelMode::alone(View::LocalFiles)
            .with_tab(View::LocalFiles, View::Files)
            .with_tab(View::LocalFiles, View::Transfers)
            .activate(View::Files);
        set(tabs, cx);
        let shown = sides(cx);
        click("rail-files", cx);
        click("rail-files", cx);
        assert_eq!(sides(cx), shown, "tabs");
    }

    /// Review finding: a file view whose own window the user closed was lost for good (the Files
    /// icon brought back only what was docked). Closing a window is a side effect, as a tab's x:
    /// the view comes back with the Files icon, as a tab. (A gpui test: runs on Linux.)
    #[gpui::test]
    fn a_closed_file_window_comes_back_with_the_files_icon(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, Icon, PanelMode, Sides, View, Zone};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let click = |id: &'static str, cx: &mut VisualTestContext| {
            let Some(at) = cx.debug_bounds(id) else {
                panic!("{id} is not drawn");
            };
            let at = at.center();
            cx.simulate_click(at, gpui::Modifiers::none());
            refresh(cx);
        };
        let sides = |cx: &mut VisualTestContext| root.read_with(cx, |r, _| r.panel.sides);
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: Some(pair),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.rail_drop(Icon::One(View::Files), Zone::OwnWindow, window, cx)
            })
        });
        refresh(cx);
        assert!(
            root.read_with(cx, |r, _| r.panel.floats.holds(View::Files)),
            "Server in its own window"
        );
        cx.update(|_, app| crate::view_window::close_by_user(View::Files, app));
        refresh(cx);
        let closed = sides(cx);
        assert!(!closed.holds(View::Files), "{closed:?}");
        assert!(closed.holds(View::LocalFiles), "{closed:?}");
        click("rail-files", cx);
        assert!(!sides(cx).holds(View::LocalFiles), "{:?}", sides(cx));
        click("rail-files", cx);
        let back = sides(cx);
        assert!(back.holds(View::LocalFiles), "{back:?}");
        assert!(back.holds(View::Files), "Server back: {back:?}");
    }

    /// Round 2 review: a file view that leaves the app-wide list of own windows for another
    /// reason than its window closed by the user (another window docked it, or put This
    /// computer in its window) was marked closed in every window, and their next Files icon
    /// brought it back as a tab though nobody closed it. Only `close_by_user` marks it.
    #[gpui::test]
    fn a_file_window_left_by_another_way_is_not_closed_by_the_user(cx: &mut TestAppContext) {
        use crate::left_panel::{Arrange, Icon, PanelMode, Sides, View, Zone};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let click = |id: &'static str, cx: &mut VisualTestContext| {
            let Some(at) = cx.debug_bounds(id) else {
                panic!("{id} is not drawn");
            };
            let at = at.center();
            cx.simulate_click(at, gpui::Modifiers::none());
            refresh(cx);
        };
        let sides = |cx: &mut VisualTestContext| root.read_with(cx, |r, _| r.panel.sides);
        let pair = PanelMode::alone(View::LocalFiles).next_to(
            View::LocalFiles,
            View::Files,
            false,
            Arrange::SideBySide,
        );
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: Some(pair),
                        bottom: None,
                    },
                    window,
                    cx,
                )
            })
        });
        refresh(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.rail_drop(Icon::One(View::Files), Zone::OwnWindow, window, cx)
            })
        });
        refresh(cx);
        assert!(root.read_with(cx, |r, _| r.panel.floats.holds(View::Files)));
        // Another window takes Server out of its own window (as a dock there does): the list
        // changes, nobody closed the window.
        cx.update(|_, app| {
            let cur = crate::view_window::floats(app);
            crate::view_window::change(cur, cur.without(View::Files), app)
        });
        refresh(cx);
        let now = sides(cx);
        assert!(!now.holds(View::Files), "{now:?}");
        click("rail-files", cx);
        click("rail-files", cx);
        let back = sides(cx);
        assert!(back.holds(View::LocalFiles), "{back:?}");
        assert!(
            !back.holds(View::Files),
            "Server not closed by the user: {back:?}"
        );
    }

    /// Review finding: a settings reload read before the bottom height's own write put the old
    /// height back. A reload older than that write is not taken; a newer one is.
    #[gpui::test]
    fn an_older_reload_does_not_put_the_bottom_height_back(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, keys};
        let (root, cx) = open_test_root(cx);
        with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 240.0, cx);
        let before = cx.update(|_, app| crate::window_hub::current_read_gen(app));
        cx.update(|_, app| {
            root.update(app, |r, cx| {
                r.bottom_height = 300.0;
                r.save_bottom_height(cx);
            })
        });
        bottom_refresh(cx);
        let written = root
            .read_with(cx, |r, _| r.bottom_written_gen)
            .expect("the write landed");
        let with_h = |h: f64| {
            let mut s = AppSettings::default();
            s.extra.insert(keys::BOTTOM_HEIGHT.to_string(), h.into());
            s
        };
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.load_panel(&with_h(240.0), Some(before.min(written)), window, cx)
            })
        });
        root.read_with(cx, |r, _| assert_eq!(r.bottom_height, 300.0, "older read"));
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.load_panel(&with_h(260.0), Some(written + 1), window, cx)
            })
        });
        root.read_with(cx, |r, _| assert_eq!(r.bottom_height, 260.0, "newer read"));
    }

    /// The sides collapsed (Ctrl+Shift+B) or a narrow window: the dock goes with them and the
    /// terminal gets its height back.
    #[gpui::test]
    fn collapsing_the_sides_gives_the_terminal_the_docks_height(cx: &mut TestAppContext) {
        use crate::left_panel::PanelMode;
        let (root, cx) = open_test_root(cx);
        let tile_h = |cx: &mut VisualTestContext| {
            cx.update(|window, app| root.read(app).tile_rect(window).h)
        };
        let open = tile_h(cx);
        with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 240.0, cx);
        let docked = tile_h(cx);
        assert!(open - docked >= 240.0, "{open} -> {docked}");
        cx.update(|window, app| root.update(app, |r, cx| r.set_sidebar_visible(false, window, cx)));
        bottom_refresh(cx);
        assert_eq!(tile_h(cx), open, "collapsed");
        let h = cx.update(|window, app| root.read(app).bottom_drawn_height(window));
        assert_eq!(h, 0.0);
        root.read_with(cx, |r, _| {
            assert_eq!(
                r.panel.sides.bottom,
                Some(PanelMode::QUICK_COMMANDS),
                "kept"
            )
        });
        cx.update(|window, app| root.update(app, |r, cx| r.set_sidebar_visible(true, window, cx)));
        bottom_refresh(cx);
        assert_eq!(tile_h(cx), docked, "back");
        // A window under 900 px: collapsed too.
        cx.simulate_resize(size(px(850.0), px(640.0)));
        bottom_refresh(cx);
        let h = cx.update(|window, app| root.read(app).bottom_drawn_height(window));
        assert_eq!(h, 0.0, "narrow");
    }

    /// A shorter window draws the dock lower; the stored height stays, and comes back when the
    /// window is taller again.
    #[gpui::test]
    fn a_shorter_window_keeps_the_stored_bottom_height(cx: &mut TestAppContext) {
        use crate::left_panel::PanelMode;
        let (root, cx) = open_test_root(cx);
        with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 400.0, cx);
        let drawn = |cx: &mut VisualTestContext| {
            cx.update(|window, app| root.read(app).bottom_drawn_height(window))
        };
        assert_eq!(drawn(cx), 400.0);
        cx.simulate_resize(size(px(1000.0), px(420.0)));
        bottom_refresh(cx);
        assert!(drawn(cx) < 400.0 && drawn(cx) > 0.0, "{}", drawn(cx));
        root.read_with(cx, |r, _| assert_eq!(r.bottom_height, 400.0));
        cx.simulate_resize(size(px(1000.0), px(900.0)));
        bottom_refresh(cx);
        assert_eq!(drawn(cx), 400.0);
        root.read_with(cx, |r, _| assert_eq!(r.bottom_height, 400.0));
    }

    /// A toolbar attached at the bottom: the dock sits above it, across the window.
    #[gpui::test]
    fn the_dock_sits_above_a_toolbar_attached_at_the_bottom(cx: &mut TestAppContext) {
        use crate::left_panel::{Icon, PanelMode};
        use crate::rail_place::{Edge, Place};
        let (root, cx) = open_test_root(cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.rail_moved(Place::Attached(Edge::Bottom), window, cx)
            })
        });
        with_bottom_dock(&root, PanelMode::QUICK_COMMANDS, 200.0, cx);
        let dock = cx.debug_bounds("side-bottom").expect("dock drawn");
        let vw = cx.update(|window, _| f32::from(window.viewport_size().width));
        assert_eq!(dock.origin.x, px(0.0));
        assert!((f32::from(dock.size.width) - vw).abs() < 1.0);
        let icon = cx
            .debug_bounds(Box::leak(
                format!("rail-{}", Icon::RAIL[0].key()).into_boxed_str(),
            ))
            .expect("toolbar drawn");
        assert!(
            icon.origin.y >= dock.origin.y + dock.size.height - px(0.5),
            "toolbar under the dock: {icon:?} / {dock:?}"
        );
    }

    /// The Files icon (the owner's design, step 3a): a click opens This computer, Server and
    /// History as tabs of one place, in that order; dragged to the right edge, the three move
    /// there as that one place; a click hides them and the next brings them back there. Driven
    /// with the mouse, as on screen. (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn the_files_icon_opens_the_three_file_tabs_and_drags_them_as_one_place(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{PanelMode, Sides, View};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let none = gpui::Modifiers::none;
        cx.update(|window, app| {
            root.update(app, |r, cx| {
                r.set_sides(Sides::left_only(PanelMode::BOOKMARKS), window, cx)
            })
        });
        refresh(cx);
        let three = |active: View| {
            PanelMode::alone(View::LocalFiles)
                .with_tab(View::LocalFiles, View::Files)
                .with_tab(View::LocalFiles, View::Transfers)
                .activate(active)
        };
        // A click: the three as tabs on the left, This computer drawn.
        let icon = cx.debug_bounds("rail-files").expect("Files icon").center();
        cx.simulate_click(icon, none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.left, Some(three(View::LocalFiles)));
            assert_eq!(r.panel.sides.right, None);
        });
        assert!(cx.debug_bounds("tab-row-local_files").is_some(), "tab row");
        let tab = |k: &str, cx: &mut VisualTestContext| {
            cx.debug_bounds(Box::leak(format!("panel-tab-{k}").into_boxed_str()))
                .unwrap_or_else(|| panic!("tab {k} drawn"))
        };
        let (l, s, h) = (
            tab("local_files", cx),
            tab("files", cx),
            tab("transfers", cx),
        );
        assert!(
            l.origin.x < s.origin.x && s.origin.x < h.origin.x,
            "This computer, Server, History"
        );
        assert_eq!(
            (l.origin.y, s.origin.y),
            (h.origin.y, h.origin.y),
            "one row"
        );
        // Dragged to the right edge strip: the three move there as one place.
        let (vw, top, hgt) = cx.update(|window, app| {
            let r = root.read(app);
            let b = r.body_rect(window);
            (f32::from(window.viewport_size().width), b.y, b.h)
        });
        let ins = cx.update(|_, app| root.read(app).rail_insets());
        let to = point(
            px(vw - ins.right - left_panel_strip() / 2.0),
            px(top + hgt * 0.5),
        );
        cx.simulate_mouse_down(icon, MouseButton::Left, none());
        cx.simulate_mouse_move(
            point(icon.x + px(20.0), icon.y),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_move(
            point((icon.x + to.x) / 2.0, to.y),
            Some(MouseButton::Left),
            none(),
        );
        refresh(cx);
        cx.simulate_mouse_move(to, Some(MouseButton::Left), none());
        refresh(cx);
        cx.simulate_mouse_up(to, MouseButton::Left, none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert_eq!(r.panel.sides.right, Some(three(View::LocalFiles)));
            assert_eq!(r.panel.sides.left, None, "nothing left behind");
            assert!(r.sidebar_visible);
        });
        // Drawn on the right now: the tabs' latest bounds are there.
        let h = tab("transfers", cx);
        assert!(h.origin.x > px(vw / 2.0), "History's tab on the right");
        // A click hides them (all the sides showed: they collapse and keep them); the next
        // brings them back on the right.
        cx.simulate_click(icon, none());
        refresh(cx);
        root.read_with(cx, |r, _| assert!(!r.sidebar_visible));
        cx.simulate_click(icon, none());
        refresh(cx);
        root.read_with(cx, |r, _| {
            assert!(r.sidebar_visible);
            assert_eq!(r.panel.sides.right, Some(three(View::LocalFiles)));
        });
    }

    fn left_panel_strip() -> f32 {
        crate::left_panel::EDGE_STRIP
    }

    #[gpui::test]
    fn the_toolbar_keeps_its_first_place_and_moves_to_any_edge(cx: &mut TestAppContext) {
        use crate::left_panel::{View, Zone};
        use crate::rail_place::{Edge, Place};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        refresh(cx);
        // Its first place: the 38 px rail at the left edge, icon for icon where the end-to-end
        // scripts click it; the grip comes after the last icon.
        let rail = cx.debug_bounds("left-rail").expect("toolbar drawn");
        assert_eq!((rail.origin.x, rail.size.width), (px(0.0), px(38.0)));
        let bm = cx.debug_bounds("rail-bookmarks").expect("bookmarks icon");
        // Full width inside the rail's 1 px right border, as on main.
        assert_eq!((bm.size.width, bm.size.height), (px(37.0), px(38.0)));
        assert_eq!(bm.origin.y, rail.origin.y + px(4.0));
        let qc = cx
            .debug_bounds("rail-quick_commands")
            .expect("quick commands icon");
        assert_eq!(qc.origin.y, bm.origin.y + px(3.0 * 40.0));
        let grip = cx.debug_bounds("rail-grip").expect("grip");
        assert!(grip.origin.y >= qc.origin.y + qc.size.height);
        // An icon let go over the drop zones from the floating toolbar lands where they are
        // drawn: the left strip, the docked list, the terminal; on the toolbar nothing.
        cx.update(|window, app| {
            let r = root.read(app);
            assert_eq!(
                r.zone_at((60.0, 300.0), window),
                Some(Zone::Edge(crate::left_panel::Side::Left))
            );
            assert_eq!(r.zone_at((10.0, 300.0), window), None);
            assert_eq!(r.zone_at((700.0, 300.0), window), Some(Zone::OwnWindow));
            // Over the docked list (when the left side is drawn at this size): one of its zones.
            if r.drawn_side_widths(window).0 > 200.0 {
                assert!(matches!(
                    r.zone_at((200.0, 300.0), window),
                    Some(
                        Zone::Above(View::Bookmarks)
                            | Zone::Middle(View::Bookmarks)
                            | Zone::Below(View::Bookmarks)
                    )
                ));
            }
        });
        let tile =
            |cx: &mut VisualTestContext| cx.update(|window, app| root.read(app).tile_rect(window));
        let left_tile = tile(cx);
        let put = |p: Place, cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                crate::rail_window::on_settings(p, None, app);
                root.update(app, |r, cx| r.rail_moved(p, window, cx));
            });
            refresh(cx);
        };
        // Top: horizontal, across the window, height taken from the terminal.
        put(Place::Attached(Edge::Top), cx);
        let rail = cx.debug_bounds("left-rail").expect("toolbar on top");
        assert_eq!((rail.origin.x, rail.size.height), (px(0.0), px(38.0)));
        let (bm, srv) = (
            cx.debug_bounds("rail-bookmarks").expect("bookmarks"),
            cx.debug_bounds("rail-files").expect("server"),
        );
        assert_eq!(srv.origin.y, bm.origin.y);
        assert!(srv.origin.x > bm.origin.x);
        let top_tile = tile(cx);
        assert_eq!(top_tile.y, left_tile.y + 38.0);
        assert_eq!(top_tile.x, left_tile.x - 38.0);
        // Right: vertical, at the window's right edge; the left side starts at the left edge.
        put(Place::Attached(Edge::Right), cx);
        let rail = cx.debug_bounds("left-rail").expect("toolbar on the right");
        assert_eq!(rail.origin.x + rail.size.width, px(1000.0));
        assert_eq!(tile(cx).x, left_tile.x - 38.0);
        // Floating: not drawn in the terminal window, which gets the whole body.
        cx.update(|window, app| {
            root.update(app, |r, cx| r.rail_moved(Place::Floating, window, cx))
        });
        refresh(cx);
        // (gpui keeps an element's debug bounds after it stops being drawn, so this is checked
        // by the layout: no inset, the terminal starts where the left toolbar's width was.)
        cx.update(|_, app| {
            let ins = root.read(app).rail_insets();
            assert_eq!(
                (ins.left, ins.right, ins.top, ins.bottom),
                (0.0, 0.0, 0.0, 0.0)
            );
        });
        let float_tile = tile(cx);
        assert_eq!(
            (float_tile.x, float_tile.y),
            (left_tile.x - 38.0, left_tile.y)
        );
        // The grip let go near the bottom edge attaches the toolbar there, app-wide.
        put(Place::default(), cx);
        cx.update(|window, app| {
            root.update(app, |r, cx| r.grip_let_go_at((500.0, 630.0), window, cx))
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            assert_eq!(
                crate::rail_window::place(app),
                Place::Attached(Edge::Bottom)
            );
        });
    }

    /// The transfer strip (the owner's design): a running transfer that goes to This computer is
    /// drawn under that list; finished, it stays 5 s by the window's clock and leaves, also
    /// without a redraw in between. The window's transfers are a fixed list here (nothing can
    /// run a real transfer in a test). (A gpui test: runs on Linux, not on Windows.)
    #[gpui::test]
    fn a_strip_row_shows_under_this_computer_and_leaves_five_seconds_after_it_finished(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{PanelMode, Sides, View};
        use crate::transfer_strip::{Placement, StripList, StripRoute};
        use crate::transfer_strip_view::{StripLook, StripRow};
        use nekoterm_store::{TransferDirection, TransferProtocol, TransferStatus};
        let (root, cx) = open_test_root(cx);
        let refresh = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        };
        let row = |status: TransferStatus| {
            crate::transfers_view::row_from_ledger(&nekoterm_store::TransferLedgerEntry {
                id: "sftp:strip-test".into(),
                protocol: TransferProtocol::Sftp,
                direction: TransferDirection::Download,
                host_key: String::new(),
                host_label: "srv.example".into(),
                name: "report.pdf".into(),
                local_path: "/tmp/report.pdf".into(),
                remote_path: "/srv/report.pdf".into(),
                total_bytes: Some(1000),
                done_bytes: 400,
                checkpoint_acked: 0,
                is_dir: false,
                status,
                error_text: String::new(),
                partial_name: String::new(),
                local_dev: None,
                local_ino: None,
                write_seq: 0,
                created_at: 1,
                updated_at: 1,
            })
        };
        let live: Rc<std::cell::RefCell<Vec<StripRow>>> = Rc::default();
        let feed = live.clone();
        let data = root.read_with(cx, |r, _| r.strips.data.clone());
        cx.update(|window, app| {
            data.update(app, |d, _| {
                d.set_source(Rc::new(move |_, _| {
                    Some(StripLook {
                        rows: feed.borrow().clone(),
                        alive: Default::default(),
                    })
                }))
            });
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::alone(View::LocalFiles)),
                        right: None,
                        bottom: None,
                    },
                    window,
                    cx,
                )
            });
        });
        refresh(cx);
        assert!(
            cx.debug_bounds("files-local-side").is_some(),
            "This computer"
        );
        assert!(
            cx.debug_bounds("transfer-strip-local").is_none(),
            "no strip while nothing runs"
        );
        let set = |status, cx: &mut VisualTestContext| {
            *live.borrow_mut() = vec![StripRow {
                row: row(status),
                place: Placement {
                    route: StripRoute::Local,
                    runner: Some(1),
                },
                owner: crate::transfer_strip::Owner::Browser(1),
            }];
            root.update(cx, |r, cx| r.refresh_transfers_from_other_window(cx));
        };
        set(TransferStatus::Active, cx);
        refresh(cx);
        assert!(cx.debug_bounds("transfer-strip-local").is_some(), "strip");
        assert!(
            cx.debug_bounds("strip-row-sftp:strip-test").is_some(),
            "the running row is drawn"
        );
        // It finished: still there for a moment, then gone 5 s later.
        set(TransferStatus::Completed, cx);
        refresh(cx);
        let shown = |cx: &mut VisualTestContext| {
            cx.update(|_, app| {
                let now = app.background_executor().now();
                data.read(app).rows_for(StripList::Local, now).len()
            })
        };
        assert_eq!(shown(cx), 1, "finished, still shown");
        cx.executor().advance_clock(Duration::from_millis(4_900));
        refresh(cx);
        assert_eq!(shown(cx), 1, "not yet 5 s");
        cx.executor().advance_clock(Duration::from_millis(200));
        refresh(cx);
        assert_eq!(shown(cx), 0, "left after 5 s");
        // The tick took it out by itself (no new look was asked for), and the board still holding
        // the finished row does not bring it back.
        cx.update(|_, app| assert!(data.read(app).state().tracked().is_empty()));
        root.update(cx, |r, cx| r.refresh_transfers_from_other_window(cx));
        refresh(cx);
        assert_eq!(shown(cx), 0, "it does not come back");
    }

    /// This computer's strip is drawn under the Server list when This computer is not drawn: a
    /// download there is not left unseen.
    #[gpui::test]
    fn this_computers_strip_shows_under_the_server_list_when_this_computer_is_hidden(
        cx: &mut TestAppContext,
    ) {
        use crate::left_panel::{PanelMode, Sides, View};
        use crate::transfer_strip::{LocalStripAt, Owner, Placement, StripRoute};
        use crate::transfer_strip_view::{StripLook, StripRow};
        use nekoterm_store::{TransferDirection, TransferProtocol, TransferStatus};
        let (root, cx) = open_test_root(cx);
        let row = crate::transfers_view::row_from_ledger(&nekoterm_store::TransferLedgerEntry {
            id: "sftp:down".into(),
            protocol: TransferProtocol::Sftp,
            direction: TransferDirection::Download,
            host_key: String::new(),
            host_label: "srv.example".into(),
            name: "report.pdf".into(),
            local_path: "/tmp/report.pdf".into(),
            remote_path: "/srv/report.pdf".into(),
            total_bytes: Some(1000),
            done_bytes: 400,
            checkpoint_acked: 0,
            is_dir: false,
            status: TransferStatus::Active,
            error_text: String::new(),
            partial_name: String::new(),
            local_dev: None,
            local_ino: None,
            write_seq: 0,
            created_at: 1,
            updated_at: 1,
        });
        let data = root.read_with(cx, |r, _| r.strips.data.clone());
        cx.update(|window, app| {
            data.update(app, |d, _| {
                d.set_source(Rc::new(move |_, _| {
                    Some(StripLook {
                        rows: vec![StripRow {
                            row: row.clone(),
                            place: Placement {
                                route: StripRoute::Local,
                                runner: Some(1),
                            },
                            owner: Owner::Browser(1),
                        }],
                        alive: Default::default(),
                    })
                }))
            });
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::alone(View::Files)),
                        right: None,
                        bottom: None,
                    },
                    window,
                    cx,
                );
                r.refresh_transfers_from_other_window(cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("files-remote-side").is_some(), "Server");
        assert!(cx.debug_bounds("files-local-side").is_none());
        root.read_with(cx, |r, _| {
            assert_eq!(r.local_strip_at(), LocalStripAt::Server)
        });
        assert!(
            cx.debug_bounds("transfer-strip-local").is_some(),
            "the download shows under the Server list"
        );
        assert!(cx.debug_bounds("strip-row-sftp:down").is_some());
    }

    /// The two lists side by side (here along the bottom) draw ONE strip under the pair (the
    /// owner's design, step 5): the rows of either list in one list with one row limit and one
    /// "+N more"; neither list draws a strip of its own.
    #[gpui::test]
    fn the_lists_side_by_side_draw_one_strip_with_the_rows_of_both(cx: &mut TestAppContext) {
        use crate::left_panel::{PanelMode, Sides, View};
        use crate::transfer_strip::{Owner, Placement, StripList, StripRoute};
        use crate::transfer_strip_view::{StripLook, StripRow};
        use nekoterm_store::{TransferDirection, TransferProtocol, TransferStatus};
        let (root, cx) = open_test_root(cx);
        // The test window has no terminal for the Server list to show, so every row here goes to
        // This computer; that the merged list holds the rows of either list is the pure test
        // `the_strip_under_both_lists_shows_the_rows_of_either` (transfer_strip.rs).
        let row = |id: &str, direction| {
            crate::transfers_view::row_from_ledger(&nekoterm_store::TransferLedgerEntry {
                id: id.into(),
                protocol: TransferProtocol::Sftp,
                direction,
                host_key: String::new(),
                host_label: "srv.example".into(),
                name: format!("{id}.bin"),
                local_path: "/tmp/x".into(),
                remote_path: "/srv/x".into(),
                total_bytes: Some(1000),
                done_bytes: 400,
                checkpoint_acked: 0,
                is_dir: false,
                status: TransferStatus::Active,
                error_text: String::new(),
                partial_name: String::new(),
                local_dev: None,
                local_ino: None,
                write_seq: 0,
                created_at: 1,
                updated_at: 1,
            })
        };
        // Five downloads to This computer.
        let mut rows = Vec::new();
        for i in 0..5 {
            rows.push(StripRow {
                row: row(&format!("sftp:down{i}"), TransferDirection::Download),
                place: Placement {
                    route: StripRoute::Local,
                    runner: Some(1),
                },
                owner: Owner::Browser(1),
            });
        }
        let data = root.read_with(cx, |r, _| r.strips.data.clone());
        cx.update(|window, app| {
            data.update(app, |d, _| {
                d.set_source(Rc::new(move |_, _| {
                    Some(StripLook {
                        rows: rows.clone(),
                        alive: Default::default(),
                    })
                }))
            });
            root.update(app, |r, cx| {
                r.set_sides(
                    Sides {
                        left: Some(PanelMode::BOOKMARKS),
                        right: None,
                        bottom: Some(PanelMode::pair(View::LocalFiles, View::Files)),
                    }
                    .normalized(),
                    window,
                    cx,
                );
                r.refresh_transfers_from_other_window(cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("files-local-side").is_some(),
            "This computer"
        );
        assert!(cx.debug_bounds("files-remote-side").is_some(), "Server");
        let band = cx.debug_bounds("files-merged-strip").expect("one strip");
        let local = cx.debug_bounds("files-local-side").expect("This computer");
        let server = cx.debug_bounds("files-remote-side").expect("Server");
        assert!(band.origin.x <= local.origin.x.min(server.origin.x) + px(1.0));
        assert!(
            band.origin.x + band.size.width + px(1.0)
                >= (local.origin.x + local.size.width).max(server.origin.x + server.size.width),
            "across both lists"
        );
        assert!(cx.debug_bounds("transfer-strip-both").is_some());
        // Never drawn in this test: the lists' own strips.
        assert!(cx.debug_bounds("transfer-strip-local").is_none());
        assert!(cx.debug_bounds("transfer-strip-server").is_none());
        // One list of five rows; three drawn and one "+2 more".
        let shown = cx.update(|_, app| {
            let now = app.background_executor().now();
            let shown = root.read(app).server_shown(app);
            data.read(app).rows_for(StripList::Both(shown), now)
        });
        assert_eq!(shown.len(), 5);
        assert!(
            cx.debug_bounds("transfer-strip-more-both").is_some(),
            "+N more"
        );
        assert!(cx.debug_bounds("transfer-strip-more-local").is_none());
        assert!(cx.debug_bounds("transfer-strip-more-server").is_none());
        let drawn = shown
            .iter()
            .filter(|(r, _)| {
                cx.debug_bounds(Box::leak(format!("strip-row-{}", r.id).into_boxed_str()))
                    .is_some()
            })
            .count();
        assert_eq!(drawn, 3, "one row limit for the two lists");
    }

    /// A docked browser's own starts go to the Server list from the moment it is attached (a
    /// ledger resume before it was ever drawn included), and the strips leave out a Files pane's
    /// own transfers (its list shows them).
    #[gpui::test]
    fn a_dock_routes_to_the_server_list_before_it_is_drawn(cx: &mut TestAppContext) {
        use crate::files::board::{Direction, Row};
        use crate::transfer_strip::StripRoute;
        use nekoterm_core::ssh::sftp::{TransferId, TransferQueue};
        let (root, cx) = open_test_root(cx);
        cx.update(|_window, app| {
            let queue = TransferQueue::new(Default::default()).expect("queue");
            let files = app
                .new(|cx| crate::files::FilesView::new("dock-host".into(), queue, false, None, cx));
            let start = SshStart::from_args_in(
                &SshArgs {
                    target: "dock-host".into(),
                    ..Default::default()
                },
                || Ok(Arc::new(nekoterm_core::ssh::SshConfig::default())),
            )
            .expect("ssh start");
            let ssh = app.new(|cx| SshView::new_files_for_test(start, files.clone(), cx));
            root.update(app, |r, cx| {
                let id = PaneId::alloc();
                r.docks.push(left::Dock {
                    id,
                    owner: None,
                    host: files_toggle::HostKey::Target {
                        user: String::new(),
                        host: "dock-host".into(),
                        port: 22,
                        private: false,
                    },
                    state: PaneState {
                        view: Pane::Ssh(ssh.clone()),
                        title: "dock-host".into(),
                        osc: String::new(),
                        bookmark_id: None,
                        fingerprint: None,
                        layers: Layers::default(),
                        log: LogMeta::default(),
                        private: false,
                        quick_text: None,
                        open_label: "dock-host".into(),
                        activity: Default::default(),
                        history_target: None,
                        broadcast_opt_out: false,
                        origin: LocalOrigin::DefaultShell,
                        _sub: None,
                    },
                });
                assert_eq!(files.read(cx).list_route(), StripRoute::FilesPane);
                r.sync_dock_list_route(id, cx);
                assert_eq!(files.read(cx).list_route(), StripRoute::Server(None));
                files.update(cx, |f, _| {
                    f.add_row_for_test(
                        Row::new(TransferId(1), 1, "pane.txt".into(), Direction::Upload)
                            .with_route(StripRoute::FilesPane),
                    );
                    f.add_row_for_test(
                        Row::new(TransferId(2), 1, "here.txt".into(), Direction::Download)
                            .with_route(StripRoute::Local),
                    );
                });
                let look = r.strip_look(&|_| false, cx);
                let names: Vec<&str> = look.rows.iter().map(|s| s.row.name.as_str()).collect();
                assert_eq!(names, ["here.txt"]);
                assert_eq!(look.rows[0].place.route, StripRoute::Local);
            });
        });
    }
}

#[cfg(all(test, not(windows)))]
mod port_forwards_modal_tests {
    use super::*;
    use crate::ssh_view::{LiveSshConn, TestLiveConn};
    use gpui::TestAppContext;

    #[gpui::test]
    fn open_port_forwards_for_does_not_stack_duplicates_and_reopens_after_close(
        cx: &mut TestAppContext,
    ) {
        let (root, cx) = cx.add_window_view(Root::new_for_test);
        let ssh_view = root.update_in(cx, |_r, window, cx| {
            let live: Arc<dyn LiveSshConn> = TestLiveConn::new(Vec::new());
            cx.new(|cx| SshView::new_running_for_test(live, window, cx))
        });

        root.update_in(cx, |r, window, cx| {
            r.open_port_forwards_for(&ssh_view, window, cx);
            r.open_port_forwards_for(&ssh_view, window, cx);
        });

        let modal_id = root.read_with(cx, |r, _| {
            assert_eq!(r.modals.len(), 1, "second open must not stack a duplicate");
            assert!(r.has_port_forwards_modal());
            r.modals[0].id
        });

        root.update_in(cx, |r, window, cx| {
            r.remove_modal(modal_id, window, cx);
        });
        root.read_with(cx, |r, _| {
            assert!(r.modals.is_empty());
            assert!(!r.has_port_forwards_modal());
        });

        // Reopening after close works cleanly.
        root.update_in(cx, |r, window, cx| {
            r.open_port_forwards_for(&ssh_view, window, cx);
        });
        let reopened_id = root.read_with(cx, |r, _| {
            assert_eq!(r.modals.len(), 1);
            assert!(r.has_port_forwards_modal());
            r.modals[0].id
        });
        assert_ne!(reopened_id, modal_id);

        // Close and open another modal: blocks_content() prevents opening PortForwards on top.
        root.update_in(cx, |r, window, cx| {
            r.remove_modal(reopened_id, window, cx);
            r.open_dialog(DialogKind::About, window, cx);
            r.open_port_forwards_for(&ssh_view, window, cx);
        });
        root.read_with(cx, |r, _| {
            assert_eq!(
                r.modals.len(),
                1,
                "PortForwards must not stack over another modal"
            );
            assert!(!r.has_port_forwards_modal());
        });
    }
}

#[cfg(all(test, not(windows)))]
mod inband_root_tests {
    use super::*;
    use crate::inband_ui::InbandPaneState;
    use crate::session::InbandMsg;
    use crate::view::TermSettings;
    use bytes::Bytes;
    use gpui::TestAppContext;
    use nekoterm_core::inband::{
        DEFAULT_ASK_TIMEOUT, DirSink, Direction, FileMeta, FileSink, Offer, OfferSource, Protocol,
        Role, SinkOpen, TransferEvent,
    };
    use nekoterm_core::stream::{
        BoxFuture, ByteSession, SessionEvent as CoreEvent, SessionKind, SessionState,
    };
    use std::any::Any;
    use std::sync::{Arc, Mutex};

    struct MockByte {
        written: Mutex<Vec<u8>>,
        state: Mutex<SessionState>,
    }

    impl MockByte {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                written: Mutex::new(Vec::new()),
                state: Mutex::new(SessionState::Running),
            })
        }
        fn written_snapshot(&self) -> Vec<u8> {
            self.written
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    struct WrapByte(Arc<MockByte>);

    impl ByteSession for WrapByte {
        fn kind(&self) -> SessionKind {
            SessionKind::Pty
        }
        fn state(&self) -> SessionState {
            self.0
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
        fn try_write(&self, data: Bytes) -> bool {
            self.0
                .written
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(&data);
            true
        }
        fn write<'a>(&'a self, data: Bytes) -> BoxFuture<'a, bool> {
            self.try_write(data);
            Box::pin(async { true })
        }
        fn write_blocking(&self, data: Bytes) -> bool {
            self.try_write(data)
        }
        fn resize(&self, _c: u16, _r: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn close(&self) {
            *self
                .0
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                SessionState::Ended(nekoterm_core::stream::SessionEnd::ClosedLocally);
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn make_pane(
        app: &mut gpui::App,
    ) -> (
        Entity<TerminalView>,
        Arc<MockByte>,
        tokio::sync::mpsc::Sender<CoreEvent>,
    ) {
        let byte = MockByte::new();
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let connected = crate::streams::adapter::connected(
            Box::new(WrapByte(byte.clone())),
            rx,
            crate::streams::adapter::Flavour::Local,
        )
        .expect("connected");
        let tv = app.new(|cx| {
            TerminalView::from_connected_with(
                TermSettings::default(),
                Arc::new(Theme::default()),
                "root-inband".into(),
                connected,
                None,
                80,
                24,
                cx,
            )
        });
        (tv, byte, tx)
    }

    #[gpui::test]
    fn transfers_note_singular_plural_at_terminal_and_quit_cancels_inband(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("dup.txt"), b"old").expect("write");
        let (ask_tx, ask_rx) = std::sync::mpsc::channel();
        let mut sink = DirSink::new(dir.path(), nekoterm_core::inband::Collision::Ask).on_ask(
            move |req| {
                let _ = ask_tx.send(req);
            },
            DEFAULT_ASK_TIMEOUT,
        );
        let jh = std::thread::spawn(move || {
            let meta = FileMeta::file("dup.txt", Some(4));
            sink.open(&meta).expect("open")
        });
        let req = ask_rx.recv().expect("ask request");

        let (p1, p2) = (PaneId::alloc(), PaneId::alloc());
        let (tv1, b1, _tx1, tv2, b2, _tx2) = cx.update(|app| {
            let (tv1, b1, tx1) = make_pane(app);
            let (tv2, b2, tx2) = make_pane(app);
            (tv1, b1, tx1, tv2, b2, tx2)
        });

        // Use add_window_view to obtain real Subscription values for PaneState.
        let (sub1, sub2) = {
            let t1 = tv1.clone();
            let t2 = tv2.clone();
            let (_, vcx) = cx.add_window_view(|_w, _cx| gpui::Empty);
            vcx.update(|_w, app| (app.observe(&t1, |_, _| {}), app.observe(&t2, |_, _| {})))
        };

        cx.update(|app| {
            let pane_state = |tv: Entity<TerminalView>, sub: gpui::Subscription| PaneState {
                view: Pane::Local(tv),
                title: "t".into(),
                osc: String::new(),
                bookmark_id: None,
                fingerprint: None,
                layers: Layers::default(),
                log: LogMeta::default(),
                private: false,
                quick_text: None,
                open_label: "t".into(),
                activity: Default::default(),
                history_target: None,
                broadcast_opt_out: false,
                origin: LocalOrigin::DefaultShell,
                _sub: Some(sub),
            };
            let mut ws: Workspace<PaneState> = Workspace::default();
            ws.push_tab(1, "t1".into(), p1, pane_state(tv1.clone(), sub1));
            ws.push_tab(2, "t2".into(), p2, pane_state(tv2.clone(), sub2));
            let ids = [p1, p2];

            // Idle: at_terminal is true, count is 0.
            assert!(ws.pane(p1).expect("p1").view.at_terminal(app));
            assert_eq!(count_active_inband_transfers(&ws, &ids, app), 0);
            assert_eq!(InbandPaneState::close_warning_for_count(0), None);

            // Active tmux control mode excludes gateway pane from at_terminal / broadcast.
            tv1.read(app)
                .tmux_control()
                .expect("tmux ctl")
                .set_active(true);
            assert!(
                !ws.pane(p1).expect("p1").view.at_terminal(app),
                "active tmux gateway must be excluded from at_terminal / broadcast"
            );
            tv1.read(app)
                .tmux_control()
                .expect("tmux ctl")
                .set_active(false);
            assert!(ws.pane(p1).expect("p1").view.at_terminal(app));

            // Offered excludes pane from broadcast/quick commands.
            tv1.update(app, |tv, cx| {
                tv.handle_inband_msg(
                    InbandMsg::Transfer {
                        id: 1,
                        event: TransferEvent::Offered(Offer {
                            direction: Direction::Download,
                            protocol: Protocol::Zmodem,
                            files: vec![],
                            source: OfferSource::Detected,
                        }),
                    },
                    cx,
                );
            });
            assert!(!ws.pane(p1).expect("p1").view.at_terminal(app));
            assert_eq!(count_active_inband_transfers(&ws, &ids, app), 0);

            // ManualPicker also excludes pane from broadcast/quick commands.
            tv1.update(app, |tv, cx| tv.decline_inband(cx));
            tv1.update(app, |tv, cx| {
                tv.open_inband_picker(Direction::Download, cx)
                    .expect("picker");
            });
            assert!(!ws.pane(p1).expect("p1").view.at_terminal(app));

            // Start active transfers on both panes -> singular then plural wording.
            tv1.update(app, |tv, cx| {
                let ctl = tv.inband_control().expect("ctl1");
                let id = ctl
                    .start(
                        Protocol::Ymodem { g: false },
                        Role::Receive(Box::new(nekoterm_core::inband::MemSink::new())),
                    )
                    .expect("start1");
                tv.inband.state.start_manual(
                    id,
                    Direction::Download,
                    Protocol::Ymodem { g: false },
                    Some(dir.path().to_path_buf()),
                );
                tv.terminal().expect("term1").shared.push_inband_ask(req);
                cx.notify();
            });
            assert_eq!(count_active_inband_transfers(&ws, &ids, app), 1);
            assert_eq!(
                InbandPaneState::close_warning_for_count(1).as_deref(),
                Some("An in-band file transfer is still running. Closing cancels it.")
            );

            tv2.update(app, |tv, cx| {
                let ctl = tv.inband_control().expect("ctl2");
                let id = ctl
                    .start(
                        Protocol::Ymodem { g: false },
                        Role::Receive(Box::new(nekoterm_core::inband::MemSink::new())),
                    )
                    .expect("start2");
                tv.inband.state.start_manual(
                    id,
                    Direction::Download,
                    Protocol::Ymodem { g: false },
                    Some(dir.path().to_path_buf()),
                );
                cx.notify();
            });
            assert_eq!(count_active_inband_transfers(&ws, &ids, app), 2);
            assert_eq!(
                InbandPaneState::close_warning_for_count(2).as_deref(),
                Some("2 in-band file transfers are still running. Closing cancels them.")
            );

            // Quit cancellation cancels both transfers and drains queued Ask with Skip.
            let _ = cancel_panes_inband(&ws, &ids, app);
        });

        assert_eq!(jh.join().expect("sink thread"), SinkOpen::Skip);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !(b1.written_snapshot().contains(&0x18) && b2.written_snapshot().contains(&0x18)) {
            assert!(
                std::time::Instant::now() < deadline,
                "expected CAN abort bytes on both panes"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn tiled_pane_header_height_matches_for_observe_opt_out_casting_and_zoom() {
        let h = crate::ui::mark_bar::PANE_HEADER_HEIGHT;
        // Single plain tiled pane has no header.
        assert_eq!(
            tiled_pane_header_height(1, false, false, false, false, false),
            0.0
        );
        // Single pane with Observe, Broadcast opt-out, Casting, or Outlier reserves and paints header.
        assert_eq!(
            tiled_pane_header_height(1, false, false, true, false, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(1, false, false, false, true, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(1, false, true, false, false, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(1, false, false, false, false, true),
            h
        );
        // Zoomed plain multi-pane has no header, but zoomed Observe/opt-out/Casting/Outlier keeps header.
        assert_eq!(
            tiled_pane_header_height(2, true, false, false, false, false),
            0.0
        );
        assert_eq!(
            tiled_pane_header_height(2, true, false, true, false, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(2, true, false, false, true, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(2, true, true, false, false, false),
            h
        );
        assert_eq!(
            tiled_pane_header_height(2, true, false, false, false, true),
            h
        );
        // Multi-pane unzoomed always has header.
        assert_eq!(
            tiled_pane_header_height(2, false, false, false, false, false),
            h
        );
    }
}

#[cfg(test)]
mod fleet_diff_root_tests {
    use super::*;

    #[test]
    fn tiled_pane_header_height_reserves_header_for_outlier_on_single_and_zoomed_panes() {
        let h = crate::ui::mark_bar::PANE_HEADER_HEIGHT;
        assert_eq!(
            tiled_pane_header_height(1, false, false, false, false, false),
            0.0
        );
        assert_eq!(
            tiled_pane_header_height(1, false, false, false, false, true),
            h
        );
        assert_eq!(
            tiled_pane_header_height(2, true, false, false, false, false),
            0.0
        );
        assert_eq!(
            tiled_pane_header_height(2, true, false, false, false, true),
            h
        );
    }

    #[test]
    fn ssh_password_prompt_redacts_broadcast_submit_even_when_echo_off_is_false() {
        let snap_hidden = crate::view::PreSubmitSnapshot {
            session_token: 1,
            command_started_seq: 3,
            orphan_end_seq: 0,
            integration_seen: true,
            command_seen: true,
            hidden: true,
            command_hint: Some("super-secret-password".into()),
        };
        // On SSH sessions `typed.hidden()` (`input_echo_off()`) is false, while
        // `pre_submit.hidden` detects the `Password:` / `[sudo] password:` prompt.
        assert!(should_redact_broadcast_submit(false, Some(&snap_hidden)));
        assert!(should_redact_broadcast_submit(true, None));

        let snap_visible = crate::view::PreSubmitSnapshot {
            hidden: false,
            ..snap_hidden
        };
        assert!(!should_redact_broadcast_submit(false, Some(&snap_visible)));
    }

    #[test]
    fn extract_host_token_rejects_shell_names_and_extracts_remote_hosts() {
        for shell in ["bash", "zsh", "fish", "cmd", "pwsh", "PowerShell", "sh"] {
            assert_eq!(
                extract_host_token(shell),
                None,
                "shell label {shell:?} must not become a host token"
            );
        }
        assert_eq!(
            extract_host_token("deploy@web-01.prod:22").as_deref(),
            Some("web-01.prod")
        );
        assert_eq!(extract_host_token("[::1]:2222").as_deref(), Some("::1"));
        assert_eq!(
            extract_host_token("db-replica-02.internal").as_deref(),
            Some("db-replica-02.internal")
        );
    }
}
