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
pub(crate) mod flight;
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
use crate::ext_connect::{self, ExtRef};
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
use crate::ui::scale::{R_CARD, R_CONTROL, T_BODY, T_CAPTION, T_HEADING, T_SMALL, scaled_px, srem};
use crate::ui::split::{SplitLook, splitter_handle};
use crate::ui::tab_drag::{FloatDragGhost, FloatMoveDrag, FloatResizeDrag, PaneDrag, PaneGhost};
use crate::ui::tabs::{TAB_BAR_HEIGHT, TabSpec, tab_strip};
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
mod multi_runner;
mod opened_from;
mod pane_type;
pub use look::WindowStatus;
use look::{apply_pane_look, renderer_theme_key};
use opened_from::OpenedFrom;
pub(crate) use pane_type::Pane;
#[cfg(test)]
use pane_type::pane_needs_you;
mod quick;
mod strip;
mod tab_menu;
#[cfg(test)]
mod ui_map;
pub(crate) use tab_menu::{quit_message, running_detail_lines};
#[cfg(all(test, not(windows)))]
mod tab_move_tests;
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

/// Snapshot of transfer state rendered directly by `Root` (Files rail icon in `root/left.rs` and
/// in-band failure/warning tab/pane attention marks via `Pane::needs_you`), used to avoid
/// invalidating all of `Root` on transfer progress ticks that leave Root chrome unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RailTransferBadge {
    pub(super) running: crate::transfers_view::TransferCounts,
    pub(super) unfocused: crate::transfer_strip::Unfocused,
    pub(super) attention: bool,
    pub(super) inband_attention: usize,
}

/// The decision behind `PaneState::live_bookmark_id`.
fn live_bookmark(stored: Option<&str>, edited: bool) -> Option<&str> {
    if edited { None } else { stored }
}

/// A start-folder warning of one tab (`stuck_folders::is_start_folder_notice`). All of a window's
/// notes are shown as one sticky toast (`Root::refresh_start_toast`).
struct StartNote {
    pane: PaneId,
    text: String,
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
    /// The bookmark this session was opened from (reconnect reloads it). Read only through
    /// `live_bookmark_id`: an edited tab is no longer its bookmark (`opened_from`).
    opened_from: OpenedFrom,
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
    /// This pane's flight recorder: in memory only, dropped with the pane.
    flight: crate::flight_recorder::FlightHandle,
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
            Pane::Notice(_) | Pane::CastReplay(_) => self.view.view_label(cx),
        }
    }

    /// The pane was retargeted by "Edit and retry".
    fn is_edited(&self, cx: &gpui::App) -> bool {
        self.view.is_edited(cx)
    }

    /// The bookmark a reconnect, a tint or a saved layout may use for this pane: the one it was
    /// opened from, unless "Edit and retry" retargeted it (an edited tab no longer is that host).
    /// The view owns the edited flag, so ask it; the stored id cannot be read any other way.
    fn live_bookmark_id(&self, cx: &gpui::App) -> Option<&str> {
        self.opened_from.live(self.is_edited(cx))
    }

    /// A store read made for this pane's bookmark `read_for` (its `live_bookmark_id` when the read
    /// started) may be applied now: the pane is still that bookmark's. An "Edit and retry" (or a
    /// save as bookmark) while the read ran makes it stale.
    fn bookmark_read_applies(&self, read_for: Option<&str>, cx: &gpui::App) -> bool {
        self.live_bookmark_id(cx) == read_for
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
    fn split_source<'a>(&'a self, cx: &'a gpui::App) -> crate::tab_label::SplitSource<'a> {
        use crate::tab_label::{PaneKind, SplitSource};
        let (kind, files) = match &self.view {
            Pane::Local(_) => (PaneKind::Local, false),
            Pane::Ssh(v) => (PaneKind::Remote, v.read(cx).is_files_pane()),
            Pane::Stream(_) | Pane::RemoteDesktop(_) => (PaneKind::Remote, false),
            Pane::Notice(_) | Pane::CastReplay(_) => (PaneKind::Other, false),
        };
        let keyed = match &self.view {
            Pane::Ssh(v) => v.read(cx).keyed_address(),
            _ => None,
        };
        SplitSource {
            kind,
            files,
            private: self.private,
            edited: self.is_edited(cx),
            bookmark_id: self.live_bookmark_id(cx),
            quick_text: self.quick_text.as_deref().or(keyed),
            origin: self.origin.split_origin(),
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

/// A user action on the panel, kept until the window first read the panel value.
type PanelOp = Box<dyn FnOnce(&mut Root, &mut Window, &mut Context<Root>)>;

/// One SSH pane or docked browser of the window as the Files Prod locks read it
/// (`Root::files_lock_tabs`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct FilesLockTab {
    pane: PaneId,
    /// The tab's name as the strip shows it (empty for a docked browser).
    tab: String,
    host: files_toggle::HostKey,
}

enum Phase {
    Opening,
    Ready,
    Failed(OpenFailure),
}

/// The first start-up window's own work: the update-restart tabs, the opt-in restore of the last
/// session, and What's new or Welcome. It reads the store, so it waits for it: `open_initial`
/// leaves it `Waiting` and it runs once, the first time the store is open (`take_when_ready`),
/// also when the store failed first and opened later (audit 2 G8). Which window is the first
/// start-up window is decided then (`window_hub::take_startup_restore`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartWork {
    /// Start-up requests were opened; the rest waits for the store. `asked`: the start asked for
    /// something (a link, `--bookmark`, `ssh` ...), so no restore and no Welcome.
    Waiting { asked: bool },
    /// Done, or this window has none (a window made for a moved tab).
    Settled,
}

impl StartWork {
    /// The waiting work, once, when the store is open; nothing otherwise.
    fn take_when_ready(&mut self, store_ready: bool) -> Option<bool> {
        match *self {
            StartWork::Waiting { asked } if store_ready => {
                *self = StartWork::Settled;
                Some(asked)
            }
            _ => None,
        }
    }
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
    /// The question about an external password manager entry (`Root::ext_asks`).
    ExternalAsk,
    PortForwards,
    UnlockQueue(Entity<crate::secrets_ui::UnlockDialog>),
    ShortcutTrust(String),
    McpApproval(u64),
}

/// Whether this dialog is Settings with a picture download running.
fn modal_download_running(m: &ModalEntry, cx: &gpui::App) -> bool {
    m.role == ModalRole::Settings
        && m.view
            .clone()
            .downcast::<crate::settings_ui::SettingsDialog>()
            .is_ok_and(|d| d.read(cx).download_running())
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
    /// Called when the storage in use changed or saved passwords were moved (dialogs that say
    /// where a password is read it again).
    on_storage: Option<std::rc::Rc<dyn Fn(&mut Window, &mut gpui::App)>>,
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

/// A connect that needs the user's yes for its password manager entries. What it would ask is not
/// kept: by the time its turn comes the bookmark may have changed or been allowed, so it is
/// prepared again then.
struct ExternalAsk {
    bookmark_id: String,
    dest: Dest,
    expect: Option<String>,
    title: String,
}

/// What the queue of those questions is doing. An open question is in `modals`, not here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ExtAskStep {
    #[default]
    Idle,
    /// The connect whose turn it is is being prepared.
    Preparing,
    /// An answer is being written down.
    Saving,
}

/// Where a bookmark connection goes.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Dest {
    NewTab,
    /// Open in a new tab behind the active tab without switching focus (e.g. MCP `open_session`
    /// with `focus: false`).
    NewTabBehind,
    /// Open in a new tab with its own independent SSH connection (bypasses the shared pool).
    NewTabFresh,
    /// A new tab of the bookmark as plain SSH, whatever transport it names.
    NewTabPlain,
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
    /// A new tab after the others that is not shown and takes no keyboard: start-up work that
    /// arrives late (the store opened after the window), while the user may be typing in a tab
    /// that is already there.
    NewTabBehind,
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
            Dest::NewTabBehind => Placement::NewTabBehind,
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

/// The shown tab and its panes, taken before a change that may show another tab
/// (`Root::shown_tab`, `Root::on_shown_tab_changed`).
#[derive(Clone, Debug)]
pub(super) struct ShownTab {
    id: u64,
    panes: Vec<PaneId>,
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

/// Is the close question asked before (its modal id) still among the open modals?
fn question_already_open(asked: Option<u64>, open_modals: impl IntoIterator<Item = u64>) -> bool {
    asked.is_some_and(|id| open_modals.into_iter().any(|m| m == id))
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

/// Cancel any active drag when Escape is pressed, optionally calling `cancel_float_drag` on
/// `cancel_float` to roll back an in-progress floating-pane move or resize session.
fn escape_cancels_drag<T: 'static>(
    cancel_float: Option<Entity<Root>>,
    cx: &mut Context<T>,
) -> Subscription {
    cx.intercept_keystrokes(move |ev, window, cx| {
        if ev.keystroke.key == "escape" && cx.has_active_drag() {
            cx.stop_active_drag(window);
            if let Some(root) = &cancel_float {
                root.update(cx, |r, cx| r.cancel_float_drag(window, cx));
            }
            cx.stop_propagation();
        }
    })
}

/// Whether a pane header belongs to a tiled pane or a floating pane (controls element ID prefixes
/// and tiled-only flex shrink behavior while keeping badges and action buttons in sync).
#[derive(Clone, Copy)]
enum PaneHeaderKind {
    Tiled,
    Float,
}

impl PaneHeaderKind {
    fn id(self, tiled: &'static str, float: &'static str) -> &'static str {
        match self {
            PaneHeaderKind::Tiled => tiled,
            PaneHeaderKind::Float => float,
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            PaneHeaderKind::Tiled => "pane",
            PaneHeaderKind::Float => "float",
        }
    }
}

/// Status flags rendered in both tiled and floating pane headers.
#[derive(Clone, Copy)]
struct PaneHeaderFlags {
    supports_obs: bool,
    observe: bool,
    opt_out: bool,
    outlier: bool,
    casting: bool,
}

fn pane_header_badge_pill(
    id_key: &'static str,
    pane_id: PaneId,
    tip: &'static str,
    label: &'static str,
    bg: nekoterm_store::Color,
    fg: nekoterm_store::Color,
    p: Palette,
    this: Entity<Root>,
    on_click: impl Fn(&mut Root, PaneId, &mut Window, &mut Context<Root>) + 'static,
) -> gpui::AnyElement {
    div()
        .id((id_key, pane_id.raw()))
        .cursor_pointer()
        .tooltip(crate::ui::tooltip::chrome_tooltip(tip, p))
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(move |_e, window, cx| {
            this.update(cx, |r, cx| {
                if r.focus_state(window, cx).blocks_content() {
                    return;
                }
                on_click(r, pane_id, window, cx);
            })
        })
        .child(crate::ui::widgets::badge(label, bg, fg))
        .into_any_element()
}

/// Build the shared status badges/pills (`OBSERVE`, `NO BCAST`, `OUTLIER`, `● CAST`) for a tiled
/// or floating pane header.
fn pane_header_badges(
    id: PaneId,
    kind: PaneHeaderKind,
    flags: PaneHeaderFlags,
    p: Palette,
    this: &Entity<Root>,
) -> Vec<gpui::AnyElement> {
    let mut badges = Vec::new();
    if flags.observe {
        badges.push(pane_header_badge_pill(
            kind.id("pane-observe-badge", "float-observe-badge"),
            id,
            crate::watch_only::BADGE_TIP,
            crate::watch_only::BADGE,
            p.warn,
            crate::ui::palette::text_on(p.warn),
            p,
            this.clone(),
            |r, id, window, cx| r.toggle_observe_pane(id, window, cx),
        ));
    }
    if flags.opt_out {
        badges.push(pane_header_badge_pill(
            kind.id("pane-nobcast-pill", "float-nobcast-pill"),
            id,
            "Excluded from broadcast typing — click to include in future broadcasts",
            "NO BCAST",
            p.raised,
            p.text_dim,
            p,
            this.clone(),
            |r, id, window, cx| r.toggle_pane_broadcast_opt_out(id, window, cx),
        ));
    }
    if flags.outlier {
        badges.push(pane_header_badge_pill(
            kind.id("pane-outlier-pill", "float-outlier-pill"),
            id,
            "Broadcast Fleet Diff outlier — click to inspect diff",
            "OUTLIER",
            p.danger,
            crate::ui::palette::text_on(p.danger),
            p,
            this.clone(),
            |r, id, window, cx| r.open_fleet_diff_for_pane(id, window, cx),
        ));
    }
    if flags.casting {
        let prefix = kind.prefix();
        badges.push(
            div()
                .id((kind.id("pane-cast-badge", "float-cast-badge"), id.raw()))
                .debug_selector(move || format!("{prefix}-cast-badge-{}", id.raw()))
                .child(crate::ui::widgets::badge(
                    "\u{25cf} CAST",
                    p.danger,
                    p.accent_text,
                ))
                .into_any_element(),
        );
    }
    badges
}

/// Shared base styling for a text/symbol action button inside a tiled or floating pane header.
fn pane_header_btn_base(
    id_key: &'static str,
    pane_id: PaneId,
    color: nekoterm_store::Color,
    p: Palette,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id((id_key, pane_id.raw()))
        .px(px(4.0))
        .rounded(px(R_CONTROL))
        .text_size(srem(T_CAPTION))
        .text_color(hsla(color))
        .cursor_pointer()
        .hover(move |s| s.bg(hsla(p.hover)).text_color(hsla(p.text)))
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
}

/// Build the shared Observe toggle button and `⋮` pane-options overflow button for a pane header.
fn pane_header_observe_and_menu_btns(
    id: PaneId,
    kind: PaneHeaderKind,
    observe: bool,
    p: Palette,
    this: &Entity<Root>,
) -> (gpui::AnyElement, gpui::AnyElement) {
    let t_obs = this.clone();
    let t_menu = this.clone();
    let obs_tip = crate::watch_only::button_tip(observe);
    let obs_btn = pane_header_btn_base(
        kind.id("pane-observe-btn", "float-observe-btn"),
        id,
        if observe { p.warn } else { p.text_dim },
        p,
    )
    .when(matches!(kind, PaneHeaderKind::Tiled), |d| {
        // The only button that gives way (the others are `flex_none`, the dot and mark sit in
        // `lead`): it shrinks and ends in "…".
        d.min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
    })
    .tooltip(crate::ui::tooltip::chrome_tooltip(obs_tip, p))
    .on_click(move |_e, window, cx| {
        t_obs.update(cx, |r, cx| {
            if r.focus_state(window, cx).blocks_content() {
                return;
            }
            r.toggle_observe_pane(id, window, cx);
        })
    })
    .child(crate::watch_only::button_label(observe))
    .into_any_element();

    let menu_btn = pane_header_btn_base(
        kind.id("pane-menu-btn", "float-menu-btn"),
        id,
        p.text_dim,
        p,
    )
    .when(matches!(kind, PaneHeaderKind::Tiled), |d| d.flex_none())
    .tooltip(crate::ui::tooltip::chrome_tooltip("Pane options", p))
    .on_click(move |ev, window, cx| {
        t_menu.update(cx, |r, cx| {
            r.open_pane_header_menu(id, ev.position(), window, cx)
        })
    })
    .child("\u{22EE}")
    .into_any_element();

    (obs_btn, menu_btn)
}

/// Build the shared Float (tiled) or Dock (floating) toggle button for a pane header.
fn pane_header_float_btn(
    id: PaneId,
    kind: PaneHeaderKind,
    tip: String,
    p: Palette,
    this: &Entity<Root>,
) -> gpui::AnyElement {
    let t_float = this.clone();
    let btn = pane_header_btn_base(
        kind.id("pane-float-btn", "float-dock-btn"),
        id,
        p.text_dim,
        p,
    )
    .when(matches!(kind, PaneHeaderKind::Tiled), |d| {
        d.flex_none().whitespace_nowrap()
    })
    .tooltip(crate::ui::tooltip::chrome_tooltip(tip, p))
    .on_click(move |_e, window, cx| {
        t_float.update(cx, |r, cx| {
            if r.focus_state(window, cx).blocks_content() {
                return;
            }
            r.toggle_float_pane(id, window, cx);
        })
    });
    match kind {
        PaneHeaderKind::Tiled => btn
            .child(crate::term_menu::FLOAT_BUTTON_LABEL)
            .into_any_element(),
        PaneHeaderKind::Float => btn
            .child(crate::term_menu::DOCK_BUTTON_LABEL)
            .into_any_element(),
    }
}

/// What a root-owned context menu was opened for.
pub(super) enum MenuKind {
    Term,
    Tab,
    Shell {
        plan: crate::shell_picker::ShellMenuPlan,
    },
    Files,
    Toolbar,
    Snap,
    PaneHeader,
    Rail,
}

/// Condition (beyond window deactivation, palette, or modal dialog) under which an open
/// [`ActiveMenu`] becomes stale and must be closed during [`Root::render`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MenuStaleRule {
    /// Only window focus loss, palette, or modal dialog makes the menu stale.
    WindowAndOverlays,
    /// Stale when `pane` is no longer the active pane of the active tab.
    ActivePane(PaneId),
    /// Stale when `pane` is no longer in the active tab.
    PaneInActiveTab(PaneId),
    /// Stale when tab `tab_id` no longer exists.
    TabPresent(u64),
    /// Stale when no tabs remain (tab picker).
    AnyTabPresent,
    /// Stale when the toolbar is hidden (`toolbar_height() == 0.0`).
    ToolbarVisible,
}

/// Snapshot of window/overlay state evaluated against a [`MenuStaleRule`].
#[derive(Clone, Copy, Debug)]
pub(super) struct MenuStaleContext {
    pub(super) window_active: bool,
    pub(super) palette_open: bool,
    pub(super) modals_open: bool,
    pub(super) pane_question_open: bool,
    pub(super) toolbar_editor_open: bool,
    pub(super) toolbar_visible: bool,
}

impl MenuStaleRule {
    pub(super) fn is_stale(
        self,
        ctx: MenuStaleContext,
        pane_is_active: impl FnOnce(PaneId) -> bool,
        pane_in_active_tab: impl FnOnce(PaneId) -> bool,
        tab_exists: impl FnOnce(u64) -> bool,
        has_any_tab: impl FnOnce() -> bool,
    ) -> bool {
        if !ctx.window_active
            || ctx.palette_open
            || ctx.modals_open
            || ctx.pane_question_open
            || ctx.toolbar_editor_open
        {
            return true;
        }
        match self {
            MenuStaleRule::WindowAndOverlays => false,
            MenuStaleRule::ActivePane(pane) => crate::term_menu::menu_is_stale(
                ctx.window_active,
                pane_is_active(pane),
                ctx.palette_open,
                ctx.modals_open,
            ),
            MenuStaleRule::PaneInActiveTab(pane) => !pane_in_active_tab(pane),
            MenuStaleRule::TabPresent(tab_id) => !tab_exists(tab_id),
            MenuStaleRule::AnyTabPresent => !has_any_tab(),
            MenuStaleRule::ToolbarVisible => !ctx.toolbar_visible,
        }
    }
}

/// Whether dismissing or expiring an [`ActiveMenu`] restores keyboard focus to the active pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MenuFocusPolicy {
    /// Restore `Intent::ActivePane` on choose, on dismiss (via `restore_after_dismiss`), and on stale.
    RestoreActivePane,
    /// Restore `Intent::ActivePane` on choose and dismiss, leaving focus intent untouched on stale.
    RestoreActivePaneOnEvent,
    /// Keep current focus intent; just call `sync_focus`.
    KeepFocus,
}

/// Which outside-dismissal timestamp slot to record so a second click on the same button toggles
/// the menu closed instead of immediately reopening (`menu::toggle_click_closed_menu`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MenuDismissSlot {
    None,
    ShellMenu,
    EntryMenu,
}

/// Configuration for opening a root-owned context menu via [`Root::show_context_menu`].
pub(super) struct ContextMenuSpec<'a> {
    pub(super) kind: MenuKind,
    pub(super) stale: MenuStaleRule,
    pub(super) focus: MenuFocusPolicy,
    pub(super) dismiss_slot: MenuDismissSlot,
    /// Parent row label when showing a submenu (prepends a back row and enables Escape/Left back).
    pub(super) parent: Option<&'a str>,
    pub(super) at: gpui::Point<gpui::Pixels>,
    pub(super) items: Vec<crate::ui::menu::MenuItem>,
}

impl<'a> ContextMenuSpec<'a> {
    pub(super) fn new(
        kind: MenuKind,
        stale: MenuStaleRule,
        focus: MenuFocusPolicy,
        at: gpui::Point<gpui::Pixels>,
        items: Vec<crate::ui::menu::MenuItem>,
    ) -> Self {
        Self {
            kind,
            stale,
            focus,
            dismiss_slot: MenuDismissSlot::None,
            parent: None,
            at,
            items,
        }
    }

    pub(super) fn with_dismiss_slot(mut self, slot: MenuDismissSlot) -> Self {
        self.dismiss_slot = slot;
        self
    }

    pub(super) fn with_parent(mut self, parent: Option<&'a str>) -> Self {
        self.parent = parent;
        self
    }
}

/// The one root-owned context menu open at a time (mutually exclusive by construction).
pub(super) struct ActiveMenu {
    pub(super) kind: MenuKind,
    pub(super) stale: MenuStaleRule,
    pub(super) focus: MenuFocusPolicy,
    pub(super) menu: Entity<crate::ui::menu::ContextMenu>,
    _sub: Subscription,
}

impl ActiveMenu {
    fn element(&self) -> gpui::AnyElement {
        self.menu.clone().into_any_element()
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

/// Maximum number of recently closed tabs remembered per window for Undo Close Tab.
const MAX_CLOSED_TABS: usize = 20;

struct GitBranchCache {
    dir: std::path::PathBuf,
    branch: Option<String>,
    fetched_at: Instant,
    in_flight: bool,
}

/// What the slot at the bottom of the window shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BottomDrawer {
    FleetDiff,
    Flight,
}

pub struct Root {
    window_id: gpui::WindowId,
    /// The tabs (layout, active pane id, strip title) and the one map of every pane's state.
    ws: Workspace<PaneState>,
    /// Bounded in-memory per-window stack of recently closed tabs (`Action::ReopenClosedTab`).
    /// Never persists Private tabs (filtered through `session_restore::capture_tab`).
    closed_tabs: std::collections::VecDeque<crate::session_restore::RestoredTab>,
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
    /// Cached global toolbar configuration parsed from `settings`; always updated in lockstep
    /// via `Root::set_settings`.
    toolbar_cfg: Arc<nekoterm_store::toolbar::ToolbarConfig>,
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
    /// The saved places that carry an environment label (`env_source`): a tab to one of them gets
    /// its label whatever door it came in by. Replaced as a whole when the tree loads.
    labelled_places: Arc<crate::env_source::Places>,
    /// Counts replacements of the labelled places: part of what a tab mark is worked out from.
    labelled_places_gen: u64,
    /// The newest read of the places that was started (an older answer is dropped).
    labelled_places_load: u64,
    /// Failed reads of the places in a row (the retry waits longer each time).
    labelled_places_failures: u32,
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
    pub(crate) palette: Palette,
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
    /// The window's content size as the window last reported it (at creation and at each bounds
    /// change, `observe_window_bounds`): an input, never written by `render`. Whether the bottom
    /// dock is drawn is worked out from it and the panel state (`bottom_drawn`) by readers that
    /// have no `Window` at hand (audit 2 H6).
    viewport: gpui::Size<gpui::Pixels>,
    /// The read generation at which the last `ui.bottom_height` write landed, and how many are
    /// in flight: a reload read before it (an older value) does not put the height back.
    bottom_written_gen: Option<u64>,
    bottom_pending_writes: u32,
    ai_panel: Entity<crate::ai_panel::AiPanel>,
    ai_panel_visible: bool,
    widgets_panel: Entity<crate::widgets_panel::WidgetsPanel>,
    widgets_panel_visible: bool,
    status_bar: Entity<crate::status_bar::StatusBarView>,
    /// Cached pure-Rust local Git branch lookup for the bottom status bar (3s TTL, off UI thread).
    git_branch_cache: Option<GitBranchCache>,
    git_branch_gen: u64,
    /// On-demand timer for the optional bottom status bar clock (`ui.status_bar_clock`); `None`
    /// whenever the status bar or clock segment is disabled (zero timers by default).
    status_bar_clock_task: Option<Task<()>>,
    status_bar_clock_hm: Option<(u32, u32)>,
    /// Bounded in-memory MRU history for the Command Palette (never records tabs or Private state).
    palette_mru: crate::palette_view::PaletteMru,
    /// Last transfer badge state drawn on the Files rail icon (`root/left.rs` `rail_el`).
    last_rail_transfer_badge: Cell<RailTransferBadge>,
    #[cfg(all(test, not(windows)))]
    render_count: Cell<usize>,
    fleet_diff_panel: Entity<crate::fleet_diff_panel::FleetDiffPanel>,
    /// The bottom drawer that is open: one slot, so the two are never open together.
    bottom_drawer: Option<BottomDrawer>,
    fleet_diff_height: f32,
    /// The flight recorder drawer. It shares the bottom slot (and its height and keyboard home)
    /// with Fleet Diff.
    flight_panel: Entity<crate::flight_recorder_panel::FlightRecorderPanel>,
    /// Panes that wait for another one to sign in before they reconnect over its connection
    /// (B1-6 panes that dropped together, F4 placeholders of one destination).
    reconnect_waiting: crate::reconnect_group::Waiting<PaneId, String>,
    /// While a waiting placeholder is let go: the pane whose connection a quick connect takes.
    lease_donor: Option<PaneId>,
    /// The "Session" choice of the quick connect being opened. Set and cleared by `connect_quick_text_as`.
    quick_session: Option<crate::resilient::Kind>,
    /// True while a group lets its followers go: a released reconnect never starts a group.
    releasing_group: bool,
    /// Active `tmux -CC` gateways keyed by the gateway pane's `PaneId`.
    tmux_gateways: HashMap<PaneId, tmux::TmuxGatewayState>,
    /// What "Open tmux session as tabs" did per pane (starting, declined).
    tmux_entry: tmux::TmuxEntryTracker,
    /// The window tab last shown for each tmux session, by gateway tab id: what a click on the
    /// session's main-row entry shows. View state, not a copy of tmux's: which tab the person
    /// looked at last is known only here, and every use checks it against the session's windows
    /// as its controller has them now (`tmux_rows::landing`), so an entry left over from a closed
    /// window is never shown.
    tmux_last_window: HashMap<u64, u64>,
    /// Counts the tmux gateways seen (`TmuxGatewayState::attach_seq`).
    tmux_attach_counter: u64,
    /// The second row's height as of the last frame (`tmux_row_seen` changing makes the tiled area
    /// be measured again). Written only by `Root::note_tmux_row_height`.
    tmux_row_seen: f32,
    /// Scroll state of the second tab row (a session with more windows than fit).
    tmux_row_scroll: gpui::ScrollHandle,
    /// What each side shows and how it is split (remembered in the settings).
    panel: crate::left_panel::Docking,
    /// Remote browsers docked in the left panel, one per host (`root/left.rs`).
    docks: Vec<left::Dock>,
    /// Hosts whose docked browser is being opened (a connect, a question), and since when.
    dock_opening: HashMap<files_toggle::HostKey, Instant>,
    /// Docks whose "close this stale Server view" question was asked (once per dock, until it
    /// closes or matches its bookmark again): `files_toggle::stale_dock_step`.
    stale_dock_asked: std::collections::HashSet<files_toggle::HostKey>,
    /// Confirmed SSH terminal-drop uploads waiting for a host's docked browser to be installed.
    pending_drop_uploads: HashMap<files_toggle::HostKey, Vec<left::PendingDropUpload>>,
    /// A bookmark's "Open files" with no tab of that bookmark: the bookmark and since when. The
    /// tab that connects it shows its Server view (`take_pending_files`), then this is cleared.
    files_after_connect: Option<(String, Instant)>,
    /// The Server view was asked for and its browser is not installed yet (the connection waits
    /// for a question): when it is, the keyboard goes into it (`install_dock`).
    focus_dock_for: Option<(files_toggle::HostKey, Instant)>,
    /// Frames the pending request has retried by itself (`left_panel::dock_retry_due`).
    focus_dock_retries: u8,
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
    /// Per pane: the host it first reported and the last look acted on, both kept with the
    /// connection they were learned on (`files_follow::Followed`; the connection is
    /// `SshView::connection_identity`).
    follow: crate::files_follow::Followed<PaneId, crate::ssh_view::ConnectionIdentity>,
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
    /// The panel's state has been set from the app's value (`window_hub::panel`).
    panel_loaded: bool,
    /// The version of the app's panel value this window's copy is of (`Root::panel_follow`).
    panel_seen: u64,
    /// The app's panel value as this window last took or sent it, never with what this window
    /// shows only for now (`Root::for_now`).
    panel_base: crate::left_panel::AppPanel,
    /// What this window shows of the panel value: `panel_base` with this window's views shown
    /// for now and their effects on the memory and the widths on top (the overlay; equal to the
    /// base when there is none). A change of this window is made from it
    /// (`left_panel::AppPanel::rebase`); when no view is shown for now any more the overlay is
    /// committed as a whole, against the base (`Root::send_panel`).
    panel_shown: crate::left_panel::AppPanel,
    /// Sends are held: a change made only for now is under way (`Root::for_now`).
    panel_holding: bool,
    /// What the user did to the sides before this window first read the panel value, done
    /// again on the value read (`Root::panel_or_later`).
    panel_early: Vec<PanelOp>,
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
    /// Connects waiting for the question about a password manager entry (a layout or a restored
    /// session can bring many). One question is open at a time, so a second key press or click
    /// never lands on the question under the one that was answered.
    ext_asks: std::collections::VecDeque<ExternalAsk>,
    /// Set with the next question or answer; back to `Idle` when that is over, whatever came of it.
    ext_ask_step: ExtAskStep,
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
    /// This window's toolbar writes: queued, running, and stored but not yet reloaded
    /// (`Root::commit_toolbar`, `toolbar::ToolbarWrites`).
    toolbar_writes: toolbar::ToolbarWrites,
    /// The customize editor whose Done is being saved.
    toolbar_saving: Option<gpui::EntityId>,
    known_bookmarks: std::collections::HashSet<String>,
    known_quick_commands: std::collections::HashSet<String>,
    /// The one root-owned context menu open at a time (terminal, tab strip, shell picker, files, or toolbar).
    active_menu: Option<ActiveMenu>,
    /// Timestamp + cursor position when `ShellMenu` was dismissed by an outside click, so
    /// clicking the `▾` toggle while open closes it instead of immediately reopening on mouse-up.
    shell_menu_dismissed: Option<(Instant, gpui::Point<gpui::Pixels>)>,
    /// The side toolbar's "More" menu and the Split menu: the mouse-down that closed one, where
    /// and when (a second press on the same button closes it and opens nothing).
    entry_menu_dismissed: Option<(Instant, gpui::Point<gpui::Pixels>)>,
    /// Where the rail's More button and the tab bar's Split button were painted.
    more_btn_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>>,
    split_btn_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>>,
    /// Where the tab bar's menu button was last drawn (the menu opens under it).
    app_btn_bounds: std::rc::Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>>,
    /// Discovered local shells (loaded off the UI thread; never blocks render).
    discovered_shells: Vec<nekoterm_core::shell::ShellProfile>,
    shells_refreshed_at: Option<Instant>,
    shells_discovering: bool,
    shells_gen: u64,
    /// The tab strip's scroll, so the active tab can be brought into view (`reveal_active_tab`).
    tab_scroll: gpui::ScrollHandle,
    /// Dedicated scroll handle for the vertical tab strip so Y scroll never leaks into the
    /// horizontal strip (and vice versa).
    vertical_tab_scroll: gpui::ScrollHandle,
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
    /// The tab shown and the one shown before it (ids), written by `on_shown_tab_changed` when the
    /// shown tab changes: the shown tab dragged over its own area docks beside the one shown
    /// before it (`drag_partner_tab`). Every change of the shown tab goes through the hook (a
    /// select, a close, a move to another window, a dock, a pane moved out, an adopted tab), each
    /// handing it the tab shown before; one naming a tab that is gone is not used by
    /// `pick_partner`.
    shown_tabs_seen: (Option<u64>, Option<u64>),
    quick: Option<(Entity<QuickConnect>, Vec<Subscription>)>,
    toasts: Entity<ToastHost>,
    /// Toasts that carry an "Open folder" action, by toast id (newest last, a few kept).
    folder_toasts: Vec<(u64, std::path::PathBuf)>,
    /// The first-run shell-integration toast while it is on screen: its id and when it came up.
    /// The "shown" flag is stored only when it is resolved (closed, Set up, or run out); a dialog
    /// that opens takes it away without that (`dismiss_shell_hint`) and the checks resume, so the
    /// hint comes back later instead of being lost.
    shell_hint_toast: Option<(u64, Instant)>,
    /// The start-up offer of the last run's crash report (`crash_report`): the toast showing it.
    /// Its x dismisses it for this start only; its Report button opens the problem report.
    crash_toast: Option<u64>,
    /// The open "Quit NekoTerm?" / "Close this window?" question (its modal id): a second close
    /// click in the same turn asks nothing new while it is up (`question_already_open`).
    close_question: Option<u64>,
    /// The lasting entries (lasting_status) this window shows as toasts: kind -> (version, toast id).
    lasting_shown: HashMap<crate::lasting_status::Kind, (u64, u64)>,
    /// Tabs that started in the home folder because their start folder was not used. Kept until the
    /// person closes the toast or the tab goes.
    start_notes: Vec<StartNote>,
    /// The one sticky toast that says so in this window (while it is the one in use), and its text.
    start_toast: Option<(u64, String)>,
    /// Re-checks whether the folder checks are still stuck, while the lasting entry says so.
    stuck_poll: Option<Task<()>>,
    /// Tests: every toast this root pushed, in order (the toast queue merges identical texts, so
    /// its length does not count pushes).
    #[cfg(all(test, not(windows)))]
    toast_log: Vec<String>,
    /// Per pane, when the last "clipboard set" and "clipboard write blocked" toasts were shown.
    clip_set_toasts: crate::osc52::PaneGate<PaneId>,
    clip_blocked_toasts: crate::osc52::PaneGate<PaneId>,
    pending: PendingQueue,
    /// The in-memory profile is in use: nothing is saved (a banner says so).
    temporary: bool,
    /// The profile was used before this start (settings or bookmarks existed): with an older
    /// stored version, or none, this decides whether the What's new tab opens (`whats_new`).
    profile_existed: bool,
    /// Tabs saved before an in-app update restart, taken from `Opened`.
    pending_restore: (Option<std::path::PathBuf>, crate::update::restore::Taken),
    /// The window's tabs the Files Prod locks were last derived from (`files_lock_tabs`):
    /// written only by `sync_files_prod_locks`, compared after every change of this window
    /// (`observe_self`), so a tab closing, leaving, arriving, renamed or moved re-derives them.
    files_lock_seen: Vec<FilesLockTab>,
    /// Cached saved layouts for the `+` new-tab menu and startup layout lookup.
    layouts: Vec<nekoterm_store::layouts::SavedLayout>,
    /// True once `open_initial` has run so debounced session saves never overwrite startup state
    /// before it is read.
    startup_restored: bool,
    /// The first start-up window's own work, which needs the store (`StartWork`).
    start_work: StartWork,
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
    /// Last observed effective high-contrast state (used to refresh palette & panes when the OS
    /// high-contrast setting flips while a window is inactive).
    last_high_contrast: bool,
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
    // Handed to the first window that syncs its lasting entries (no window takes results yet).
    crate::lasting_status::startup_ledger_write(crate::lasting_status::ledger_write(
        store.mark_interrupted_transfers(),
    ));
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

/// The shell-integration hint is on screen in a window of this process (the stored flag may not
/// have landed yet, and it is only stored once the hint is resolved).
static SHELL_HINT_SHOWN_HERE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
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

/// The placeholders whose count of waiting placeholders is out of date, with the right count.
type StaleReconnectCounts = (Vec<Entity<NoticeView>>, usize);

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
        let init_chrome_scale = crate::ui::scale::chrome_scale(&settings);
        window.set_rem_size(px(crate::ui::scale::BASE_REM * init_chrome_scale));
        let init_tab_h = scaled_px(TAB_BAR_HEIGHT, init_chrome_scale);
        if crate::window_hub::window_count(cx) == 0 || window.is_window_active() {
            let vp = window.viewport_size();
            cx.set_global(ContentArea(gpui::size(
                vp.width - px(DEFAULT_SIDEBAR_WIDTH),
                vp.height - px(init_tab_h),
            )));
        }
        // The window's close button closes only this window (or asks to quit if it is the last).
        let weak = cx.weak_entity();
        // Not run here: this is called from inside the window system's close handler (see
        // `window_hub::after_platform_callback`).
        window.on_window_should_close(cx, move |window, cx| {
            let handle = window.window_handle();
            let weak = weak.clone();
            crate::window_hub::after_platform_callback(cx, move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = weak.update(cx, |r, cx| r.request_close_window(window, cx));
                });
            });
            false
        });

        let sidebar = cx.new(|cx| Sidebar::new(window, cx));
        let ai_panel = cx.new(|cx| crate::ai_panel::AiPanel::new(window, cx));
        let me = cx.weak_entity();
        let fleet_source: crate::widgets_panel::FleetSource =
            std::rc::Rc::new(move |app| me.read_with(app, |r, app| r.fleet_summary(app)).ok());
        let widgets_panel =
            cx.new(|cx| crate::widgets_panel::WidgetsPanel::new(window, fleet_source, cx));
        let root_entity = cx.entity();
        let status_bar = cx.new(|cx| crate::status_bar::StatusBarView::new(&root_entity, cx));
        let quick_drawer = cx.new(|cx| crate::quick_drawer::QuickDrawer::new(window, cx));
        let toasts = cx.new(|_| ToastHost::new(palette));
        if crate::window_hub::window_count(cx) == 0 || window.is_window_active() {
            cx.set_global(app::ToastHostGlobal(toasts.downgrade()));
        }
        let window_id = window.window_handle().window_id();
        let fleet_diff_panel =
            cx.new(|cx| crate::fleet_diff_panel::FleetDiffPanel::new(window_id, cx));
        let flight_panel = cx.new(crate::flight_recorder_panel::FlightRecorderPanel::new);
        // The window's gate goes with it (ui/focus.rs `WindowGates`).
        cx.on_release(move |root: &mut Root, cx| {
            crate::ui::focus::WindowGates::forget(window_id, cx);
            // Safety net: if a window drops without `begin_window_shutdown`, fail closed any
            // MCP approval modals it hosted and invalidate session grants for its panes.
            let mcp_approvals: Vec<u64> = root
                .modals
                .iter()
                .filter_map(|m| match m.role {
                    ModalRole::McpApproval(aid) => Some(aid),
                    _ => None,
                })
                .collect();
            let panes_to_clear: Vec<(u64, Option<String>)> = root
                .ws
                .panes()
                .map(|(id, ps)| (id.raw(), ps.live_bookmark_id(cx).map(str::to_string)))
                .collect();
            if !mcp_approvals.is_empty() || !panes_to_clear.is_empty() {
                cx.defer(move |cx| {
                    for aid in mcp_approvals {
                        crate::mcp_bridge::on_approval_modal_closed(aid, false, cx);
                    }
                    for (pid, bm) in panes_to_clear {
                        crate::mcp_bridge::on_pane_closed(pid, bm.as_deref(), cx);
                    }
                });
            }
            // The window goes with its Settings dialog: a download it was running stops, and the
            // pictures it finished are announced to the other windows.
            if root.modals.iter().any(|m| modal_download_running(m, cx)) {
                cx.defer(|cx| crate::window_hub::broadcast_picture_files_changed(None, cx));
            }
        })
        .detach();
        let toolbar_cfg = Arc::new(nekoterm_store::toolbar::load_from_settings(&settings));
        let initial_hc = crate::readable::high_contrast_effective(
            &settings,
            nekoterm_core::platform::high_contrast(),
        );
        let mut root = Root {
            window_id,
            ws: Workspace::default(),
            closed_tabs: std::collections::VecDeque::new(),
            quick_saves: crate::quick_save::Tracker::default(),
            external: external::ExternalQueue::default(),
            only_dir_initial: false,
            phase: Phase::Opening,
            initial: None,
            settings,
            toolbar_cfg,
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
            // What the windows already read: a window that opens, or a tab that moves in, is
            // marked and shielded at once.
            labelled_places: cx
                .try_global::<crate::env_source::Shared>()
                .map(|s| s.0.clone())
                .unwrap_or_default(),
            labelled_places_failures: 0,
            labelled_places_gen: 0,
            labelled_places_load: 0,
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
            viewport: window.viewport_size(),
            bottom_written_gen: None,
            bottom_pending_writes: 0,
            ai_panel: ai_panel.clone(),
            ai_panel_visible: false,
            widgets_panel: widgets_panel.clone(),
            widgets_panel_visible: false,
            status_bar,
            git_branch_cache: None,
            git_branch_gen: 0,
            status_bar_clock_task: None,
            status_bar_clock_hm: None,
            palette_mru: crate::palette_view::PaletteMru::default(),
            last_rail_transfer_badge: Cell::new(RailTransferBadge::default()),
            #[cfg(all(test, not(windows)))]
            render_count: Cell::new(0),
            fleet_diff_panel: fleet_diff_panel.clone(),
            bottom_drawer: None,
            fleet_diff_height: crate::fleet_diff_panel::DEFAULT_HEIGHT,
            flight_panel: flight_panel.clone(),
            reconnect_waiting: Default::default(),
            lease_donor: None,
            quick_session: None,
            releasing_group: false,
            tmux_gateways: HashMap::new(),
            tmux_entry: tmux::TmuxEntryTracker::default(),
            tmux_last_window: HashMap::new(),
            tmux_attach_counter: 0,
            tmux_row_seen: 0.0,
            tmux_row_scroll: gpui::ScrollHandle::new(),
            panel: Default::default(),
            docks: Vec::new(),
            dock_opening: HashMap::new(),
            stale_dock_asked: Default::default(),
            pending_drop_uploads: HashMap::new(),
            files_after_connect: None,
            focus_dock_for: None,
            focus_dock_retries: 0,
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
            follow: Default::default(),
            places: Default::default(),
            local: None,
            left_stack: Rc::new(Cell::new(None)),
            files_stack: Rc::new(Cell::new(None)),
            right_stack: Rc::new(Cell::new(None)),
            bottom_stack: Rc::new(Cell::new(None)),
            files_active: Default::default(),
            prefer_bookmarks: false,
            panel_loaded: false,
            panel_seen: 0,
            panel_base: Default::default(),
            panel_shown: Default::default(),
            panel_holding: false,
            panel_early: Vec::new(),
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
            ext_asks: std::collections::VecDeque::new(),
            ext_ask_step: ExtAskStep::Idle,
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
            toolbar_writes: Default::default(),
            toolbar_saving: None,
            known_bookmarks: std::collections::HashSet::new(),
            known_quick_commands: std::collections::HashSet::new(),
            active_menu: None,
            shell_menu_dismissed: None,
            entry_menu_dismissed: None,
            more_btn_bounds: Default::default(),
            split_btn_bounds: Default::default(),
            app_btn_bounds: Default::default(),
            discovered_shells: Vec::new(),
            shells_refreshed_at: None,
            shells_discovering: false,
            shells_gen: 0,
            tab_scroll: gpui::ScrollHandle::new(),
            vertical_tab_scroll: gpui::ScrollHandle::new(),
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
            shown_tabs_seen: (None, None),
            quick: None,
            toasts,
            #[cfg(all(test, not(windows)))]
            toast_log: Vec::new(),
            folder_toasts: Vec::new(),
            shell_hint_toast: None,
            crash_toast: None,
            close_question: None,
            lasting_shown: HashMap::new(),
            start_notes: Vec::new(),
            start_toast: None,
            stuck_poll: None,
            pending: PendingQueue::default(),
            clip_set_toasts: crate::osc52::PaneGate::new(crate::osc52::SET_TOAST_GAP),
            clip_blocked_toasts: crate::osc52::PaneGate::new(crate::osc52::BLOCKED_TOAST_GAP),
            temporary: false,
            profile_existed: false,
            pending_restore: (None, crate::update::restore::Taken::NoFile),
            files_lock_seen: Vec::new(),
            layouts: Vec::new(),
            startup_restored: false,
            start_work: StartWork::Settled,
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
            last_high_contrast: initial_hc,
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
        root.sync_status_bar_clock(cx);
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
                        this.reload_places(cx);
                        this.sync_prod_firewalls(cx);
                        this.sync_files_prod_locks(cx);
                        this.check_broadcast_prod_mix(cx);
                        this.quick_offers_recheck(cx);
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
                    // Used: resolved for good, before the dialog opens (which would take the
                    // toast back and ask for it again).
                    this.shell_hint_resolved(cx);
                    this.open_dialog(DialogKind::ShellSetup, window, cx);
                }
                crate::ui::toast::ToastEvent::Action { id, .. }
                    if this.crash_toast == Some(*id) =>
                {
                    // The report is opened: the toast is done (its Closed event follows).
                    this.crash_toast = None;
                    this.open_dialog(DialogKind::ReportProblem, window, cx);
                }
                crate::ui::toast::ToastEvent::Closed { id } => {
                    // The x only dismisses the offer for this start: the report stays, and is
                    // offered again at the next one until the problem report dialog has shown it.
                    if this.crash_toast == Some(*id) {
                        this.crash_toast = None;
                    }
                    if this.shell_hint_toast.is_some_and(|(t, _)| t == *id) {
                        this.shell_hint_resolved(cx);
                    }
                    this.lasting_closed(*id, cx)
                }
                crate::ui::toast::ToastEvent::Action { id, .. }
                    if this.folder_toasts.iter().any(|(i, _)| i == id) =>
                {
                    if let Some(pos) = this.folder_toasts.iter().position(|(i, _)| i == id) {
                        let (_, dir) = this.folder_toasts.remove(pos);
                        this.open_folder_in_manager(dir, cx);
                    }
                }
                _ => {}
            },
        ));
        root._subs
            .push(cx.observe_global::<crate::sync_auto::SyncAutoGlobal>(|_this, cx| cx.notify()));
        root._subs.push(
            cx.observe_global::<crate::lasting_status::Tick>(|this, cx| {
                this.sync_lasting_status(cx)
            }),
        );
        // One place for every change of the window's tabs (close, leave, arrive, rename, a pane
        // moved between tabs): each ends in a notify of the root, and the Files Prod locks are
        // derived again when the tabs they depend on differ (audit 2 K8).
        root._subs.push(cx.observe_self(|this, cx| {
            if !this.files_lock_matches(cx) {
                this.sync_files_prod_locks(cx);
            }
        }));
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
            &flight_panel,
            window,
            |this, _p, ev: &crate::flight_recorder_panel::FlightPanelEvent, window, cx| {
                this.on_flight_panel_event(ev.clone(), window, cx)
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
                this.viewport = window.viewport_size();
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
                crate::window_hub::save_main_bounds_debounced(root.window_id, captured, cx);
                // The window's place is in the session snapshot too (J1).
                root.schedule_session_save(cx);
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

    /// A dialog is opening: the shell-integration hint (if it is still up) goes away instead of
    /// covering the dialog's title and first field. It is not marked as shown: the checks go on
    /// (`shell_hint_check` keeps polling) and it comes back when nothing is in the way.
    fn dismiss_shell_hint(&mut self, cx: &mut Context<Self>) {
        if let Some((id, _)) = self.shell_hint_toast.take() {
            self.toasts.update(cx, |t, cx| t.dismiss(id, cx));
            SHELL_HINT_SHOWN_HERE.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// The hint was seen to its end (closed, used, or ran out): store that it was shown.
    fn shell_hint_resolved(&mut self, cx: &mut Context<Self>) {
        self.shell_hint_toast = None;
        app::with_store(
            cx,
            |s| {
                s.store()
                    .update_settings(crate::shell_hint::mark_shown)
                    .is_ok()
            },
            |r, done, cx| {
                if done == Some(true) {
                    crate::shell_hint::mark_shown(std::sync::Arc::make_mut(&mut r.settings));
                    crate::window_hub::update_settings_optimistic(r.settings.clone(), cx);
                }
            },
        );
    }

    /// One check of the shell integration hint; false when no more checks are needed.
    fn shell_hint_check(
        &mut self,
        candidate: &mut Option<PaneId>,
        checks: &mut u32,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::shell_hint::{Gate, Look, Step};
        use std::sync::atomic::Ordering;
        // The toast is up: wait for it to be closed (the event stores the flag) or to run out.
        if let Some((_, at)) = self.shell_hint_toast {
            if crate::shell_hint::toast_over(at, Instant::now()) {
                self.shell_hint_resolved(cx);
                return false;
            }
            return true;
        }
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
        let already = crate::shell_hint::shown(&self.settings)
            || SHELL_HINT_SHOWN_HERE.load(Ordering::SeqCst);
        match crate::shell_hint::step(already, self.temporary, gate, *candidate, active) {
            Step::Stop => false,
            Step::Wait { candidate: c } => {
                *candidate = c;
                true
            }
            Step::Show => {
                if SHELL_HINT_SHOWN_HERE.swap(true, Ordering::SeqCst) {
                    return false;
                }
                let id = self.toasts.update(cx, |t, cx| {
                    t.push_with_action_lasting(
                        ToastLevel::Info,
                        crate::shell_hint::TEXT.into(),
                        crate::shell_hint::ACTION.into(),
                        crate::shell_hint::SHOWN_FOR,
                        cx,
                    )
                });
                self.shell_hint_toast = Some((id, Instant::now()));
                // Keep checking: the toast may be taken back by a dialog, or run out.
                true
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
                        Ok(mut start) => {
                            // Its address, as a quick connect's: a split goes to the same host. With
                            // `-i` only a split may use it (it takes the keys along).
                            let mut address = crate::ssh_view::address_of_args(&args);
                            if !args.identity_files.is_empty() {
                                start.keyed_address = address.take();
                            }
                            let new = self.open_ssh_at(
                                start,
                                SavedSecrets::default(),
                                Layers::default(),
                                None,
                                Placement::NewTab,
                                window,
                                cx,
                            );
                            if let Some(p) = new.and_then(|id| self.ws.pane_mut(id)) {
                                p.quick_text = address;
                            }
                        }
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
        self.toolbar_store_gone();
        self.open_initial(window, cx);
        self.pump_external(window, cx);
        // The edit folders do not need the store: earlier runs' unsent edits are still swept.
        self.start_edit_sweep(cx);
        self.start_crash_offer(cx);
        self.show_stashed_sweep_toast(cx);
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
        self.relist_open_discovery(cx);
    }

    pub(crate) fn on_runtime_store_ready(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_runtime_store_ready(window, cx);
        self.open_initial(window, cx);
        // The start-up work of a window that opened before the store did (`StartWork`).
        if let Some((kind, at)) = self.run_start_work(true, window, cx) {
            self.open_notice_tab_at(kind, at, window, cx);
        }
        self.pump_external(window, cx);
        self.finish_deferred_only_dir_fallback(window, cx);
        self.start_edit_sweep(cx);
        self.start_crash_offer(cx);
        self.show_stashed_sweep_toast(cx);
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
                // The settings are as held: a read asked for after a write of the app-wide state
                // (the panel's, a folder change) still tells its owner the write is on disk, and
                // one the panel's hub refused before (a write was in flight) is offered again.
                self.sidebar
                    .update(cx, |s, cx| s.on_settings(&settings, generation, cx));
                self.panel_reads(&settings, generation, window, cx);
                crate::mark_cache::assign_profiles(
                    &mut self.profiles,
                    &mut self.look_gen,
                    profiles,
                );
                cx.notify();
            }
            // A toolbar this window stored is shown until a reload carrying it lands (this one,
            // when it was read after the write or holds the same toolbar).
            if self.toolbar_reload_landed(generation) {
                self.measured.set(None);
                self.apply_sizes(window, cx);
                cx.notify();
            }
        }
        if let Some(change) = profile_change {
            self.on_profile_change(change, window, cx);
        }
    }

    /// At quit: this window's folder changes not on disk yet are written now.
    pub(crate) fn flush_folders_now(&mut self, cx: &mut Context<Self>) {
        self.sidebar.update(cx, |s, cx| s.flush_folders_now(cx));
    }

    pub(crate) fn on_bookmarks_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_ledger_resumes.clear_all_bookmarks();
        self.sidebar.update(cx, |s, cx| s.reload(cx));
        self.quick_drawer.update(cx, |q, cx| q.reload(cx));
        self.reload_settings_quick_commands(cx);
        self.reload_layouts(cx);
        self.reload_all_files_pins(cx);
        self.revalidate_offers(cx);
        self.refresh_tints(window, cx);
        self.retire_outdated_docks(window, cx);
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

    /// List again in an open host discovery dialog whose listing used other settings than the ones
    /// in force now (it was opened before the store was ready and listed with the defaults).
    fn relist_open_discovery(&self, cx: &mut Context<Self>) {
        for m in &self.modals {
            if let Ok(d) = m
                .view
                .clone()
                .downcast::<crate::host_discovery_ui::HostDiscoveryDialog>()
            {
                d.update(cx, |d, cx| d.relist_if_settings_changed(cx));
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

    /// The files of the background pack were written or deleted: pictures cached for them load
    /// again now. Returns whether anything was reset.
    pub(crate) fn on_picture_files_changed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let dir = crate::bg_pack::pack_dir();
        let (changed, old) = self
            .bg_cache
            .invalidate_where(|p| dir.as_deref().is_some_and(|d| p.starts_with(d)));
        for i in old {
            let _ = window.drop_image(i);
        }
        if changed {
            self.apply_to_panes(window, cx);
        }
        for m in &self.modals {
            if m.role == ModalRole::Settings
                && let Ok(d) = m
                    .view
                    .clone()
                    .downcast::<crate::settings_ui::SettingsDialog>()
            {
                d.update(cx, |d, cx| d.invalidate_bg_preview(cx));
            }
        }
        changed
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
        self.start_work = StartWork::Waiting { asked };
        let notice = self.run_start_work(false, window, cx).map(|(kind, _)| kind);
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
        if let Some(kind) = notice {
            self.open_notice_tab(kind, window, cx);
        }
        self.startup_restored = true;
    }

    /// The first start-up window's work (`StartWork`), when the store is open and only once:
    /// restores update-restart tabs and the last session, and returns the notice tab to open
    /// (What's new, else Welcome). Nothing while the store is not open: it stays waiting.
    fn run_start_work(
        &mut self,
        late: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(NoticeKind, Placement)> {
        let asked = self.start_work.take_when_ready(self.services_ready())?;
        // Only one window does it: the oldest live window still waiting for it
        // (`window_hub::gets_start_work`).
        let restore = crate::window_hub::take_startup_restore_for(self.window_id, cx)?;
        self.pending_restore = restore;
        let session_write_failed = self.report_session_write_failure(cx);
        // Work that comes `late` (the store opened after the window) into a window that already
        // has a tab goes in behind it: the user may be typing there (audit 2 G8 review). At the
        // window's opening nobody is typing yet, and the notice is the tab in front.
        let at = if late && !self.ws.is_empty() {
            Placement::NewTabBehind
        } else {
            Placement::NewTab
        };
        let reopened_update = self.reopen_after_update(at, asked, session_write_failed, window, cx);
        // Opt-in startup restore (D3): runs only on the first startup window when no CLI target
        // and no update-restore tabs opened (and no default tab yet: a store that opened late
        // finds the window's default tab already there, and adds nothing to it).
        if self.ws.is_empty() && !asked && !reopened_update {
            self.restore_on_startup(window, cx);
        }
        if let Some(w) = self.whats_new_for_start(cx) {
            return Some((NoticeKind::WhatsNew(w), at));
        }
        self.welcome_for_start(asked, reopened_update, cx)
            .then_some((NoticeKind::Welcome, at))
    }

    /// The last quit could not write the session file (`session.write_failed`): say so until the
    /// person closes it, then clear the record. Not for a temporary profile, which writes nothing and reads nothing.
    /// True when a record that makes the session file on disk not this quit's was there (a failed layout
    /// write leaves the file as it was written, so it does not count).
    fn report_session_write_failure(&mut self, cx: &mut Context<Self>) -> bool {
        if self.temporary || app::is_temporary(cx) {
            return false;
        }
        let Some(shown) = crate::session_restore::write_failed_record(&self.settings.extra) else {
            return false;
        };
        // A lasting entry, not a toast of a few seconds: the record stays until the person closes it
        // (lasting_closed), and shows in the window they are in.
        let text = crate::session_restore::write_failed_notice(&shown);
        let blocks = crate::session_restore::record_blocks_restore(&shown);
        let news = crate::lasting_status::with_entries(cx, |e| {
            e.raise(crate::lasting_status::Kind::QuitFailure, &text, Some(shown))
        });
        if news {
            crate::lasting_status::changed(cx);
        }
        blocks
    }

    /// Is this window's start-up work still waiting for the store (`StartWork`)?
    pub(crate) fn start_work_waiting(&self) -> bool {
        matches!(self.start_work, StartWork::Waiting { .. })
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
    ///
    /// Which file the start restores from is `session_restore::plan_start`: with "Restore last
    /// session" on (and this quit's session file good), the session file reopens every window,
    /// split and folder, and the update file adds only the tabs the session lacks; otherwise the
    /// update file's tabs open in this window. Returns `true` if this start opened tabs from
    /// either file (the usual startup restore then does not run).
    fn reopen_after_update(
        &mut self,
        at: Placement,
        asked: bool,
        session_write_failed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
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
        // The quit before the installer recorded whether it saved the tabs: a failed write, or a
        // file that is not there now, is said, not left as "nothing to reopen".
        let expected = crate::update::state::restart_file_expected(
            self.settings.extra.get(crate::update::KEY_PENDING),
            crate::update::this_exe().as_deref(),
            cfg!(windows),
            crate::update::now_secs(),
        );
        // The session file, when it is what this start restores: it brings the tabs back, so the
        // restart file's own failures lose nothing and are not reported as lost tabs.
        let data_dir = nekoterm_store::default_data_dir().ok();
        let mut facts = crate::session_restore::StartFacts {
            mode: crate::layouts_ui::StartupRestoreMode::from_settings(&self.settings),
            cli_asked: asked,
            window_empty: self.ws.is_empty(),
            session_write_failed,
            session_current: true,
        };
        // A session file older than this quit's restart file is an earlier quit's.
        if let (Taken::Found(s), Some(dir)) = (&taken, &data_dir)
            && let Some(modified) = crate::session_restore::file_modified_secs(dir)
        {
            facts.session_current =
                crate::session_restore::session_file_is_current(modified, s.created());
        }
        let (session, session_left_out) = match (&data_dir, facts.wants_session()) {
            (Some(d), true) => crate::session_restore::read_counted(d),
            _ => Default::default(),
        };
        let session_restores =
            crate::session_restore::session_will_restore(&facts, session.as_ref());
        if let Some(msg) = restore::restart_report(&expected, &taken)
            && !session_restores
        {
            self.toast(ToastLevel::Warning, msg, cx);
        }
        if expected != restore::RestartFile::NotWanted {
            // Said once: the field leaves the row now, whatever else keeps the row (it goes with
            // the update controller's own check of the row).
            app::with_store(
                cx,
                |s| {
                    if let Err(e) = s.store().update_settings(|st| {
                        crate::update::state::clear_restart_file(
                            &mut st.extra,
                            crate::update::KEY_PENDING,
                            crate::update::this_exe().as_deref(),
                            cfg!(windows),
                            crate::update::now_secs(),
                        );
                    }) {
                        eprintln!("nekoterm: could not clear the restart-file note: {e}");
                    }
                },
                |_, _, _| {},
            );
        }
        let read = match taken {
            Taken::NoFile => return false,
            Taken::Rejected(why) => {
                eprintln!(
                    "nekoterm: update: the saved tabs from before a restart were ignored ({why:?})"
                );
                if self.settings.reopen_tabs_after_update && !session_restores {
                    self.toast(
                        ToastLevel::Info,
                        format!(
                            "Tabs from before the update were not reopened: {}.",
                            why.message()
                        ),
                        cx,
                    );
                }
                return false;
            }
            Taken::Found(s) => Ok(*s),
        };
        if self.settings.reopen_tabs_after_update
            && let Ok(s) = &read
            && let Some(msg) = restore::left_out_message(s.left_out(), s.left_out_titles())
        {
            self.toast(ToastLevel::Info, msg, cx);
        }
        let tabs = restore::decide(read, self.settings.reopen_tabs_after_update);
        let plan = crate::session_restore::plan_start(&facts, tabs, session);
        let mut at = at;
        if let Some(snapshot) = plan.session {
            eprintln!("nekoterm: update: reopening the last session after the update");
            if let Some(msg) = session_left_out.message() {
                self.toast(ToastLevel::Info, msg, cx);
            }
            self.restore_session_snapshot(snapshot, window, cx);
            // The tabs the session lacks go in behind it: its active tab stays in front.
            at = Placement::NewTabBehind;
        } else if plan.update_tabs.is_empty() {
            return false;
        }
        let tabs = plan.update_tabs;
        if !tabs.is_empty() {
            eprintln!(
                "nekoterm: update: reopening {} tab(s) after the update",
                tabs.len()
            );
        }
        for rec in tabs {
            match rec.kind {
                TabKind::Local => {
                    let before = self.ws.tabs.len();
                    self.new_local_at(
                        None,
                        None,
                        Layers::default(),
                        None,
                        None,
                        None,
                        at,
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
                    let pane = self.open_notice_tab_at(kind, at, window, cx);
                    if let (Some(n), Some(pane)) = (name, pane) {
                        self.name_tab_of_pane(pane, &n, window, cx);
                    }
                }
                _ => {
                    // The Reconnect tab carries the name; it moves to the tab that replaces it.
                    let name = rec.name.clone();
                    let pane = self.open_notice_tab_at(NoticeKind::Reconnect(rec), at, window, cx);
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
            opened_from: OpenedFrom::new(None),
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
            flight: Default::default(),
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
                    ViewEvent::OpenFileLink(f) => {
                        this.open_terminal_file_link(id, f.clone(), window, cx)
                    }
                    ViewEvent::Bell => {}
                    ViewEvent::Restarted => this.on_flight_link(id, true, cx),
                    // A local shell has no link.
                    ViewEvent::Link(_) => {}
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
                        this.on_flight_link(id, false, cx);
                        let closed_bm = this.mcp_resolved_bookmark_id(id, cx);
                        this.on_tmux_gateway_disconnected(id, end, window, cx);
                        crate::mcp_bridge::on_pane_closed(id.raw(), closed_bm.as_deref(), cx);
                        let was_private = this.ws.pane(id).is_some_and(|p| p.private);
                        crate::window_hub::fleet_pane_ended(
                            Some(this.window_id),
                            id,
                            was_private,
                            cx,
                        );
                        this.broadcast_reconcile(true, cx);
                        this.apply_sizes(window, cx);
                        cx.notify();
                    }
                    ViewEvent::Activity { bell } => this.pane_activity(id, *bell, cx),
                    ViewEvent::TriggerAlert(n, more) => {
                        this.trigger_alert(id, n.clone(), *more, window, cx)
                    }
                    ViewEvent::Notification { title, body } => {
                        this.pane_notification(id, title, body, window, cx)
                    }
                    ViewEvent::SearchAllTabs { query, opts } => {
                        this.open_search_all_tabs(query.clone(), *opts, window, cx)
                    }
                    ViewEvent::ClipboardWrite(text) => {
                        this.pane_clipboard_write(id, text.clone(), window, cx)
                    }
                    ViewEvent::ClipboardDropped(text) => {
                        this.pane_clipboard_dropped(id, text.clone(), window, cx)
                    }
                    ViewEvent::ScrollChanged | ViewEvent::GridResized | ViewEvent::ModeChanged => {
                        if this.ws.is_active(id) && this.status_bar_visible() {
                            if matches!(ev, ViewEvent::ModeChanged) {
                                this.maybe_refresh_git_branch(true, cx);
                            }
                            this.notify_status_bar(cx);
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
                    ViewEvent::FlightMark {
                        session_token,
                        mark,
                    } => this.on_flight_mark(id, *session_token, mark.clone(), cx),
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
                    SshEvent::OpenPlain(start) => {
                        this.open_plain_ssh((**start).clone(), window, cx)
                    }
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
                    SshEvent::ConnectFailed => {
                        let key = v.read(cx).group_key();
                        this.leader_gone(id, Some(&key), cx);
                    }
                    SshEvent::Established => {
                        this.on_flight_link(id, true, cx);
                        this.release_reconnect_group(id, window, cx);
                        this.sync_pane_visibility(cx);
                        this.quick_established(id, cx);
                        this.sync_prod_firewalls(cx);
                        this.sync_files_prod_locks(cx);
                        cx.notify();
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
                    SshEvent::ReconnectRequested { auto, plain } => {
                        if *plain {
                            this.connect_pane_plain(id, window, cx)
                        } else {
                            this.connect_pane_again(id, *auto, window, cx)
                        }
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
                    SshEvent::TriggerAlert(n, more) => {
                        this.trigger_alert(id, n.clone(), *more, window, cx)
                    }
                    SshEvent::Notification { title, body } => {
                        this.pane_notification(id, title, body, window, cx)
                    }
                    SshEvent::SearchAllTabs { query, opts } => {
                        this.open_search_all_tabs(query.clone(), *opts, window, cx)
                    }
                    SshEvent::ClipboardWrite(text) => {
                        this.pane_clipboard_write(id, text.clone(), window, cx)
                    }
                    SshEvent::ClipboardDropped(text) => {
                        this.pane_clipboard_dropped(id, text.clone(), window, cx)
                    }
                    SshEvent::ScrollChanged | SshEvent::GridResized | SshEvent::ModeChanged => {
                        if this.ws.is_active(id) && this.status_bar_visible() {
                            this.notify_status_bar(cx);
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
                    SshEvent::FilesCopyToServer(req) => {
                        this.open_server_copy_dialog(req.clone(), window, cx);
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
                    SshEvent::FlightMark {
                        session_token,
                        mark,
                    } => this.on_flight_mark(id, *session_token, mark.clone(), cx),
                    SshEvent::FlightFile(r) => this.on_flight_file(id, (**r).clone(), cx),
                    SshEvent::Tmux(msg) => this.on_tmux_adapter_msg(id, msg.clone(), window, cx),
                    SshEvent::Disconnected => {
                        this.on_flight_link(id, false, cx);
                        let key = v.read(cx).group_key();
                        let closed_bm = this.mcp_resolved_bookmark_id(id, cx);
                        this.leader_gone(id, Some(&key), cx);
                        this.on_tmux_gateway_disconnected(
                            id,
                            &crate::session::SessionEnd::Lost("SSH session disconnected".into()),
                            window,
                            cx,
                        );
                        crate::mcp_bridge::on_pane_closed(id.raw(), closed_bm.as_deref(), cx);
                        let was_private = this.ws.pane(id).is_some_and(|p| p.private);
                        crate::window_hub::fleet_pane_ended(
                            Some(this.window_id),
                            id,
                            was_private,
                            cx,
                        );
                        this.broadcast_reconcile(true, cx);
                        this.apply_sizes(window, cx);
                        cx.notify();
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
                        this.on_flight_link(id, true, cx);
                        this.sync_pane_visibility(cx);
                        this.quick_established(id, cx);
                        this.sync_prod_firewalls(cx);
                        cx.notify();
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
                    StreamEvent::TriggerAlert(n, more) => {
                        this.trigger_alert(id, n.clone(), *more, window, cx)
                    }
                    StreamEvent::Notification { title, body } => {
                        this.pane_notification(id, title, body, window, cx)
                    }
                    StreamEvent::SearchAllTabs { query, opts } => {
                        this.open_search_all_tabs(query.clone(), *opts, window, cx)
                    }
                    StreamEvent::ClipboardWrite(text) => {
                        this.pane_clipboard_write(id, text.clone(), window, cx)
                    }
                    StreamEvent::ClipboardDropped(text) => {
                        this.pane_clipboard_dropped(id, text.clone(), window, cx)
                    }
                    StreamEvent::ScrollChanged
                    | StreamEvent::GridResized
                    | StreamEvent::ModeChanged
                    | StreamEvent::CountersChanged => {
                        if this.ws.is_active(id) && this.status_bar_visible() {
                            this.notify_status_bar(cx);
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
                    StreamEvent::FlightMark {
                        session_token,
                        mark,
                    } => this.on_flight_mark(id, *session_token, mark.clone(), cx),
                    StreamEvent::Disconnected => {
                        this.on_flight_link(id, false, cx);
                        let closed_bm = this.mcp_resolved_bookmark_id(id, cx);
                        crate::mcp_bridge::on_pane_closed(id.raw(), closed_bm.as_deref(), cx);
                        let was_private = this.ws.pane(id).is_some_and(|p| p.private);
                        crate::window_hub::fleet_pane_ended(
                            Some(this.window_id),
                            id,
                            was_private,
                            cx,
                        );
                        this.broadcast_reconcile(true, cx);
                        this.apply_sizes(window, cx);
                        cx.notify();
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
                        cx.notify();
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
                    RemoteDesktopViewEvent::Notice(n) => this.pane_notice(id, n.clone(), cx),
                    RemoteDesktopViewEvent::WantsFocus => this.pane_wants_focus(id, window, cx),
                    RemoteDesktopViewEvent::ReconnectRequested => {
                        this.connect_pane_again(id, false, window, cx)
                    }
                    RemoteDesktopViewEvent::Bell => this.pane_activity(id, true, cx),
                    RemoteDesktopViewEvent::OpenPinnedList => this.open_dialog(
                        DialogKind::SettingsAt(
                            SettingsSection::Secrets,
                            crate::rdp_pins::SETTING_KEY,
                        ),
                        window,
                        cx,
                    ),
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
                    NoticeEvent::ReconnectAll => this.reconnect_all_restored(window, cx),
                    NoticeEvent::Close => this.close_pane(id, window, cx),
                    NoticeEvent::WelcomeAction(action) => match action {
                        WelcomeAction::QuickConnect => this.open_quick_connect(None, window, cx),
                        WelcomeAction::ImportBookmarks => {
                            this.open_dialog(DialogKind::ImportBookmarks, window, cx)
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
                        WelcomeAction::ReopenTabs(on) => this.set_reopen_tabs(*on, cx),
                    },
                },
            ),
            Pane::CastReplay(view) => cx.observe(view, |_, _, _| {}),
        }
    }

    /// Open a parsed asciinema `.cast` recording in a read-only headless replay tab.
    pub(crate) fn open_cast_recording(
        &mut self,
        recording: Arc<nekoterm_core::terminal::asciinema::CastRecording>,
        fallback_title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let id = PaneId::alloc();
        let layers = Layers::default();
        let ts = self.term_settings(&layers, cx);
        let theme_id = self.theme_id_of(&layers, None, false);
        let theme = self.renderer_theme(&theme_id, &ts);
        let palette = self.palette;
        let chrome_scale = self.chrome_scale();
        let view = cx.new(|cx| {
            crate::cast_replay::CastReplayView::new(
                recording,
                fallback_title,
                &ts,
                theme,
                palette,
                chrome_scale,
                cx,
            )
        });
        let title = view.read(cx).title();
        let pane = Pane::CastReplay(view);
        let sub = self.subscribe_pane(id, &pane, None, window, cx);
        let state = PaneState {
            view: pane,
            title: title.clone(),
            osc: String::new(),
            opened_from: OpenedFrom::new(None),
            fingerprint: None,
            layers,
            log: LogMeta::default(),
            private: false,
            quick_text: None,
            open_label: title,
            activity: Default::default(),
            history_target: None,
            broadcast_opt_out: false,
            origin: LocalOrigin::DefaultShell,
            _sub: Some(sub),
            flight: Default::default(),
        };
        self.push_state_tab(id, state, Placement::NewTab, window, cx)
            .then_some(id)
    }

    fn open_cast_replay_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let win_handle = window.window_handle();
        crate::path_pick::browse_path(
            cx,
            true,
            false,
            "Open asciinema recording (.cast)",
            move |_root, path, cx| {
                let fallback_title = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("Recording")
                    .to_string();
                let parse_path = path.clone();
                app::bg(
                    cx,
                    move || nekoterm_core::terminal::asciinema::parse_cast_file(&parse_path),
                    move |root, res, cx| match res {
                        Ok(rec) => {
                            let rec = Arc::new(rec);
                            let title = fallback_title;
                            let weak = cx.weak_entity();
                            let _ = win_handle.update(cx, |_, window, cx| {
                                let _ = weak.update(cx, |root, cx| {
                                    root.open_cast_recording(rec, title, window, cx);
                                });
                            });
                        }
                        Err(e) => {
                            root.toast(
                                ToastLevel::Error,
                                format!("Could not open recording: {e}"),
                                cx,
                            );
                        }
                    },
                );
            },
            |root, problem, cx| {
                root.toast(ToastLevel::Warning, problem, cx);
            },
        );
    }

    /// A tab that holds no session (`notice_view`).
    fn open_notice_tab(
        &mut self,
        kind: NoticeKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        self.open_notice_tab_at(kind, Placement::NewTab, window, cx)
    }

    fn open_notice_tab_at(
        &mut self,
        kind: NoticeKind,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let id = PaneId::alloc();
        let state = self.build_notice_entry(id, kind, window, cx);
        self.push_state_tab(id, state, at, window, cx).then_some(id)
    }

    /// Enter (or the button) on a Reconnect tab or SessionReconnect pane: open that session the
    /// usual way. For `Reconnect` (update restore), opens a new tab and closes the placeholder;
    /// for `SessionReconnect` (session restore / startup layout), replaces the placeholder in place
    /// inside its existing split tree.
    fn reconnect_restored(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        use crate::update::restore::TabKind;
        let target = self
            .ws
            .pane(id)
            .and_then(|p| p.view.as_notice())
            .and_then(|v| v.read(cx).reconnectable_target().cloned());
        if let Some(target) = target {
            self.reconnect_target(id, target, window, cx);
            return;
        }
        let info = self
            .ws
            .pane(id)
            .and_then(|p| p.view.as_notice())
            .and_then(|v| {
                let vr = v.read(cx);
                vr.record().cloned().map(|r| (r, vr.is_session_reconnect()))
            });
        let Some((rec, is_session)) = info else {
            return;
        };
        // One connect at a time: it is asynchronous, and a second press before it answers would
        // open a second session.
        let allowed = self
            .ws
            .pane(id)
            .and_then(|p| p.view.as_notice())
            .is_some_and(|v| v.update(cx, |v, cx| v.begin_reconnect(cx)));
        if !allowed {
            return;
        }
        self.sync_reconnect_all_now(cx);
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
        let Some(notice) = self.ws.pane(id).and_then(|p| p.view.as_notice()).cloned() else {
            return;
        };
        // The label the placeholder shows is the tab's title; it goes into the reopened tab.
        let label = notice
            .read(cx)
            .restored_target()
            .map(|(_, l)| l.to_string())
            .unwrap_or_default();
        let began = notice.update(cx, |v, cx| v.begin_reconnect(cx));
        if began {
            self.sync_reconnect_all_now(cx);
        }
        if !began {
            return;
        }
        // The last failure is old news once a new attempt starts.
        notice.update(cx, |v, cx| v.set_reconnect_error(None, cx));
        let notice = notice.downgrade();
        let at = Placement::ReplaceInPlace(id);
        if let RestoreTarget::ShellProfile {
            id: profile_id,
            cwd,
        } = target
        {
            // The shell list is probed off the UI thread, as the new tab menu does.
            app::bg_in(
                window,
                cx,
                move || {
                    // The shell list, and whether the directory it was in still is one: both off
                    // the UI thread.
                    (
                        nekoterm_core::shell::discover(),
                        crate::session_restore::restored_cwd(cwd.as_deref()),
                    )
                },
                move |this, (profiles, restored), window, cx| {
                    if let Some(n) = restored.notice() {
                        this.toast(ToastLevel::Warning, n, cx);
                    }
                    let start_dir = restored.dir;
                    if this.ws.pane(id).is_none() {
                        // The tab moved to another window or closed: that notice is not ours to
                        // leave waiting.
                        if let Some(v) = notice.upgrade() {
                            v.update(cx, |v, cx| v.end_reconnect(cx));
                        }
                        this.sync_reconnect_all_now(cx);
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
                    match this.open_profile_at(
                        &profile,
                        start_dir,
                        Placement::ReplaceInPlace(id),
                        window,
                        cx,
                    ) {
                        Ok(Some(_)) => {}
                        Ok(None) => this.fail_target_reconnect(
                            id,
                            "The shell could not be opened.".into(),
                            cx,
                        ),
                        Err(e) => this.fail_target_reconnect(id, e, cx),
                    }
                },
            );
            return;
        }
        let result = match restored_open(&target, &label) {
            Some(RestoredOpen::Container(a)) => self.attach_container_at(&a, at, window, cx),
            Some(RestoredOpen::KubernetesLogs(opts)) => {
                self.tail_kube_logs_at(&opts, at, window, cx)
            }
            Some(RestoredOpen::Discovered {
                title,
                connect,
                platform,
            }) => self.open_discovered_local_at(title, &connect, platform, at, window, cx),
            None => Err("This target is not valid, so it cannot be opened.".to_string()),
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
        if let Some(v) = self.ws.pane(id).and_then(|p| p.view.as_notice()).cloned() {
            v.update(cx, |v, cx| {
                v.end_reconnect(cx);
                v.set_reconnect_error(Some(msg), cx);
            });
        }
        self.sync_reconnect_all_now(cx);
    }

    /// The Reconnect all button: reconnect every restored placeholder that waits. Each one goes
    /// through the same path as its own Reconnect (host key, unlock and password questions
    /// included); one that is already connecting is left alone.
    fn reconnect_all_restored(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids: Vec<PaneId> = self
            .ws
            .panes()
            .filter(|(_, p)| matches!(&p.view, Pane::Notice(v) if v.read(cx).waits_for_reconnect()))
            .map(|(id, _)| id)
            .collect();
        // F4: the shared questions (host key, password, unlock) are asked once for each
        // destination. The first placeholder of a destination connects now; the others of it
        // reconnect when it is signed in, over its connection or the pool.
        let items: Vec<(PaneId, Option<String>)> = ids
            .iter()
            .map(|&id| (id, self.restored_group_key(id, cx)))
            .collect();
        let (now, later) = crate::reconnect_group::plan_by_destination(&items);
        let at = Instant::now();
        for (key, followers) in later {
            self.reconnect_waiting
                .stage(crate::reconnect_group::Trigger::Dest(key), followers, at);
        }
        for id in now {
            self.reconnect_restored(id, window, cx);
        }
    }

    /// What a restored SSH placeholder asks the user the same questions as (`group_key`); none
    /// for anything that is not an SSH tab.
    fn restored_group_key(&self, id: PaneId, cx: &gpui::App) -> Option<String> {
        use crate::update::restore::TabKind;
        let Some(Pane::Notice(v)) = self.ws.pane(id).map(|p| &p.view) else {
            return None;
        };
        let rec = v.read(cx).record()?.clone();
        match rec.kind {
            TabKind::Bookmark { id } => {
                // Only an SSH bookmark joins a connection; its kind is not known here, but another
                // protocol never signs in as an SSH pane, so its group is simply never let go.
                // Keep it out of the plan instead of leaving it waiting.
                let store = cx.try_global::<Services>()?.store().clone();
                let b = store.get_bookmark(&id).ok()?;
                matches!(b.session, nekoterm_store::Session::Ssh(_))
                    .then(|| crate::reconnect_group::group_key(Some(&id), "", 0, ""))
            }
            TabKind::Quick { text } => match quick_form::prepare_with(&text, false, None).ok()? {
                quick_form::Prepared::Ssh(start) => {
                    let t = &start.opts.target;
                    Some(crate::reconnect_group::group_key(
                        None, &t.host, t.port, &t.user,
                    ))
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// The placeholders whose count of waiting placeholders is out of date, with the right count
    /// (it decides whether the Reconnect all button shows and what "(N)" says).
    fn reconnect_all_stale(&self, cx: &gpui::App) -> Option<StaleReconnectCounts> {
        let views: Vec<Entity<NoticeView>> = self
            .ws
            .panes()
            .filter_map(|(_, p)| p.view.as_notice().cloned())
            .collect();
        let waiting = views
            .iter()
            .filter(|v| v.read(cx).waits_for_reconnect())
            .count();
        if views.iter().all(|v| v.read(cx).waiting() == waiting) {
            return None;
        }
        Some((views, waiting))
    }

    /// Keep the count current while drawing (drawing only reads; the update is made once the
    /// frame is done). The event paths that change it (a connect starting, ending or failing)
    /// call [`Self::sync_reconnect_all_now`] themselves.
    fn sync_reconnect_all(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((views, waiting)) = self.reconnect_all_stale(cx) else {
            return;
        };
        window.defer(cx, move |_window, cx| {
            for v in views {
                v.update(cx, |v, cx| v.set_waiting(waiting, cx));
            }
        });
    }

    /// [`Self::sync_reconnect_all`] for an event path: at once.
    fn sync_reconnect_all_now(&self, cx: &mut Context<Self>) {
        if let Some((views, waiting)) = self.reconnect_all_stale(cx) {
            for v in views {
                v.update(cx, |v, cx| v.set_waiting(waiting, cx));
            }
        }
    }

    /// A Reconnect tab's connect ended without opening anything: its next press may retry.
    fn end_reconnect(&mut self, id: PaneId, cx: &mut Context<Self>) {
        if let Some(v) = self.ws.pane(id).and_then(|p| p.view.as_notice()).cloned() {
            v.update(cx, |v, cx| v.end_reconnect(cx));
        }
        self.sync_reconnect_all_now(cx);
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
            self.close_pane_with_undo(old, false, window, cx);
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
                if ps.private || self.is_tmux_pane(id) {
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
                    Pane::CastReplay(_) => continue,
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
            .map(|(id, _)| {
                let live = self.pane_any(*id).and_then(|p| p.live_bookmark_id(cx));
                (*id, live.map(str::to_string))
            })
            .collect();
        if reads.is_empty() {
            self.apply_to_pane_ids(&ids, window, cx);
            self.check_broadcast_prod_mix(cx);
            cx.defer(crate::mcp_bridge::on_env_labels_changed);
            cx.notify();
            return;
        }
        let deleted = change.ids.clone();
        let svc = app::services(cx);
        app::bg_in(
            window,
            cx,
            move || {
                let st = svc.as_ref()?.store().clone();
                type Rebound = (
                    PaneId,
                    Option<String>,
                    Option<String>,
                    Option<Option<String>>,
                );
                let rebound: Vec<Rebound> = reads
                    .into_iter()
                    .map(|(pane, b)| {
                        let bm = b.as_ref().and_then(|b| st.get_bookmark(b).ok());
                        let tint = bm.as_ref().map(|bm| bm.color.clone());
                        (pane, b, bm.and_then(|bm| bm.profile_id), tint)
                    })
                    .collect();
                Some(rebound)
            },
            move |root: &mut Root, rebound, window, cx| {
                for (pane, read_for, now, tint) in rebound.unwrap_or_default() {
                    if let Some(ps) = root.pane_any_mut(pane) {
                        if ps.bookmark_read_applies(read_for.as_deref(), cx) {
                            ps.layers.profile_id = now;
                            if let Some(tint) = tint {
                                ps.layers.set_tint(tint);
                            }
                        } else if ps
                            .layers
                            .profile_id
                            .as_ref()
                            .is_some_and(|p| deleted.contains(p))
                        {
                            // Edited meanwhile: the deleted id still goes, nothing else is taken.
                            ps.layers.profile_id = None;
                        }
                    }
                }
                root.apply_to_pane_ids(&ids, window, cx);
                root.check_broadcast_prod_mix(cx);
                cx.defer(crate::mcp_bridge::on_env_labels_changed);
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
                        .filter_map(|(id, b)| {
                            let colour = st.get_bookmark(&b).ok()?.color;
                            Some((id, b, colour))
                        })
                        .collect::<Vec<_>>(),
                )
            },
            move |root: &mut Root, r, window, cx| {
                let mut changed = false;
                for (id, read_for, colour) in r.unwrap_or_default() {
                    if let Some(ps) = root.pane_any_mut(id)
                        && ps.bookmark_read_applies(Some(&read_for), cx)
                    {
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
        self.set_settings(settings.clone());
        self.look_gen += 1;
        // The Recent connections section follows the history settings (on/off, how many are kept).
        if !settings.history_enabled {
            self.palette_mru.clear_recents();
        }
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
                    if let Ok(dir) = nekoterm_store::default_data_dir()
                        && let Err(e) = crate::session_restore::remove_gen(&dir, save_gen)
                    {
                        eprintln!("nekoterm: could not remove the session-restore file: {e}");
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
        // The open bookmark folders: another window's changes are followed.
        self.sidebar
            .update(cx, |s, cx| s.on_settings(&settings, read_gen, cx));
        // Names on the toolbar turned on or off: an attached toolbar's size changed.
        if crate::rail_window::labels_in(&old) != crate::rail_window::labels_in(&settings) {
            self.resize_all(window, cx);
        }
        if let Some(v) = app::extra_bool(&settings, app::ui_keys::SIDEBAR_VISIBLE) {
            self.sidebar_pref = v;
            self.apply_sidebar_shown(window, cx);
        }
        self.sync_accessibility_globals(cx);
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
        let old_scale = crate::ui::scale::chrome_scale(&old);
        let new_scale = crate::ui::scale::chrome_scale(&settings);
        window.set_rem_size(px(crate::ui::scale::BASE_REM * new_scale));
        let scale_changed = (old_scale - new_scale).abs() > 1e-4;
        if scale_changed {
            self.measured.set(None);
            self.measured_toolbar_height.set(None);
        }
        if scale_changed
            || status_bar_visible_for(&old) != status_bar_visible_for(&settings)
            || crate::ui::tabs::TabBarPosition::chosen(&old)
                != crate::ui::tabs::TabBarPosition::chosen(&settings)
        {
            self.resize_all(window, cx);
        }
        self.sync_status_bar_clock(cx);
        self.maybe_refresh_git_branch(false, cx);
        if self.status_bar_visible() {
            self.notify_status_bar(cx);
        }
        if crate::lasting_status::backend_change_clears(
            (old.secret_backend, old.secret_backend_resolved),
            (settings.secret_backend, settings.secret_backend_resolved),
        ) {
            // A real change of the secret backend: what was said about the old one no longer holds.
            crate::lasting_status::keychain_ok();
            self.notify_storage_changed(window, cx);
        }
        // Saved passwords waiting to leave the keychain (a delete queued one, Retry or Forget ended them).
        self.sync_lasting_status(cx);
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
        // Last: what the user did to the sides while the store opened, on all of this read.
        self.replay_panel_early(window, cx);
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
        let os_hc = nekoterm_core::platform::high_contrast();
        let hc = crate::readable::high_contrast_effective(&self.settings, os_hc);
        self.last_high_contrast = hc;
        // The see-through state follows the window, not the theme (`sync_chrome_alpha`).
        let (chrome_alpha, ground_alpha) = (self.palette.chrome_alpha, self.palette.ground_alpha);
        self.palette = crate::window_hub::effective_palette(t, &self.settings, os_hc);
        if !hc {
            self.palette.set_see_through(chrome_alpha, ground_alpha);
        }
        self.follow_focus_visible(cx);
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

    /// The renderer's theme for a theme id, with the pane's minimum contrast (0 = off), fill
    /// opacity and window tint (from `s`). Cached per (theme, those three): the theme changes when
    /// any of them does, which restyles the rows.
    fn renderer_theme(&mut self, id: &str, s: &TermSettings) -> Arc<Theme> {
        let key = format!("{id}\u{0}{}", renderer_theme_key(s));
        if let Some(t) = self.theme_cache.get(&key) {
            return t.clone();
        }
        let mut t = Theme::from_store(appearance::find_theme(&self.themes, id));
        apply_pane_look(&mut t, s);
        let t = Arc::new(t);
        self.theme_cache.insert(key, t.clone());
        t
    }

    /// The renderer's theme for the colours being edited, cached per minimum contrast, opacity
    /// and tint until the edits change (`set_theme_edits` empties the cache), so redrawing
    /// restyles nothing.
    fn edited_theme(
        cache: &mut HashMap<String, Arc<Theme>>,
        edited: &nekoterm_store::Theme,
        s: &TermSettings,
    ) -> Arc<Theme> {
        cache
            .entry(renderer_theme_key(s))
            .or_insert_with(|| {
                let mut t = Theme::from_store(edited);
                apply_pane_look(&mut t, s);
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
            Self::edited_theme(&mut self.edits_cache, edited, &s)
        } else {
            self.renderer_theme(&id, &s)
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

    fn sync_accessibility_globals(&mut self, cx: &mut Context<Self>) -> bool {
        let reduced = crate::readable::reduced_motion_effective(
            &self.settings,
            nekoterm_core::platform::reduce_motion(),
        );
        let hc = crate::readable::high_contrast_effective(
            &self.settings,
            nekoterm_core::platform::high_contrast(),
        );
        let always_ring = crate::readable::always_show_focus_ring(&self.settings) || hc;
        let was_always = crate::ui::palette::always_show_focus_ring();
        crate::ui::motion::set_reduced(reduced);
        crate::ui::palette::set_always_show_focus_ring(always_ring);
        if always_ring {
            self.set_focus_visible(true, cx);
        } else if was_always {
            self.set_focus_visible(false, cx);
        }
        hc
    }

    /// Re-apply this window's single-instance globals when this window becomes active so
    /// background windows cannot leave stale `WindowStatus`/palette values. (The keyboard gate is
    /// not one of them: every window has its own, `publish_gate`.)
    pub(crate) fn sync_window_globals(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.publish_gate(window, cx);
        // Re-read OS motion / high-contrast settings whenever a window becomes active so changes
        // are picked up when the user comes back.
        let hc = self.sync_accessibility_globals(cx);
        let hc_changed = hc != self.last_high_contrast;
        if hc_changed {
            self.last_high_contrast = hc;
            self.refresh_palette(window, cx);
            self.apply_to_panes(window, cx);
        }
        if !self.owns_window_globals(window, cx) {
            return;
        }
        self.stuck_folders_notice(cx);
        // The focus ring's visibility is the global's, not this window's (`set_focus_visible`).
        self.follow_focus_visible(cx);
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
                ps.view
                    .apply_settings(&s, t, self.palette, self.chrome_scale(), window, cx);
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
    /// It follows the Notifications setting like a terminal notification (`pane_notification`)
    /// and names the tab it came from.
    fn trigger_alert(
        &mut self,
        pane: PaneId,
        rule_name: String,
        more: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.ws.tab_index_of(pane) else {
            return;
        };
        let zoomed = self.ws.tabs.get(tab).and_then(|t| t.zoomed);
        let shown = crate::tab_activity::on_screen(tab == self.ws.active, zoomed, pane);
        let focused_active = shown && self.ws.is_active(pane);
        let tab_label = self
            .ws
            .tabs
            .get(tab)
            .map(|t| t.title.as_str())
            .unwrap_or("Terminal");
        if let Some(text) = crate::notifications::trigger_toast(
            crate::notifications::chosen(&self.settings),
            focused_active,
            window.is_window_active(),
            tab_label,
            &rule_name,
            more,
        ) {
            self.toast(ToastLevel::Info, text, cx);
        }
    }

    fn active_right_drawer_width(&self, window: &Window) -> f32 {
        if self.ai_panel_visible || self.widgets_panel_visible {
            right_drawer_width(f32::from(window.viewport_size().width))
        } else {
            0.0
        }
    }

    pub(crate) fn chrome_scale(&self) -> f32 {
        crate::ui::scale::chrome_scale(&self.settings)
    }

    pub(super) fn tab_bar_height(&self) -> f32 {
        scaled_px(TAB_BAR_HEIGHT, self.chrome_scale())
    }

    fn status_bar_visible(&self) -> bool {
        status_bar_visible_for(&self.settings)
    }

    fn status_bar_height(&self) -> f32 {
        if self.status_bar_visible() {
            scaled_px(crate::status_bar::HEIGHT, self.chrome_scale())
        } else {
            0.0
        }
    }

    fn sync_status_bar_clock(&mut self, cx: &mut Context<Self>) {
        let want = self.status_bar_visible() && crate::status_bar::clock_enabled(&self.settings);
        if !want {
            self.status_bar_clock_task = None;
            self.status_bar_clock_hm = None;
            return;
        }
        if self.status_bar_clock_task.is_some() {
            return;
        }
        self.status_bar_clock_hm = Some(crate::clock::local_hour_minute());
        self.status_bar_clock_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(15))
                    .await;
                let now_hm = crate::clock::local_hour_minute();
                let keep_going = this
                    .update(cx, |root, cx| {
                        if !(root.status_bar_visible()
                            && crate::status_bar::clock_enabled(&root.settings))
                        {
                            root.status_bar_clock_task = None;
                            root.status_bar_clock_hm = None;
                            return false;
                        }
                        if root.status_bar_clock_hm != Some(now_hm) {
                            root.status_bar_clock_hm = Some(now_hm);
                            root.notify_status_bar(cx);
                        }
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn active_local_cwd(&self, cx: &gpui::App) -> Option<std::path::PathBuf> {
        let (_, ps) = self.ws.active_pane()?;
        if !matches!(&ps.view, Pane::Local(_)) {
            return None;
        }
        let tv = ps.view.terminal(cx)?;
        let (wd, local) = tv.read(cx).shown_dir()?;
        if !local || wd.altered || wd.host.is_some() {
            return None;
        }
        if !nekoterm_store::layouts::is_safe_local_cwd(&wd.path) {
            return None;
        }
        Some(std::path::PathBuf::from(wd.path))
    }

    fn maybe_refresh_git_branch(&mut self, force: bool, cx: &mut Context<Self>) {
        if !(self.status_bar_visible() && crate::status_bar::git_enabled(&self.settings)) {
            self.git_branch_gen = self.git_branch_gen.wrapping_add(1);
            self.git_branch_cache = None;
            return;
        }
        let Some(dir) = self.active_local_cwd(cx) else {
            self.git_branch_gen = self.git_branch_gen.wrapping_add(1);
            if self.git_branch_cache.take().is_some() {
                self.notify_status_bar(cx);
            }
            return;
        };
        const GIT_TTL: std::time::Duration = std::time::Duration::from_secs(3);
        let now = Instant::now();
        if let Some(cache) = &self.git_branch_cache
            && cache.dir == dir
            && !force
            && (cache.in_flight || now.saturating_duration_since(cache.fetched_at) < GIT_TTL)
        {
            return;
        }
        let prev_branch = self
            .git_branch_cache
            .as_ref()
            .filter(|c| c.dir == dir)
            .and_then(|c| c.branch.clone());
        self.git_branch_cache = Some(GitBranchCache {
            dir: dir.clone(),
            branch: prev_branch,
            fetched_at: now,
            in_flight: true,
        });
        self.git_branch_gen = self.git_branch_gen.wrapping_add(1);
        let branch_gen = self.git_branch_gen;
        let query_dir = dir.clone();
        cx.spawn(async move |this, cx| {
            let branch = cx
                .background_executor()
                .spawn(async move { crate::status_bar::read_git_branch(&query_dir) })
                .await;
            let _ = this.update(cx, |root, cx| {
                if root.git_branch_gen != branch_gen {
                    return;
                }
                let changed = match &mut root.git_branch_cache {
                    Some(c) if c.dir == dir => {
                        let diff = c.branch != branch;
                        c.branch = branch;
                        c.fetched_at = Instant::now();
                        c.in_flight = false;
                        diff
                    }
                    _ => {
                        root.git_branch_cache = Some(GitBranchCache {
                            dir,
                            branch,
                            fetched_at: Instant::now(),
                            in_flight: false,
                        });
                        true
                    }
                };
                if changed && root.status_bar_visible() {
                    root.notify_status_bar(cx);
                }
            });
        })
        .detach();
    }

    /// Horizontal insets taken by the vertical tab bar (`(left, right)` in logical px).
    pub(crate) fn vertical_tab_insets(&self) -> (f32, f32) {
        match crate::ui::tabs::TabBarPosition::chosen(&self.settings) {
            crate::ui::tabs::TabBarPosition::Left => (crate::ui::tabs::VERTICAL_TAB_BAR_WIDTH, 0.0),
            crate::ui::tabs::TabBarPosition::Right => {
                (0.0, crate::ui::tabs::VERTICAL_TAB_BAR_WIDTH)
            }
            crate::ui::tabs::TabBarPosition::Top => (0.0, 0.0),
        }
    }

    /// The widths the two sides are drawn at (0 for a side that is not drawn): the remembered
    /// ones, shrunk together when they would not leave the terminal its least width.
    pub(crate) fn drawn_side_widths(&self, window: &Window) -> (f32, f32) {
        // The attached toolbar and vertical tab bar on the left or right are not part of the room.
        let ins = self.rail_insets();
        let (v_left, v_right) = self.vertical_tab_insets();
        let room = f32::from(window.viewport_size().width)
            - ins.left
            - ins.right
            - v_left
            - v_right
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
        self.bottom_fit_height_in(window.viewport_size())
    }

    /// [`Self::bottom_fit_height`] for a window whose content is `viewport` large.
    fn bottom_fit_height_in(&self, viewport: gpui::Size<gpui::Pixels>) -> f32 {
        if self.panel.sides.bottom.is_none() {
            return 0.0;
        }
        let ins = self.rail_insets();
        let room =
            self.body_rect_in(viewport).h - ins.top - ins.bottom - crate::ui::split::GRIP_WIDTH;
        crate::left_panel::bottom_height(self.bottom_height, room)
    }

    pub(crate) fn bottom_drawn_height(&self, window: &Window) -> f32 {
        self.bottom_drawn_height_in(window.viewport_size())
    }

    /// The one rule for the bottom dock's drawn height: what `render` draws, and what
    /// [`Self::bottom_drawn`] tells readers without a `Window`.
    fn bottom_drawn_height_in(&self, viewport: gpui::Size<gpui::Pixels>) -> f32 {
        if !self.sidebar_visible {
            return 0.0;
        }
        self.bottom_fit_height_in(viewport)
    }

    /// Is the bottom dock drawn with some height? A dock a very short window draws at 0 px holds
    /// nothing on screen (`view_on_screen`). Worked out now from the panel state and the window
    /// size last reported, so a change is seen before the next drawing (audit 2 H6).
    pub(crate) fn bottom_drawn(&self) -> bool {
        self.bottom_drawn_height_in(self.viewport) > 0.0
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

    /// One of the two bottom drawers (Fleet Diff, flight recorder) is open.
    pub(super) fn bottom_drawer_visible(&self) -> bool {
        self.bottom_drawer.is_some()
    }

    /// The keyboard handle of the open bottom drawer.
    fn drawer_focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        if self.bottom_drawer == Some(BottomDrawer::Flight) {
            self.flight_panel.read(cx).primary_focus_handle()
        } else {
            self.fleet_diff_panel.read(cx).primary_focus_handle()
        }
    }

    fn fleet_diff_drawn_height(&self, window: &Window) -> f32 {
        if !self.bottom_drawer_visible() {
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
        let mut t = crate::rail_place::tile_rect(
            (f32::from(vp.width), f32::from(vp.height)),
            self.tab_bar_height() + self.tmux_row_height() + self.toolbar_height(),
            self.status_bar_height() + self.bottom_taken(window) + self.fleet_diff_taken(window),
            self.rail_insets(),
            l,
            r,
            self.active_right_drawer_width(window),
            tiles::DIVIDER,
        );
        let (v_left, v_right) = self.vertical_tab_insets();
        if v_left > 0.0 {
            t.x += v_left;
            t.w = (t.w - v_left).max(1.0);
        } else if v_right > 0.0 {
            t.w = (t.w - v_right).max(1.0);
        }
        Rect::new(t.x, t.y, t.w, t.h)
    }

    /// The logging (or casting) mark of one pane: `LOG` while it logs, a failure, or "log off"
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

    pub(super) fn notify_status_bar(&self, cx: &mut Context<Self>) {
        self.status_bar.update(cx, |_, cx| cx.notify());
    }

    pub(crate) fn status_bar_model(
        &self,
        cx: &gpui::App,
    ) -> Option<crate::status_bar::StatusBarModel> {
        if !self.status_bar_visible() {
            return None;
        }
        let (
            protocol,
            destination,
            grid,
            scrollback,
            logging,
            mode_badge,
            cwd,
            git_branch,
            command_status,
        ) = if let Some((pane_id, ps)) = self.ws.active_pane() {
            let (protocol, destination) = if matches!(&ps.view, Pane::Local(_))
                && self.tmux_gateway_of_pane(pane_id).is_some()
            {
                // A tmux pane runs where its gateway does: say so, not "Local".
                self.tmux_pane_origin(pane_id, ps, cx)
                    .unwrap_or_else(|| ("Local".to_string(), ps.title.clone()))
            } else {
                let protocol = ps.view.protocol_label(cx);
                let destination = ps.view.remote_target_display(cx).unwrap_or_else(|| {
                    if matches!(&ps.view, Pane::Local(_)) && !ps.open_label.is_empty() {
                        ps.open_label.clone()
                    } else {
                        ps.title.clone()
                    }
                });
                (protocol, destination)
            };
            let show_cwd = crate::status_bar::cwd_enabled(&self.settings);
            let show_git = crate::status_bar::git_enabled(&self.settings);
            let show_cmd = crate::status_bar::command_status_enabled(&self.settings);
            let (grid, scrollback, logging, mode_badge, cwd, git_branch, command_status) =
                match ps.view.terminal(cx) {
                    Some(tv) => {
                        let tr = tv.read(cx);
                        let shown = tr.shown_dir();
                        let cwd = if show_cwd {
                            shown.as_ref().map(|(wd, local)| {
                                let home = nekoterm_core::platform::home_dir()
                                    .and_then(|p| p.to_str().map(str::to_string));
                                crate::status_bar::format_cwd(wd, home.as_deref(), *local)
                            })
                        } else {
                            None
                        };
                        let git_branch = if show_git && matches!(&ps.view, Pane::Local(_)) {
                            shown.as_ref().and_then(|(wd, local)| {
                                if !*local || wd.altered || wd.host.is_some() {
                                    return None;
                                }
                                self.git_branch_cache
                                    .as_ref()
                                    .filter(|c| c.dir == std::path::Path::new(&wd.path))
                                    .and_then(|c| c.branch.clone())
                            })
                        } else {
                            None
                        };
                        let command_status = if show_cmd {
                            tr.last_finished_command().map(|(exit, dur)| {
                                let dur_s = dur.and_then(
                                    nekoterm_core::shell_integration::marks::format_duration,
                                );
                                (exit, dur_s)
                            })
                        } else {
                            None
                        };
                        (
                            tr.grid_size(),
                            tr.scrollback_offset(),
                            tr.log_status().badge().is_some(),
                            tr.mode_badge(),
                            cwd,
                            git_branch,
                            command_status,
                        )
                    }
                    None => (None, 0, false, None, None, None, None),
                };
            (
                protocol,
                destination,
                grid,
                scrollback,
                logging,
                mode_badge,
                cwd,
                git_branch,
                command_status,
            )
        } else {
            (
                String::new(),
                String::new(),
                None,
                0,
                false,
                None,
                None,
                None,
                None,
            )
        };
        let clock = if crate::status_bar::clock_enabled(&self.settings) {
            let (h, m) = self
                .status_bar_clock_hm
                .unwrap_or_else(crate::clock::local_hour_minute);
            Some(format!("{h:02}:{m:02}"))
        } else {
            None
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
            .is_some_and(|(_, ps)| ps.view.is_casting(cx));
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
        let serial_counters = self.ws.active_pane().and_then(|(_, ps)| {
            if let Pane::Stream(sv) = &ps.view {
                sv.read(cx).serial_counters_summary(cx)
            } else {
                None
            }
        });
        let mcp_bridge = crate::mcp_bridge::status_badge(cx);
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
                transfers: active_transfers,
                sync_indicator,
                mcp_bridge,
                mode_badge,
                cwd,
                git_branch,
                command_status,
                serial_counters,
                clock,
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
            opened_from: OpenedFrom::new(bookmark_id),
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
            flight: Default::default(),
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
        let opened_bookmark = state.opened_from.live(false).map(str::to_string);
        if at == Placement::Dock {
            let Some(sub) = state._sub else {
                return false;
            };
            return self.install_dock(
                id,
                state.view,
                state.title,
                state.opened_from,
                state.layers,
                state.log,
                sub,
                window,
                cx,
            );
        }
        let title = state.title.clone();
        let idx = match at {
            Placement::NewTab | Placement::NewTabBehind => {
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
            Placement::NewTabBehind => {
                if self.ws.tabs.len() == 1 {
                    // Nothing was there to stay in front of.
                    self.select(idx, window, cx);
                } else {
                    // The tab in front and the keyboard stay where they are.
                    self.sync_pane_visibility(cx);
                    self.sync_prod_firewalls(cx);
                    self.sync_files_prod_locks(cx);
                    self.refresh_titles(window, cx);
                    self.apply_sizes(window, cx);
                }
            }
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
                self.sync_pane_visibility(cx);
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
        // A bookmark's "Open files" that had no tab: this tab is the one it waited for.
        if at == Placement::NewTab
            && let Some(b) = opened_bookmark
            && self.take_pending_files(&b)
        {
            self.show_files_for_pane(id, window, cx);
        }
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
        if let Err(e) = self.open_profile_at(profile, start_dir, Placement::NewTab, window, cx) {
            self.toast(ToastLevel::Error, e, cx);
        }
    }

    /// A shell from the shell list at `at`. The new pane's id, or None when it could not be placed.
    /// `Err`: a WSL distro that did not pass the discovery validators (nothing was started).
    fn open_profile_at(
        &mut self,
        profile: &nekoterm_core::shell::ShellProfile,
        start_dir: Option<std::path::PathBuf>,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Option<PaneId>, String> {
        // A WSL distro is one target: it opens as the discovery dialog opens it.
        if let Some(target) = crate::pane_origin::wsl_profile_target(profile)
            && let crate::pane_origin::RestoreTarget::Wsl { name } = &target
            && let Some(connect) = target.host_connect()
        {
            return self.open_discovered_local_at(
                name.clone(),
                &connect,
                nekoterm_core::host_discovery::HostPlatform::Unix,
                at,
                window,
                cx,
            );
        }
        let local = crate::shell_picker::local_session_for(profile);
        Ok(self.new_local_at_with_kind(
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
        ))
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

    /// Open a Watch-Only local PTY tab directly executing `kubectl logs`.
    fn tail_kube_logs(
        &mut self,
        opts: nekoterm_core::containers::KubeLogOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.tail_kube_logs_at(&opts, Placement::NewTab, window, cx) {
            self.toast(ToastLevel::Error, e, cx);
        }
    }

    /// Open a Watch-Only `kubectl logs` local PTY at `at`.
    fn tail_kube_logs_at(
        &mut self,
        opts: &nekoterm_core::containers::KubeLogOptions,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Option<PaneId>, String> {
        let (base_spec, title) =
            nekoterm_core::containers::logs_spawn_spec(opts, 80, 24).map_err(|e| e.to_string())?;
        let origin = LocalOrigin::Container {
            target: crate::pane_origin::RestoreTarget::from_kube_logs(opts),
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
        let pane = self.open_local_launch_at(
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
        );
        if let Some(pid) = pane
            && let Some(ps) = self.ws.pane(pid)
        {
            ps.view.set_observe(true, cx);
            self.broadcast_reconcile(true, cx);
        }
        Ok(pane)
    }

    /// Open a new local PTY tab for a discovered local VM or AWS SSM host.
    fn open_discovered_local(
        &mut self,
        title: String,
        connect: nekoterm_core::host_discovery::HostConnect,
        platform: nekoterm_core::host_discovery::HostPlatform,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) =
            self.open_discovered_local_at(title, &connect, platform, Placement::NewTab, window, cx)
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
        platform: nekoterm_core::host_discovery::HostPlatform,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Option<PaneId>, String> {
        let (base_spec, fallback_title) =
            nekoterm_core::host_discovery::local_spawn_spec(connect, 80, 24)
                .map_err(|e| e.to_string())?;
        let target = crate::pane_origin::RestoreTarget::from_connect(connect, platform)
            .ok_or_else(|| {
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
        let shell_kind = Some(crate::pane_origin::discovered_shell_kind(
            &base_spec.exec,
            target.platform(),
        ));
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
        let theme = self.renderer_theme(&tid, &settings);
        let (cols, rows) = estimate_grid_for(window, &settings.font, settings.font_size, size);
        let t = title.clone();
        let allow_file_links = origin.allows_local_file_links();
        let view = cx.new(|cx| {
            let mut tv =
                TerminalView::new_launch(settings, theme, t, launch, prefetched, cols, rows, cx);
            tv.set_local_file_links(allow_file_links);
            tv
        });
        let pane = Pane::Local(view);
        let sub = self.subscribe_pane(id, &pane, None, window, cx);
        PaneState {
            view: pane,
            title: title.clone(),
            osc: String::new(),
            opened_from: OpenedFrom::new(bookmark_id),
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
            flight: Default::default(),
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
            // The log says which kind of session it holds.
            kind: match start.resilient.as_ref().map(|p| p.kind) {
                Some(crate::resilient::Kind::Mosh) => "mosh",
                Some(crate::resilient::Kind::Et) => "et",
                None => "ssh",
            },
            title: start.label.clone(),
            // A private tab writes no session log unless the user starts one from the tab.
            stopped: start.private,
        };
        let mut settings = self.term_settings(&ov, cx);
        settings.log = meta.spec(&self.settings.session_log);
        let tid = self.theme_id_of(&ov, None, true).to_string();
        let theme = self.renderer_theme(&tid, &settings);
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
            opened_from: OpenedFrom::new(bookmark_id),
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
            flight: Default::default(),
        }
    }

    /// "Open forwards over SSH": a plain SSH tab beside a Mosh or Eternal Terminal one. A bookmark is opened
    /// again (its saved secrets load as for any connect); the address of a quick connect asks again.
    fn open_plain_ssh(&mut self, start: SshStart, window: &mut Window, cx: &mut Context<Self>) {
        match start.bookmark_id.clone() {
            Some(id) => self.connect_bookmark_expect(id, Dest::NewTabPlain, None, window, cx),
            None => self.open_ssh(
                start,
                SavedSecrets::default(),
                Layers::default(),
                None,
                window,
                cx,
            ),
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
        let theme = self.renderer_theme(&tid, &settings);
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
            opened_from: OpenedFrom::new(bookmark_id),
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
            flight: Default::default(),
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
        let theme = self.renderer_theme(&tid, &settings);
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
            opened_from: OpenedFrom::new(bookmark_id),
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
            flight: Default::default(),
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
    pub(crate) fn toggle_logging(&mut self, cx: &mut Context<Self>) {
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

    /// Show a folder in the system file manager (off the UI thread), reporting a failure.
    fn open_folder_in_manager(&mut self, dir: std::path::PathBuf, cx: &mut Context<Self>) {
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

    /// Drop the scrollback of the active pane (local, SSH, telnet, serial; a tmux window only
    /// here: tmux keeps its own history). Remote desktop panes have no terminal and no entry.
    fn clear_scrollback_active(&mut self, cx: &mut Context<Self>) {
        let Some((id, ps)) = self.ws.active_pane() else {
            return;
        };
        let Some(view) = ps.view.terminal(cx) else {
            self.toast(
                ToastLevel::Info,
                "This tab has no terminal text to clear.".into(),
                cx,
            );
            return;
        };
        let tmux = self.is_tmux_pane(id);
        let msg = view
            .update(cx, |v, cx| v.clear_scrollback(cx))
            .and_then(|o| crate::output_file::cleared_message(o, tmux))
            .unwrap_or("This tab has no terminal text to clear.");
        self.toast(ToastLevel::Info, msg.into(), cx);
    }

    /// Save everything the active pane shows and has scrolled as plain text to a file the user
    /// picks. It is the text as on screen: a password typed where the program echoes it is in it.
    fn save_output_text(&mut self, cx: &mut Context<Self>) {
        let Some((id, ps)) = self.ws.active_pane() else {
            return;
        };
        if self.pane_is_private(id) {
            self.toast(
                ToastLevel::Info,
                "Saving output is disabled in Private tabs.".into(),
                cx,
            );
            return;
        }
        let Some(raw) = ps
            .view
            .terminal(cx)
            .and_then(|v| v.read(cx).output_raw())
            .filter(|t| !t.trim().is_empty())
        else {
            self.toast(
                ToastLevel::Info,
                "This tab has no terminal text to save yet.".into(),
                cx,
            );
            return;
        };
        let dir = nekoterm_store::default_export_dir();
        let (y, m, d) = crate::clock::local_date();
        let suggested = crate::output_file::suggested_name(&ps.title, i64::from(y), m, d);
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
                    let text = nekoterm_term_core::output::tidy(&raw);
                    std::fs::write(&write_path, text.as_bytes())
                })
                .await;
            let _ = this.update(cx, |this, cx| match res {
                Ok(()) => {
                    let name = picked
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "output.txt".into());
                    this.toast(ToastLevel::Success, format!("Saved output to {name}"), cx);
                }
                Err(e) => this.toast(ToastLevel::Error, format!("Could not save output: {e}"), cx),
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
                        let (text, out) = app::save_failure_text(&e);
                        root.toast(ToastLevel::Error, text, cx);
                        if out {
                            OfferResult::Unavailable
                        } else {
                            OfferResult::Failed
                        }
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
                Pane::Local(_)
                | Pane::Stream(_)
                | Pane::RemoteDesktop(_)
                | Pane::Notice(_)
                | Pane::CastReplay(_) => None,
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

    /// Whether the list of stuck folder checks is full is a state (`stuck_folders`): it is an entry
    /// while it stands, shown in the window the person is in. Called whenever a start folder was not
    /// used and when a window becomes active.
    fn stuck_folders_notice(&mut self, cx: &mut Context<Self>) {
        self.sync_lasting_status(cx);
    }

    /// Bring the lasting entries up to date with what is true now, and show the ones that are due in
    /// this window (only the window the person is in shows them, so a second window does not repeat
    /// them and a closed one stays closed everywhere). A toast of an entry that ended, changed or was
    /// closed in another window is taken back in every window.
    pub(crate) fn sync_lasting_status(&mut self, cx: &mut Context<Self>) {
        use crate::lasting_status::{self as ls, Kind};
        let n = if self.temporary {
            0
        } else {
            self.settings.keychain_purge_pending.len()
        };
        let store = crate::settings_ui::secrets_where::store_name(
            nekoterm_store::secrets::BackendKind::Keychain,
            nekoterm_core::platform::keychain_names(),
        );
        let full = nekoterm_core::stuck_checks_full();
        // A window that has not got its settings yet (the store still opening) knows nothing about
        // the purge list: it neither raises nor resolves, so two windows do not undo each other.
        if matches!(self.phase, Phase::Ready) {
            let startup = ls::take_startup_ledger();
            let news = ls::with_entries(cx, |e| {
                let mut news = startup.is_some_and(|ok| e.ledger_written(ls::BULK_ID, ok));
                news |= match ls::keychain_purge_text(n, store) {
                    Some(text) => e.raise(Kind::KeychainPurge, &text, None),
                    None => e.resolve(Kind::KeychainPurge),
                };
                news | e.set_condition(Kind::StuckFolders, full, crate::stuck_folders::TEXT)
            });
            if news {
                ls::changed(cx);
            }
        }
        self.follow_stuck_checks(full, cx);
        let shown: HashMap<Kind, u64> = self
            .lasting_shown
            .iter()
            .map(|(k, (seq, _))| (*k, *seq))
            .collect();
        let (due, stale) = ls::with_entries(cx, |e| (e.due(&shown), e.stale(&shown)));
        // Taking back is every window's business, showing is the window in use's.
        for kind in stale {
            if let Some((_, id)) = self.lasting_shown.remove(&kind) {
                self.toasts.update(cx, |t, cx| t.dismiss(id, cx));
            }
        }
        self.start_notes
            .retain(|note| self.ws.pane(note.pane).is_some());
        self.refresh_start_toast(cx);
        if crate::window_hub::active_window_id(cx) != Some(self.window_id) {
            return;
        }
        for entry in due {
            let id = self.toasts.update(cx, |t, cx| {
                t.push_sticky(ToastLevel::Warning, entry.text.clone(), None, cx)
            });
            self.lasting_shown.insert(entry.kind, (entry.seq(), id));
        }
    }

    /// One sticky toast for all the tabs of this window that started in another folder than the one
    /// asked for ("3 tabs ..."), shown while the window is the one in use, replaced when the notes
    /// change and taken back when none is left.
    fn refresh_start_toast(&mut self, cx: &mut Context<Self>) {
        let texts: Vec<&str> = self.start_notes.iter().map(|n| n.text.as_str()).collect();
        let want = crate::stuck_folders::start_notes_text(&texts);
        if self.start_toast.as_ref().map(|(_, t)| t) == want.as_ref() {
            return;
        }
        if want.is_some() && crate::window_hub::active_window_id(cx) != Some(self.window_id) {
            return;
        }
        if let Some((id, _)) = self.start_toast.take() {
            self.toasts.update(cx, |t, cx| t.dismiss(id, cx));
        }
        if let Some(text) = want {
            let id = self.toasts.update(cx, |t, cx| {
                t.push_sticky(ToastLevel::Warning, text.clone(), None, cx)
            });
            self.start_toast = Some((id, text));
        }
    }

    /// A pane or tab was removed: its start-folder warning goes with it.
    fn drop_start_note(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        let before = self.start_notes.len();
        self.start_notes.retain(|n| n.pane != pane);
        if self.start_notes.len() != before {
            self.refresh_start_toast(cx);
        }
    }
    /// While the folder checks are stuck the entry says so; they end by themselves (the stuck helper
    /// finishes), so ask again every few seconds, until they are not.
    fn follow_stuck_checks(&mut self, full: bool, cx: &mut Context<Self>) {
        if !full {
            self.stuck_poll = None;
        } else if self.stuck_poll.is_none() {
            self.stuck_poll = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(crate::stuck_folders::RECHECK)
                        .await;
                    if this.update(cx, |t, cx| t.sync_lasting_status(cx)).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    /// The person closed a toast: if it was a lasting entry, it is closed for every window, and
    /// the quit-failure record it stood for is cleared (only now, so a window that closes before
    /// the person saw it leaves the record for the next start). A tab's start-folder warning is
    /// closed for that tab only.
    fn lasting_closed(&mut self, toast: u64, cx: &mut Context<Self>) {
        use crate::lasting_status::{self as ls, Kind};
        if self
            .start_toast
            .as_ref()
            .is_some_and(|(id, _)| *id == toast)
        {
            // Closed: every tab's warning is read.
            self.start_toast = None;
            self.start_notes.clear();
        }
        let Some(kind) = self
            .lasting_shown
            .iter()
            .find(|(_, (_, id))| *id == toast)
            .map(|(k, _)| *k)
        else {
            return;
        };
        self.lasting_shown.remove(&kind);
        let payload = ls::with_entries(cx, |e| {
            let p = e.get(kind).and_then(|x| x.payload.clone());
            e.acknowledge(kind);
            p
        });
        if kind == Kind::QuitFailure
            && let Some(shown) = payload
        {
            app::with_store(
                cx,
                move |s| {
                    if let Err(e) = s.store().update_settings(|st| {
                        crate::session_restore::clear_write_failed(&mut st.extra, &shown);
                    }) {
                        eprintln!("nekoterm: could not clear the session-file record: {e}");
                    }
                },
                |_, _, _| {},
            );
        }
        ls::changed(cx);
    }

    /// A pane's session said something worth a toast. A pane that is gone says nothing.
    fn pane_notice(&mut self, pane: PaneId, text: String, cx: &mut Context<Self>) {
        self.broadcast_reconcile(true, cx);
        self.stuck_folders_notice(cx);
        if self.ws.pane(pane).is_none() {
            return;
        }
        if crate::stuck_folders::is_start_folder_notice(&text) {
            // The tab started in another folder: it stays said (a sticky notice in the window in
            // use, now or when this window next is) and not only for a few seconds.
            self.start_notes.retain(|n| n.pane != pane);
            self.start_notes.push(StartNote { pane, text });
            self.refresh_start_toast(cx);
            return;
        }
        self.toast(ToastLevel::Warning, text, cx);
    }

    /// A program in `pane` set the clipboard (`OSC 52`). It is written only when that pane is the
    /// active one of the shown tab in the window that has focus (`osc52::write_allowed`), and a
    /// toast says so (one per pane per `SET_TOAST_GAP`, so a flood is one toast). Any other pane
    /// is refused: a background pane or tab must not replace what the user copied. That says so
    /// once per pane per `BLOCKED_TOAST_GAP`. No toast carries the text.
    fn pane_clipboard_write(
        &mut self,
        pane: PaneId,
        text: String,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let now = std::time::Instant::now();
        if !self.clipboard_write_allowed(pane, window) {
            if self.clip_blocked_toasts.allow(pane, now) {
                self.toast(
                    ToastLevel::Info,
                    crate::osc52::BLOCKED_TOAST.to_string(),
                    cx,
                );
            }
            return;
        }
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        if self.clip_set_toasts.allow(pane, now) {
            self.toast(ToastLevel::Info, crate::osc52::TOAST.to_string(), cx);
        }
    }

    /// Would an `OSC 52` write from `pane` reach the clipboard now (`osc52::write_allowed`)?
    fn clipboard_write_allowed(&self, pane: PaneId, window: &Window) -> bool {
        let focused_active = self.ws.tab_index_of(pane).is_some_and(|tab| {
            let zoomed = self.ws.tabs.get(tab).and_then(|t| t.zoomed);
            crate::tab_activity::on_screen(tab == self.ws.active, zoomed, pane)
                && self.ws.is_active(pane)
        });
        crate::osc52::write_allowed(focused_active, window.is_window_active())
    }

    /// `OSC 52` writes from `pane` were dropped (too large, or too fast). The toast does not say
    /// which tab, so it is shown only for the pane whose writes would be accepted, the one the
    /// user is looking at: a background tab's flood is not blamed on the visible one.
    fn pane_clipboard_dropped(
        &mut self,
        pane: PaneId,
        text: String,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.clipboard_write_allowed(pane, window) {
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
        if self.ws.is_active(pane) {
            self.maybe_refresh_git_branch(true, cx);
        }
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
                    tab: crate::share_chip::DOCK_BIT | v.entity_id().as_u64(),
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
            cancel_label: None,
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

    fn connect_pane_plain(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        self.connect_pane_with_opts(pane, false, false, true, window, cx)
    }

    fn connect_pane_with_mode(
        &mut self,
        pane: PaneId,
        fresh: bool,
        auto: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.connect_pane_with_opts(pane, fresh, auto, false, window, cx)
    }

    fn connect_pane_with_opts(
        &mut self,
        pane: PaneId,
        fresh: bool,
        auto: bool,
        plain: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dock_by_id(pane).is_some() {
            self.reconnect_dock_with_mode(pane, fresh, auto, window, cx);
            return;
        }
        self.broadcast_reconcile(true, cx);
        // A pane that is a tmux gateway ends tmux first (the question said so): its windows go
        // and the session keeps running, instead of the connection dropping under live tabs.
        if self.tmux_gateways.contains_key(&pane) {
            self.end_tmux_gateway(
                pane,
                tmux::TmuxEnd::Detached,
                tmux::AfterDetach::KeepView,
                window,
                cx,
            );
        }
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
        let Pane::Ssh(_) = &ps.view else { return };
        if crate::reconnect_group::should_stage(self.releasing_group, auto, fresh) {
            self.stage_group_reconnect(pane, cx);
        }
        let Some(ps) = self.ws.pane(pane) else {
            return;
        };
        let Pane::Ssh(v) = &ps.view else { return };
        // Only a request made now may restart this pane if it is still alive when the answer comes.
        // Do NOT mutate share state or detach from pool yet: if Unlock or "bookmark changed" is
        // cancelled, the live pane stays completely intact.
        v.update(cx, |v, cx| {
            if !auto {
                v.on_manual_reconnect(cx);
            }
            if plain {
                v.set_pending_plain_override(true);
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

    /// B1-6: the panes that dropped on the same connection as `leader` (tabs of this window), and
    /// the ones of the same bookmark in its tab, wait for it and reconnect over its new
    /// connection, so one press brings them all back with one set of questions.
    fn stage_group_reconnect(&mut self, leader: PaneId, cx: &mut Context<Self>) {
        let mut down = Vec::new();
        for (tab, t) in self.ws.tabs.iter().enumerate() {
            for id in t.all_panes() {
                if let Some(Pane::Ssh(v)) = self.ws.pane(id).map(|p| &p.view) {
                    let v = v.read(cx);
                    down.push(crate::reconnect_group::Down {
                        id,
                        conn: v.dropped_connection(),
                        place: v.group_bookmark().map(|b| (tab, b.to_string())),
                        eligible: v.joins_group_reconnect(),
                    });
                }
            }
        }
        let followers = crate::reconnect_group::followers_of(leader, &down);
        let who = self.ws.pane(leader).map(|p| p.title.clone());
        for &f in &followers {
            self.say_waiting(f, who.clone(), cx);
        }
        self.reconnect_waiting.stage(
            crate::reconnect_group::Trigger::Pane(leader),
            followers,
            Instant::now(),
        );
    }

    /// The banner line of a pane that waits for another one (or none when it stops waiting).
    fn say_waiting(&self, pane: PaneId, who: Option<String>, cx: &mut Context<Self>) {
        if let Some(Pane::Ssh(v)) = self.ws.pane(pane).map(|p| &p.view) {
            v.update(cx, |v, cx| v.set_waiting_for(who, cx));
        }
    }

    /// `pane` will not sign in (failed, cancelled, declined, closed): whoever waited for it stops.
    fn leader_gone(&mut self, pane: PaneId, key: Option<&String>, cx: &mut Context<Self>) {
        let mut gone = self.reconnect_waiting.leader_failed(pane, key);
        gone.extend(self.reconnect_waiting.forget_pane(pane));
        for f in gone {
            self.say_waiting(f, None, cx);
        }
    }

    /// `pane` signed in: whoever waited for it (or for its destination) reconnects now.
    fn release_reconnect_group(
        &mut self,
        pane: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Pane::Ssh(leader)) = self.ws.pane(pane).map(|p| p.view.clone()) else {
            return;
        };
        let key = leader.read(cx).group_key();
        let followers = self
            .reconnect_waiting
            .released_by(pane, &key, Instant::now());
        self.releasing_group = true;
        for f in followers {
            self.say_waiting(f, None, cx);
            match self.ws.pane(f).map(|p| p.view.clone()) {
                Some(Pane::Ssh(fv)) => {
                    if !fv.read(cx).joins_group_reconnect() {
                        continue;
                    }
                    if fv.read(cx).bookmark_id().is_some() {
                        // A bookmark joins the connection through the pool, like any other tab.
                        self.connect_pane_again(f, false, window, cx);
                    } else {
                        fv.update(cx, |fv, cx| fv.reconnect_over(&leader, window, cx));
                    }
                }
                Some(Pane::Notice(_)) => {
                    self.lease_donor = Some(pane);
                    self.reconnect_restored(f, window, cx);
                    self.lease_donor = None;
                }
                _ => {}
            }
        }
        self.releasing_group = false;
    }

    fn abort_auto_reconnect(&mut self, pane: PaneId, cx: &mut Context<Self>) {
        self.leader_gone(pane, None, cx);
        let Some(ps) = self.pane_any(pane) else {
            return;
        };
        // A tab that is waiting for a reconnect that will not come (unlock cancelled, the
        // bookmark question declined, the prepare failed) drops what the user granted for it.
        let view = ps.view.clone();
        view.notify_reconnect_question_open(cx);
        view.cancel_auto_reconnect(cx);
    }

    fn auto_reconnect_still_attempting(&self, pane: PaneId, cx: &gpui::App) -> bool {
        self.pane_any(pane)
            .is_some_and(|ps| ps.view.is_auto_reconnect_attempting(cx))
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

    /// A toast with an "Open folder" action.
    pub(crate) fn toast_open_folder(
        &mut self,
        level: ToastLevel,
        text: String,
        dir: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) {
        let text = crate::ui::display::message_text(&text);
        #[cfg(all(test, not(windows)))]
        self.toast_log.push(text.clone());
        let id = self.toasts.update(cx, |h, cx| {
            h.push_with_action(level, text, "Open folder".into(), cx)
        });
        self.folder_toasts.push((id, dir));
        if self.folder_toasts.len() > 8 {
            self.folder_toasts.remove(0);
        }
    }

    /// Once per app start, off the UI thread: sweep the edit folders of earlier runs. Files it
    /// recovered are said in one warning toast with Open folder (the first window to get here
    /// does it; the others find it claimed).
    fn start_edit_sweep(&mut self, cx: &mut Context<Self>) {
        // Tests run against the developer's real data folder: no sweep there.
        if cfg!(test) {
            return;
        }
        let Some(dir) = crate::files::edit_data_dir(cx) else {
            return;
        };
        if !crate::files::edit::claim_start_sweep() {
            return;
        }
        cx.spawn(async move |_this, cx| {
            let kept = dir.join("edit-kept");
            let report = cx
                .background_executor()
                .spawn(async move { crate::files::edit::run_start_sweep(&dir) })
                .await;
            if let Some(text) = crate::files::edit::sweep_toast_text(&report) {
                // Any open window shows it (the one that started the sweep may be gone); with
                // none open, the next window to start does.
                let shown = cx
                    .update(|cx| crate::window_hub::toast_open_folder_any_window(&text, &kept, cx))
                    .unwrap_or(false);
                if shown {
                    crate::files::edit::clear_markers(&report.markers);
                } else {
                    crate::files::edit::stash_sweep_toast(text, kept, report.markers);
                }
            }
        })
        .detach();
    }

    /// Once per app start: when the last run left a crash report, say so with a toast (the first
    /// window to get here does it).
    fn start_crash_offer(&mut self, cx: &mut Context<Self>) {
        // Tests run against the developer's real data folder.
        if cfg!(test) || !crate::crash_report::claim_offer() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let there = cx
                .background_executor()
                .spawn(async move { crate::crash_report::pending_in_data_dir() })
                .await;
            if !there {
                return;
            }
            let shown = this.update(cx, |r, cx| {
                if r.closing_window {
                    crate::crash_report::release_offer();
                    return false;
                }
                let id = r.toasts.update(cx, |t, cx| {
                    t.push_sticky(
                        ToastLevel::Warning,
                        crate::crash_report::OFFER_TEXT.to_string(),
                        Some(crate::crash_report::ACTION.to_string()),
                        cx,
                    )
                });
                r.crash_toast = Some(id);
                true
            });
            // The window went away first: another one offers it.
            if !shown.unwrap_or(false) {
                crate::crash_report::release_offer();
            }
        })
        .detach();
    }

    /// A sweep message no window could show before: this window does now.
    fn show_stashed_sweep_toast(&mut self, cx: &mut Context<Self>) {
        if let Some((text, dir, markers)) = crate::files::edit::take_sweep_toast() {
            self.toast_open_folder(ToastLevel::Warning, text, dir, cx);
            crate::files::edit::clear_markers(&markers);
        }
    }

    /// Whether this window is closing (a toast shown in it would go with it).
    pub(crate) fn is_closing(&self) -> bool {
        self.closing_window
    }

    fn toast(&mut self, level: ToastLevel, text: String, cx: &mut Context<Self>) {
        // Toasts carry text from servers, files and errors: one line, no control or bidi characters, capped.
        let text = crate::ui::display::message_text(&text);
        #[cfg(all(test, not(windows)))]
        self.toast_log.push(text.clone());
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
                self.set_widgets_visible(false, cx);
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
        self.follow_tmux_row_height();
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
            if let Some(ps) = self.ws.pane(id) {
                ps.view.set_viewport_size(sz, now, window, cx);
            }
        }
        self.tmux_size_shown_tab(window, cx);
    }

    /// Notify tmux of the shown virtual tab's overall viewport grid size (debounced and guarded
    /// against inbound layout apply oscillation inside `TmuxController`).
    pub(super) fn tmux_size_shown_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.ws.tabs.get(self.ws.active).map(|t| t.id) else {
            return;
        };
        if !self.is_tmux_tab(tab_id) {
            return;
        }
        let area = self.tile_box(window);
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

    /// The OS title of the window: the application, "Window N" while more than one window is open
    /// (the number the Move-to-window menu uses) and the active pane's working directory. A title
    /// set by the shell or the server (OSC 0/2) labels its tab only: it is untrusted text and
    /// often noise. Run again for every window when a window opens or closes (`window_hub`).
    pub(crate) fn sync_os_title(&self, window: &mut Window, cx: &mut Context<Self>) {
        let dir = self
            .ws
            .active_pane()
            .and_then(|(_, p)| p.view.terminal(cx))
            .and_then(|t| t.read(cx).shown_dir());
        window.set_window_title(&crate::shell_ui::window_title(
            dir.as_ref(),
            crate::shell_ui::home_text().as_deref(),
            crate::window_hub::window_title_number(window, cx),
        ));
    }

    fn finish_title_refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Every path that renames or moves a tab or pane ends here, after the titles are set.
        self.sync_share_roster(cx);
        self.sync_os_title(window, cx);
        self.sync_quick_drawer_bookmark(cx);
        // What the window is called in the Move-to-window menu: the title of the main-row entry
        // that holds the active tab (a tmux session's title, not its window's name), as the tab
        // bar shows it, and the count of the entries the main row shows (a session is one).
        let (main_specs, main_active, _) = self.picker_list(cx);
        let titles: Vec<String> = main_specs.iter().map(|s| s.title.clone()).collect();
        let tab_title = tab_menu::window_meta_title(&titles, main_active);
        let entries = main_specs.len();
        crate::window_hub::update_window_meta(window, tab_title, entries, cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    pub(super) fn set_settings(&mut self, settings: Arc<AppSettings>) {
        self.toolbar_cfg = Arc::new(nekoterm_store::toolbar::load_from_settings(&settings));
        self.settings = settings;
    }

    pub(super) fn sync_pane_visibility(&self, cx: &mut Context<Self>) {
        let active_tab = self.ws.active;
        let mut term_updates = Vec::new();
        let mut ssh_updates = Vec::new();
        let mut rd_updates = Vec::new();
        for (ti, tab) in self.ws.tabs.iter().enumerate() {
            let on_tab = ti == active_tab;
            let zoomed = tab.zoomed;
            for id in tab.all_panes() {
                if let Some(ps) = self.ws.pane(id) {
                    let vis = crate::tab_activity::on_screen(on_tab, zoomed, id);
                    if let Some(tv) = ps.view.terminal(cx) {
                        term_updates.push((tv, vis));
                    }
                    match &ps.view {
                        Pane::Ssh(v) => ssh_updates.push((v.clone(), vis)),
                        Pane::RemoteDesktop(v) => rd_updates.push((v.clone(), vis)),
                        _ => {}
                    }
                }
            }
        }
        for (tv, vis) in term_updates {
            tv.update(cx, |v, cx| v.set_visible(vis, cx));
        }
        for (v, vis) in ssh_updates {
            v.update(cx, |v, cx| v.set_visible(vis, cx));
        }
        for (v, vis) in rd_updates {
            v.update(cx, |v, cx| v.set_visible(vis, cx));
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
        let tmux_gateway = self.tmux_gateway_of_pane(pane_id);
        let label = match tmux_gateway {
            Some(_) => self
                .tmux_pane_origin(pane_id, ps, cx)
                .map_or_else(|| ps.stable_label(cx), |(_, label)| label),
            None => ps.stable_label(cx),
        };
        let host_token = if ps.private {
            None
        } else if let Some(gw) = tmux_gateway {
            // The host is the gateway's, so rows of one host group together.
            self.ws.pane(gw).and_then(|g| g.view.remote_host_token(cx))
        } else {
            ps.view.remote_host_token(cx)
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

    /// The tab shown now with its panes, taken before something may change which tab that is
    /// (`on_shown_tab_changed`).
    pub(super) fn shown_tab(&self) -> Option<ShownTab> {
        self.ws.tabs.get(self.ws.active).map(|t| ShownTab {
            id: t.id,
            panes: t.all_panes(),
        })
    }

    /// The one place the work of a change of the shown tab is done, for `select`, a dock that
    /// takes the shown tab into another tab, and a pane that moves to another tab or a new one:
    /// a drag of a pane is cancelled, tmux's remembered window follows, the tab left gives up its
    /// cached text shapes, a theme preview (it belongs to the tab it was shown on) is dropped,
    /// and the tab shown before is recorded for `drag_partner_tab`. `prev`: [`Root::shown_tab`]
    /// from before the change. True when the shown tab is another one now.
    pub(super) fn on_shown_tab_changed(
        &mut self,
        prev: Option<ShownTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.cancel_pane_drag(window, cx);
        self.note_tmux_selection();
        let now = self.ws.tabs.get(self.ws.active).map(|t| t.id);
        let Some(prev) = prev.filter(|p| Some(p.id) != now) else {
            return false;
        };
        self.shown_tabs_seen = (now, Some(prev.id));
        for id in prev.panes {
            if let Some(v) = self.ws.pane(id).and_then(|p| p.view.terminal(cx)) {
                v.update(cx, |v, cx| v.evict_cached_shapes(cx));
            }
        }
        if self.preview.is_some() {
            self.preview = None;
            self.note_preview_dropped(cx);
            self.refresh_palette(window, cx);
        }
        self.maybe_refresh_git_branch(false, cx);
        true
    }

    fn select(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let shown_before = self.shown_tab();
        self.select_from(shown_before, idx, window, cx);
    }

    /// [`Root::select`] when the workspace moved `active` already (a tab closed, moved away or
    /// was inserted): `shown_before` is [`Root::shown_tab`] from before that, so the hook sees
    /// the real change.
    fn select_from(
        &mut self,
        shown_before: Option<ShownTab>,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if idx >= self.ws.tabs.len() {
            return;
        }
        self.ws.active = idx;
        self.on_shown_tab_changed(shown_before, window, cx);
        self.sync_pane_visibility(cx);
        self.broadcast_reconcile(true, cx);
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
        let (title, panes, tab_id, pinned) = (t.title.clone(), t.all_panes(), t.id, t.pinned);
        // Titles of the panes whose session is still running (already sanitised at the boundary).
        // An attached tmux gateway is not one of them: closing it detaches tmux, whose session
        // keeps running on the server.
        let tmux = self.tmux_detached_tabs(&[tab_id]);
        let live: Vec<String> = self.live_session_titles(Some(&[idx]), cx);
        let mut panes_for_transfers = panes.clone();
        if self.is_last_main_row_tab(tab_id) {
            panes_for_transfers.extend(self.docks.iter().map(|d| d.id));
        }
        let transfers = self.transfers_note(&panes_for_transfers, cx);
        if pinned
            || (self.settings.confirm_on_close && (!live.is_empty() || tmux > 0))
            || transfers.is_some()
        {
            let this = cx.entity();
            let n = panes.len();
            let tmux_window = self.tmux_virtual_tab(tab_id).is_some();
            let mut message = if pinned && live.is_empty() && tmux == 0 {
                format!("\"{title}\" is pinned. Closing it removes the tab.")
            } else {
                let base = tab_menu::tab_close_message(&title, n, live.len(), tmux, tmux_window);
                if pinned {
                    format!("This tab is pinned. {base}")
                } else {
                    base
                }
            };
            if !live.is_empty()
                && let Some(s) = tab_menu::tmux_close_sentence(tmux)
            {
                message = format!("{message} {s}");
            }
            if let Some(note) = &transfers {
                message = format!("{message} {note}");
            }
            let spec = app::ConfirmSpec {
                title: if pinned {
                    "Close pinned tab?".into()
                } else {
                    "Close this tab?".into()
                },
                message,
                confirm_label: "Close tab".into(),
                cancel_label: None,
                danger: true,
                starts_on_confirm: !pinned && transfers.is_none(),
                // The dialog remembers the tab's identity, not its position: it closes every pane
                // the tab has when the answer comes (one that was split off meanwhile included,
                // one that closed meanwhile is simply gone). One dialog covers every pane.
                unattended: false,
                quiet_period: false,
                alt: None,
                details: if n > 1 {
                    tab_menu::running_detail_lines(&live)
                } else {
                    Vec::new()
                },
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
                    None if self.tmux_detaches_on_close(id) => format!(
                        "Closing \"{title}\" detaches tmux; its session keeps running on the server."
                    ),
                    None => format!(
                        "\"{title}\" still has a running session. Closing the pane ends it."
                    ),
                },
                confirm_label: "Close pane".into(),
                cancel_label: None,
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
            self.maybe_refresh_git_branch(false, cx);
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
        if self.tmux_gateways.contains_key(&id) {
            self.end_tmux_gateway(
                id,
                tmux::TmuxEnd::GatewayClosed,
                tmux::AfterDetach::KeepView,
                window,
                cx,
            );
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

    /// The titles of the live sessions a close ends: the one list behind the count and the
    /// detail lines of every close and quit question. `tabs` are workspace places: the sessions
    /// of those tabs (a tab close or a batch close); None is the whole window (a window close or
    /// a quit). An attached gateway is not one: closing it detaches tmux
    /// ([`Self::tmux_detached_count`]). The panes mirrored from a session's tmux windows are not
    /// ended by closing the window or quitting (they detach with the session), but closing the tab
    /// of a window kills the window, so there they count.
    pub(crate) fn live_session_titles(
        &self,
        tabs: Option<&[usize]>,
        cx: &gpui::App,
    ) -> Vec<String> {
        let mut out = Vec::new();
        let mut add = |panes: Vec<(PaneId, &PaneState)>, mirrored_end: bool| {
            for (id, p) in panes {
                if !self.tmux_detaches_on_close(id)
                    && (mirrored_end || !self.is_tmux_pane(id))
                    && p.view.needs_close_question(cx)
                {
                    out.push(p.title.clone());
                }
            }
        };
        match tabs {
            Some(places) => {
                for &i in places {
                    add(self.ws.panes_of(i), true);
                }
            }
            None => add(self.ws.panes().collect(), false),
        }
        out
    }

    /// The tabs of this window that hold an attached tmux gateway: closing the window detaches
    /// them, their tmux sessions keep running on the server. Counted in tabs, as the question
    /// says "in N tabs".
    pub(crate) fn tmux_detached_count(&self) -> usize {
        self.tmux_detached_tabs(
            self.ws
                .tabs
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>()
                .as_slice(),
        )
    }

    /// How many of the tabs `ids` hold an attached tmux gateway.
    pub(crate) fn tmux_detached_tabs(&self, ids: &[u64]) -> usize {
        tab_menu::tabs_with_any(ids.iter().filter_map(|&id| {
            let idx = self.ws.tab_index_by_id(id)?;
            Some(
                self.ws
                    .panes_of(idx)
                    .into_iter()
                    .map(|(p, _)| self.tmux_detaches_on_close(p))
                    .collect::<Vec<_>>(),
            )
        }))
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
        crate::update::restore::records_of_window(self.closing_window, || self.restore_records(cx))
    }

    pub(crate) fn open_quit_confirm(
        &mut self,
        title: String,
        message: String,
        confirm_label: String,
        install: bool,
        starts_on_confirm: bool,
        details: Vec<crate::binding_trust::DetailLine>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let spec = app::ConfirmSpec {
            title,
            message,
            confirm_label,
            cancel_label: None,
            danger: true,
            starts_on_confirm,
            unattended: false,
            quiet_period: false,
            alt: None,
            details,
            require_phrase: None,
            then: std::rc::Rc::new(move |_window, cx| {
                cx.defer(move |cx| {
                    crate::window_hub::quit_now_all(install, cx);
                });
            }),
        };
        self.open_close_question(spec, window, cx);
    }

    /// Open a question about closing, unless the one asked before is still up: two clicks on the
    /// close button in one turn must not stack two dialogs.
    fn open_close_question(
        &mut self,
        spec: app::ConfirmSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if question_already_open(self.close_question, self.modals.iter().map(|m| m.id)) {
            return;
        }
        self.close_question = self.open_dialog_id(DialogKind::Confirm(spec), window, cx);
    }

    /// Close button on this OS window: closing a non-last window only closes this window (asking
    /// confirmation only for running sessions/transfers in THIS window, never quitting the app);
    /// closing the last window runs app-wide quit confirmation across all windows.
    fn request_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.closing_window || crate::window_hub::is_quitting(cx) {
            return;
        }
        if crate::tray::should_minimize_to_tray(
            crate::visor::minimize_to_tray(&self.settings),
            crate::window_hub::tray_active(cx),
            crate::window_hub::is_quitting(cx),
        ) {
            // Hiding stops nothing: a multi-host run goes on, as the sessions do.
            crate::window_hub::hide_window_to_tray(window, cx);
            return;
        }
        let wid = self.window_id;
        if crate::window_hub::is_last_window(wid, cx) {
            cx.defer(move |cx| {
                crate::window_hub::request_app_quit(false, wid, cx);
            });
            return;
        }
        let live_titles = self.live_session_titles(None, cx);
        let live = live_titles.len();
        let tmux = self.tmux_detached_count();
        let transfers = self.unfinished_transfers(cx).note();
        if (self.settings.confirm_on_close && live + tmux > 0) || transfers.is_some() {
            let this = cx.entity();
            let mut message = tab_menu::window_close_message(live, tmux);
            if let Some(note) = &transfers {
                message = format!("{message} {note}").trim().to_string();
            }
            let spec = app::ConfirmSpec {
                title: "Close this window?".into(),
                message,
                confirm_label: "Close window".into(),
                cancel_label: None,
                danger: true,
                starts_on_confirm: transfers.is_none(),
                unattended: false,
                quiet_period: false,
                alt: None,
                details: tab_menu::running_detail_lines(&live_titles),
                require_phrase: None,
                then: std::rc::Rc::new(move |window, cx| {
                    this.update(cx, |r, cx| {
                        if cx.has_global::<crate::window_hub::AppRuntime>()
                            && crate::window_hub::is_last_window(r.window_id, cx)
                        {
                            cx.defer(|cx| {
                                crate::window_hub::quit_now_all(false, cx);
                            });
                        } else {
                            r.close_window_preserving_app(window, cx);
                        }
                    });
                }),
            };
            self.open_close_question(spec, window, cx);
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
        if cx.has_global::<crate::window_hub::AppRuntime>()
            && crate::window_hub::is_last_window(self.window_id, cx)
        {
            cx.defer(|cx| {
                crate::window_hub::quit_now_all(false, cx);
            });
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
        self.cancel_multi_runs(cx);
        // Collect pane grants BEFORE detaching tmux gateways so child panes still resolve their
        // gateway bookmark, then fail closed any MCP approval modals hosted in this window so the
        // next queued approval immediately promotes to another open window.
        let closing_panes: Vec<(u64, Option<String>)> = self
            .ws
            .panes()
            .map(|(id, _)| (id.raw(), self.mcp_resolved_bookmark_id(id, cx)))
            .collect();
        let mcp_approvals: Vec<u64> = self
            .modals
            .iter()
            .filter_map(|m| match m.role {
                ModalRole::McpApproval(aid) => Some(aid),
                _ => None,
            })
            .collect();
        self.modals
            .retain(|m| !matches!(m.role, ModalRole::McpApproval(_)));
        for aid in mcp_approvals {
            crate::mcp_bridge::on_approval_modal_closed(aid, false, cx);
        }
        for (pid, bm) in closing_panes {
            crate::mcp_bridge::on_pane_closed(pid, bm.as_deref(), cx);
        }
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
                // Files kept for an unsent edit: another window says so (this one is going). With
                // none, the folder keeps its marker and the next start says it. Deferred: this
                // window is being updated now and cannot be asked whether it is closing.
                if let Some((text, dir)) = f.update(cx, |f, _| f.take_kept_on_close()) {
                    crate::window_hub::announce_kept_on_close(text, dir, cx);
                }
            }
        }
        waits
    }

    // ---------------------------------------------------------------- tab tear-off & transfer

    fn tear_off_tab_by_id(&mut self, tab_id: u64, _window: &mut Window, cx: &mut Context<Self>) {
        // A tmux session with its windows is one tab of the main row.
        if self.main_row_tab_ids().len() <= 1 {
            self.toast(
                ToastLevel::Info,
                "This is the only tab in this window.".into(),
                cx,
            );
            return;
        }
        if let Some(why) = self.tab_move_refusal(tab_id) {
            self.toast(ToastLevel::Info, why.message(), cx);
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
            && self.tab_move_refusal(tab_id).is_none()
            && self.main_row_tab_ids().len() > 1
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
        // The same refusal as the move itself (`tab_move`): the overlay never offers a drop that
        // would be refused.
        if self.closing_window || !self.modals.is_empty() || self.tab_move_refusal(tab_id).is_some()
        {
            return None;
        }
        let idx = self.ws.tab_index_by_id(tab_id)?;
        let headers = self.tab_dock_headers(tab_id, cx);
        Some((
            crate::ui::dock::effective_source_layout(&self.ws.tabs[idx]),
            headers,
        ))
    }

    /// Whether closing `tab_id` leaves the window with no tab: it is the only tab of the main row
    /// (a tmux session's windows are not tabs there; closing the session's entry closes them too).
    fn is_last_main_row_tab(&self, tab_id: u64) -> bool {
        self.main_row_tab_ids() == [tab_id]
    }

    pub(crate) fn has_active_docked_transfers_on_last_tab(&self, cx: &gpui::App) -> bool {
        if self.main_row_tab_ids().len() > 1 {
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
        if self.tmux_refuses_move(&[target], &[self.ws.tabs[to].id]) {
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
        if self.closing_window || !self.modals.is_empty() || self.tab_move_refusal(tab_id).is_some()
        {
            return None;
        }
        let old_idx = self.ws.tab_index_by_id(tab_id)?;
        let old_active = self.ws.active;
        // The tab to show when this one is shown now and leaves: its neighbour in the main row (or
        // in its session's second row), so a hidden window tab is never picked by its place among
        // the workspace's tabs. Closing a tab chooses the same way.
        let successor = (old_idx == old_active)
            .then(|| self.tmux_successor_after_close(&[tab_id]))
            .flatten();
        let shown_before = self.shown_tab();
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
            if let Pane::Ssh(v) = &state.view {
                v.update(cx, |v, cx| v.set_waiting_for(None, cx));
            }
        }

        // Clean up source window per-pane bookkeeping.
        for id in &moved_ids {
            self.leader_gone(*id, None, cx);
            self.pending.drop_pane(*id);
        }
        if self
            .asked_in_window
            .as_ref()
            .is_some_and(|(p, _, _)| moved_ids.contains(p))
        {
            self.asked_in_window = None;
        }
        // The Files view's records of these panes, and the docked browsers of hosts that have no
        // pane left here, go along (`tab_move`).
        let files = self.take_moved_files(&moved_ids, &detached, window, cx);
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
            // No `reap_docks` here: a move is not a close, so it never closes or asks about a
            // browser (`take_moved_files` decided the fate of the moved hosts' ones).
            if !preview_survives_close(old_idx, old_active) && self.preview.take().is_some() {
                self.note_preview_dropped(cx);
                self.refresh_palette(window, cx);
            }
            let to = successor
                .and_then(|id| self.ws.tab_index_by_id(id))
                .unwrap_or(self.ws.active);
            self.select_from(shown_before, to, window, cx);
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
                files,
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
        // `insert_tab` makes the new tab the active one: the hook needs the tab shown before it.
        let shown_before = self.shown_tab();
        for (id, state) in &mut bundle.detached.panes {
            let sub =
                self.subscribe_pane(*id, &state.view, state.history_target.as_ref(), window, cx);
            state._sub = Some(sub);
        }
        let idx = self.ws.insert_tab(bundle.detached, slot);
        let inserted_tab_id = self.ws.tabs[idx].id;
        if let Some((target, dir)) = dock
            && !self.dock_tab_onto_from(
                shown_before.clone(),
                inserted_tab_id,
                target,
                dir,
                window,
                cx,
            )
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
                            pinned: false,
                            group_id: None,
                        },
                        panes: Default::default(),
                        came_from_tab_name: Vec::new(),
                    });
            for (_, state) in &mut rolled_back.panes {
                state._sub = None;
            }
            if !self.ws.is_empty() {
                let restore_idx = prev_active.min(self.ws.tabs.len() - 1);
                self.select_from(shown_before, restore_idx, window, cx);
            }
            cx.notify();
            return Err(Box::new(crate::window_hub::TabTransferBundle {
                detached: rolled_back,
                quick_saves: bundle.quick_saves,
                asks: bundle.asks,
                files: bundle.files,
            }));
        }
        let recheck = self.quick_saves.insert_entries(bundle.quick_saves);
        for id in recheck {
            self.quick_established(id, cx);
        }
        self.adopt_moved_files(bundle.files, window, cx);
        self.x11_asks.extend(bundle.asks.x11);
        self.agent_fwd_asks.extend(bundle.asks.agent_fwd);
        if dock.is_none() {
            self.select_from(shown_before, idx, window, cx);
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
    pub(crate) fn render_count_for_test(&self) -> usize {
        self.render_count.get()
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn status_bar_render_count_for_test(&self, cx: &gpui::App) -> usize {
        self.status_bar.read(cx).render_count()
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
    pub(crate) fn bg_cache_for_test(&mut self) -> &mut crate::bg_image::Cache {
        &mut self.bg_cache
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn known_quick_commands_for_test(&self) -> &std::collections::HashSet<String> {
        &self.known_quick_commands
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn toasts_entity_id_for_test(&self) -> gpui::EntityId {
        self.toasts.entity_id()
    }

    /// Every toast this root pushed, oldest first (a push the queue merged with an identical
    /// one still counts).
    #[cfg(all(test, not(windows)))]
    pub(crate) fn toast_texts_for_test(&self) -> Vec<String> {
        self.toast_log.clone()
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
    pub(crate) fn set_tmux_mode_for_test(
        &mut self,
        mode: crate::tmux_ui::TmuxCcMode,
        cx: &mut Context<Self>,
    ) {
        let mut s = (*self.settings).clone();
        crate::tmux_ui::set_mode(&mut s, mode);
        self.set_settings(Arc::new(s));
        cx.notify();
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn enable_status_bar_for_test(&mut self, on: bool, cx: &mut Context<Self>) {
        let mut s = (*self.settings).clone();
        crate::status_bar::set_enabled(&mut s, on);
        self.set_settings(Arc::new(s));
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

    /// This window is closing, as `begin_window_shutdown` marks it.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn set_closing_for_test(&mut self) {
        self.closing_window = true;
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn window_id_for_test(&self) -> gpui::WindowId {
        self.window_id
    }

    /// A drop upload waiting for a host's browser: an unfinished transfer of this window.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn queue_drop_upload_for_test(&mut self) {
        self.pending_drop_uploads
            .entry(files_toggle::HostKey::Target {
                user: "ops".into(),
                host: "web.example".into(),
                port: 22,
                private: false,
            })
            .or_default()
            .push(left::PendingDropUpload {
                expected_dest: nekoterm_store::Destination::new("web.example", 22, "ops"),
                target_dir: Some("/tmp".into()),
                paths: vec![std::path::PathBuf::from("/local/file.txt")],
                route: crate::transfer_strip::StripRoute::Server(None),
            });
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
        let theme = self.renderer_theme(&tid, &settings);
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
            keyed_address: None,
            degraded_secrets: false,
            external: Default::default(),
            ext_unattended: false,
            force_new_connection: false,
            reuse_lease: None,
            retargets: Default::default(),
            resilient: None,
            plain: false,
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
    pub(crate) fn tab_drag_hover_is_dock_for_test(&self) -> bool {
        matches!(
            self.tab_drag_hover,
            Some(tab_menu::TabDragHover::Dock { .. })
        )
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
            .filter_map(|(_, p)| p.view.host_key(cx))
            .collect();
        let orphaned_queued =
            queued_uploads_without_remaining_host(&self.pending_drop_uploads, &remaining_hosts);
        if orphaned_queued > 0 {
            all.push(board::CloseDecision::Close.with_extra_queued(orphaned_queued));
        }
        UnfinishedTransfers {
            sftp: all,
            inband: count_active_inband_transfers(&self.ws, panes, cx),
        }
        .note()
    }

    /// Every unfinished transfer of this window, of all kinds: file browser transfers, queued
    /// drop uploads and in-band sessions. The one source of the tab-less questions (close this
    /// window, quit); a quit adds it up over all windows.
    pub(crate) fn unfinished_transfers(&self, cx: &gpui::App) -> UnfinishedTransfers {
        let ids: Vec<PaneId> = self.ws.panes().map(|(id, _)| id).collect();
        UnfinishedTransfers {
            sftp: self.transfer_close_decisions(cx),
            inband: count_active_inband_transfers(&self.ws, &ids, cx),
        }
    }
}

/// What closing a window, or quitting, would cut short, by kind. Any of it forces the question
/// whatever "confirm on close" says.
#[derive(Debug, Default)]
pub(crate) struct UnfinishedTransfers {
    /// File browser transfers and queued drop uploads.
    pub(crate) sftp: Vec<board::CloseDecision>,
    /// Terminals with an active in-band (escape-sequence) transfer.
    pub(crate) inband: usize,
}

impl UnfinishedTransfers {
    pub(crate) fn add(&mut self, other: UnfinishedTransfers) {
        self.sftp.extend(other.sftp);
        self.inband += other.inband;
    }

    /// The sentences for the confirmation, or None when nothing is unfinished.
    pub(crate) fn note(&self) -> Option<String> {
        let sftp_note = match board::CloseDecision::merge(self.sftp.iter().cloned()) {
            board::CloseDecision::Close => None,
            ask => Some(ask.describe(crate::files::SHUTDOWN_BOUND.as_secs())),
        };
        let inband_note = crate::inband_ui::InbandPaneState::close_warning_for_count(self.inband);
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
            // Unsent edits it kept: the same warning, with Open folder, as when the link goes down.
            if let Some((text, dir)) = f.update(cx, |f, _| f.take_kept_on_close()) {
                crate::files::edit::mark_announced(&dir);
                self.toast_open_folder(ToastLevel::Warning, text, dir, cx);
            }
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

    /// Push a captured tab onto the bounded per-window Undo Close Tab stack.
    fn push_closed_tab(&mut self, tab: crate::session_restore::RestoredTab) {
        if self.closed_tabs.len() >= MAX_CLOSED_TABS {
            self.closed_tabs.pop_front();
        }
        self.closed_tabs.push_back(tab);
    }

    /// Reopen the most recently closed tab in this window (`Action::ReopenClosedTab`).
    /// Skips any unlaunchable entries and toasts if the stack drains without opening anything.
    pub(super) fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(tab) = self.closed_tabs.pop_back() {
            if self.launch_restored_tab(tab, window, cx).is_some() {
                self.schedule_session_save(cx);
                return;
            }
        }
        self.toast(
            ToastLevel::Info,
            "No recently closed tabs to reopen.".into(),
            cx,
        );
    }

    /// Close a tab: each of its panes closes, and the last one takes the tab with it.
    fn close_tab(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        // One batch: the tab and all its panes leave the workspace together (nothing is re-laid-out
        // or resized on the way out), their sessions end when the states drop, and sizes, titles
        // and focus are settled once, for what is left.
        let Some(tab_id) = self.ws.tabs.get(idx).map(|t| t.id) else {
            return;
        };
        // Remember before `prepare_close_tab_for_tmux` forgets a virtual tmux tab from the
        // controller so a virtual tmux window tab is never recorded for Undo Close Tab.
        let was_tmux_tab = self.is_tmux_tab(tab_id);
        // The tab to show if this one is shown now: for a tmux window, its neighbour in the
        // session's second row. Asked before the close goes to tmux: the window's controller
        // forgets a window the user closed at once (`prepare_close_tab_for_tmux`).
        let shown = self.ws.tabs.get(self.ws.active).map(|t| t.id) == Some(tab_id);
        let window_successor = (shown && was_tmux_tab)
            .then(|| self.tmux_successor_after_close(&[tab_id]))
            .flatten();
        self.prepare_close_tab_for_tmux(tab_id, window, cx);
        // Re-resolve index by `tab_id` because detaching a gateway tab closed its virtual tabs first.
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return;
        };
        // Any other tab (a gateway's included, its windows torn down by now): its neighbour in
        // the main row.
        let successor = window_successor.or_else(|| {
            (self.ws.tabs.get(self.ws.active).map(|t| t.id) == Some(tab_id))
                .then(|| self.tmux_successor_after_close(&[tab_id]))
                .flatten()
        });
        self.cancel_pane_drag(window, cx);
        let old_active = self.ws.active;
        let typing_in = (idx == old_active)
            .then(|| self.ws.active_pane_id())
            .flatten();
        let shown_before = self.shown_tab();
        let undo_tab = (!was_tmux_tab)
            .then(|| self.capture_tab_for_undo(idx, cx))
            .flatten();
        let removed = self.ws.close_tab(idx);
        if removed.is_empty() {
            return;
        }
        if let Some(tab) = undo_tab {
            self.push_closed_tab(tab);
        }
        let ids: Vec<(PaneId, bool, Option<String>)> = removed
            .iter()
            .map(|(id, st)| (*id, st.private, st.live_bookmark_id(cx).map(str::to_string)))
            .collect();
        for (_, st) in &removed {
            self.track_cleanup(&st.view, window, cx);
        }
        drop(removed);
        for (id, was_private, bm) in &ids {
            crate::mcp_bridge::on_pane_closed(id.raw(), bm.as_deref(), cx);
            crate::window_hub::fleet_pane_ended(Some(self.window_id), *id, *was_private, cx);
        }
        if let Some(a) = typing_in {
            self.broadcast_active_closed(a, cx);
        }
        self.broadcast_reconcile(false, cx);
        for (id, _, _) in ids {
            self.leader_gone(id, None, cx);
            self.pending.drop_pane(id);
            self.drop_start_note(id, cx);
        }
        self.prune_marks();
        self.prune_quick_saves();
        self.sync_unlock_dialog(window, cx);
        if !self.ws.is_empty() {
            self.reap_docks(window, cx);
        }
        self.after_tab_removed(shown_before, idx, old_active, successor, window, cx);
        self.schedule_session_save(cx);
    }

    /// The tab at `tab` is gone (its last pane closed, or it was closed as a batch): quit when it was
    /// the last tab, else pick the tab that is shown now.
    fn after_tab_removed(
        &mut self,
        shown_before: Option<ShownTab>,
        tab: usize,
        old_active: usize,
        successor: Option<u64>,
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
        // A shown tmux window that closed hands over to its neighbour in the second row.
        let to = successor
            .and_then(|id| self.ws.tab_index_by_id(id))
            .unwrap_or(self.ws.active);
        self.select_from(shown_before, to, window, cx);
    }

    /// The primitive for closing a session. Dropping the pane's state drops its view and
    /// terminal, which ends the session. A pane that is already gone is a no-op, so a late
    /// callback cannot close anything else. Closing a tab's last pane closes the tab.
    fn close_pane(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        self.close_pane_with_undo(id, true, window, cx);
    }

    fn close_pane_with_undo(
        &mut self,
        id: PaneId,
        record_undo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.leader_gone(id, None, cx);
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
        let successor = if was_active {
            let active_tab = self.ws.tabs.get(old_active).map(|t| t.id);
            active_tab.and_then(|t| self.tmux_successor_after_close(&[t]))
        } else {
            None
        };
        let shown_before = self.shown_tab();
        let undo_tab = record_undo
            .then(|| {
                self.ws
                    .tab_index_of(id)
                    .filter(|&i| self.ws.tabs[i].pane_count() == 1)
                    .and_then(|i| self.capture_tab_for_undo(i, cx))
            })
            .flatten();
        let Some((state, fate)) = self.ws.close_pane(id) else {
            return;
        };
        if matches!(fate, TabFate::Removed { .. })
            && let Some(tab) = undo_tab
        {
            self.push_closed_tab(tab);
        }
        self.tmux_entry.forget(id);
        self.drop_start_note(id, cx);
        // A tmux pane closed here: tmux is asked to kill it, and when it was its tab's last pane
        // the window's tab is closed by the user as well (both, never one or the other).
        self.tmux_close_pane_by_user(id, cx);
        if let TabFate::Removed { tab_id, .. } = &fate {
            self.tmux_close_tab_by_user(*tab_id, cx);
        }
        let was_private = state.private;
        if was_private {
            state.flight.borrow_mut().clear();
        }
        let closed_bookmark_id = state.live_bookmark_id(cx).map(str::to_string);
        // The tree, the map, the active pane and the zoom were updated together by the
        // workspace; dropping the state ends the session and releases the view. A file browser's
        // transfers are cancelled first (its clean-up is remembered for a quit that follows).
        self.track_cleanup(&state.view, window, cx);
        drop(state);
        crate::mcp_bridge::on_pane_closed(id.raw(), closed_bookmark_id.as_deref(), cx);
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
            TabFate::Removed { tab, .. } => {
                self.after_tab_removed(shown_before, tab, old_active, successor, window, cx)
            }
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
        // Steps through the main row: a tmux session counts once, its windows are not stops.
        let rows = self.tmux_rows();
        if let Some(pos) = crate::ui::tmux_rows::step_main(&rows, delta) {
            let id = self.ws.tabs[rows.main[pos].tab_index].id;
            self.select_main_entry(id, window, cx);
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
        self.bottom_drawer_visible() && self.drawer_focus_handle(cx).contains_focused(window, cx)
    }

    fn any_fleet_diff_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.fleet_diff_panel
            .read(cx)
            .focus_handles()
            .into_iter()
            .chain(self.flight_panel.read(cx).focus_handles())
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
            self.bottom_drawer_visible(),
        )
    }

    /// The one function that records where the user put the keyboard. Called by every press and
    /// drop in a region, and by the keyboard moves that carry it between layers
    /// (`apply_intent`). Gpui focus is moved to follow it by `sync_focus`, which the caller
    /// runs (or defers, from inside an event handler that has not finished yet).
    fn set_key_home(&mut self, home: Home) -> bool {
        let changed = self.key_home != home;
        self.key_home = home;
        // The user took the keyboard somewhere else: "Open files" no longer owns it.
        if changed && crate::left_panel::dock_wish_cancelled_by(home == Home::Sidebar) {
            self.focus_dock_for = None;
        }
        changed
    }

    /// The user pressed, or dropped something, in `region`. The keyboard follows the pointer, also
    /// when nothing in the region takes gpui focus (a divider, a label, a scroll bar, a float
    /// header). The focus move is deferred to the end of the event, after the pressed view has
    /// taken the focus it wants itself (a Files row, a search field).
    fn pointer_in(&mut self, region: Region, window: &mut Window, cx: &mut Context<Self>) {
        let blocks = self.focus_state(window, cx).pointer_blocks_panes();
        let next = home_after_pointer(self.key_home, region, blocks);
        // A press elsewhere ends a pending "Open files" even when the home stays the same
        // (the request is made while the keyboard is still in the terminal).
        if crate::left_panel::dock_wish_cancelled_by(next == Home::Sidebar) {
            self.focus_dock_for = None;
        }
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
            self.bottom_drawer_visible(),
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
                .bottom_drawer_visible()
                .then(|| self.drawer_focus_handle(cx)),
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
        } else if self.bottom_drawer_visible() && self.drawer_focus_handle(cx) == *h {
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
            fleet_diff_visible: self.bottom_drawer_visible(),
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
            Layer::FleetDiff => Some(self.drawer_focus_handle(cx)),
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
            Layer::FleetDiff => Some(self.drawer_focus_handle(cx)),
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
        self.sync_ai_private(cx);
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
            Intent::FleetDiff if self.bottom_drawer_visible() && content_owner => {
                Some(self.drawer_focus_handle(cx))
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
            || self.ai_panel.read(cx).pane_private() != self.active_pane_is_private(cx)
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
            p.view.clear_secrets_on_lock(cx);
        }
        for d in &self.docks {
            d.state.view.clear_secrets_on_lock(cx);
        }
        let fs: Vec<_> = self
            .modals
            .iter()
            .filter_map(|m| m.on_lock.clone())
            .collect();
        for f in fs {
            f(cx);
        }
        self.ai_panel.update(cx, |p, cx| p.on_vault_locked(cx));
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
            AppRequest::RecentChanged => {
                self.palette_mru.clear_recents();
                crate::window_hub::broadcast_recent_changed(Some(self.window_id), cx)
            }
            AppRequest::ToastOpenFolder(l, t, dir) => self.toast_open_folder(l, t, dir, cx),
            AppRequest::RevokeX11Host(fp) => self.revoke_x11_host(fp, cx),
            AppRequest::RevokeAgentFwdHost(fp) => self.revoke_agent_fwd_host(fp, cx),
            AppRequest::SecretsMoved => {
                self.notify_storage_changed(window, cx);
                // The other windows' editors show where the password is too.
                let wid = self.window_id;
                cx.defer(move |cx| {
                    crate::window_hub::broadcast_secrets_moved(wid, cx);
                });
            }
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
            AppRequest::PictureFilesChanged => {
                self.on_picture_files_changed(window, cx);
                // The pack folder is the app's, not this window's: every other window reloads
                // the pictures it cached for those files now, not at its next 30-second check.
                let wid = self.window_id;
                cx.defer(move |cx| {
                    crate::window_hub::broadcast_picture_files_changed(Some(wid), cx);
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
            AppRequest::OpenFiles { bookmark_id } => {
                self.open_files_for_bookmark(bookmark_id, window, cx)
            }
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
            AppRequest::TailKubeLogs(opts) => self.tail_kube_logs(opts, window, cx),
            AppRequest::OpenDiscoveredLocal {
                title,
                connect,
                platform,
            } => {
                if let Some(id) = source {
                    self.remove_modal(id, window, cx);
                }
                self.open_discovered_local(title, connect, platform, window, cx);
            }
            AppRequest::OpenShellProfile(profile) => {
                self.new_local_tab_with_profile(&profile, window, cx)
            }
            AppRequest::ShowFleetRound(round) => self.show_fleet_round(*round, window, cx),
            AppRequest::SelectTab(tab_id) => {
                if self.ws.tab_index_by_id(tab_id).is_some() {
                    self.select_tmux_tab(tab_id, window, cx);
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
        // A multi-host run ends with its dialog.
        if let Ok(d) = entry
            .view
            .clone()
            .downcast::<crate::multi_runner_ui::MultiRunnerDialog>()
        {
            d.update(cx, |d, _| d.abandon());
        }
        let accepted_confirm = entry
            .view
            .clone()
            .downcast::<crate::confirm::ConfirmDialog>()
            .is_ok_and(|d| d.read(cx).is_accepted());
        let closed_role = entry.role.clone();
        match &closed_role {
            ModalRole::Link => self.link_modal_closed(window, cx),
            ModalRole::UnlockQueue(_) => self.cancel_pending(cx),
            ModalRole::Settings => {
                if let Ok(d) = entry
                    .view
                    .clone()
                    .downcast::<crate::settings_ui::SettingsDialog>()
                {
                    d.update(cx, |d, _| d.drop_gpu_images(window));
                }
                self.refresh_toolbar_refs(cx);
            }
            ModalRole::Sync => crate::window_hub::on_sync_dialog_closed(self.window_id, cx),
            ModalRole::McpApproval(approval_id) => {
                crate::mcp_bridge::on_approval_modal_closed(*approval_id, accepted_confirm, cx);
            }
            // Set before the next question could open; `allow_external` clears it.
            ModalRole::ExternalAsk => {
                if accepted_confirm {
                    self.ext_ask_step = ExtAskStep::Saving;
                }
            }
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
        // Settings owns a running picture download and stops it when it goes: say so, and let
        // every window pick up the files that were finished.
        let effect = crate::bg_pack::closing_settings_effect(modal_download_running(&entry, cx));
        if let Some(msg) = effect.notice {
            self.toast(ToastLevel::Info, msg.into(), cx);
        }
        if effect.reload_pictures {
            cx.defer(|cx| crate::window_hub::broadcast_picture_files_changed(None, cx));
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
        #[cfg(feature = "test-hooks")]
        eprintln!("E2E_EVENT modals n={}", self.modals.len());
        if closed_role == ModalRole::ExternalAsk {
            self.pump_external_asks(window, cx);
        }
        // Whatever dialog just went, the next waiting X11, agent-forwarding, or MCP approval
        // question may now be asked. Defer MCP approval pumping outside `&mut Root` to avoid
        // re-entrant GPUI borrows.
        if self.modals.is_empty() {
            self.pump_x11_asks(window, cx);
            self.pump_agent_fwd_asks(window, cx);
            cx.defer(crate::mcp_bridge::pump_pending_approval);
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

    /// The Welcome tab's "Reopen my tabs next time" switch: writes the key Settings, Window
    /// uses (`layouts_ui::set_reopen_tabs`), in memory at once and on disk next.
    fn set_reopen_tabs(&mut self, on: bool, cx: &mut Context<Self>) {
        let before = self
            .settings
            .extra
            .get(crate::layouts_ui::STARTUP_RESTORE_KEY)
            .cloned();
        crate::layouts_ui::set_reopen_tabs(std::sync::Arc::make_mut(&mut self.settings), on);
        crate::window_hub::update_settings_optimistic(self.settings.clone(), cx);
        app::with_store(
            cx,
            move |s| {
                s.store()
                    .update_settings(|st| crate::layouts_ui::set_reopen_tabs(st, on))
                    .map(|_| ())
            },
            move |this, r, cx| {
                // Not written (the store is not open, or the write failed): take the value
                // back, so the box does not say something the next start will not do.
                let err = match r {
                    Some(Ok(())) => return,
                    Some(Err(e)) => format!(" ({})", app::describe_store_error(&e)),
                    None => String::new(),
                };
                crate::layouts_ui::restore_reopen_key(
                    std::sync::Arc::make_mut(&mut this.settings),
                    before,
                );
                crate::window_hub::update_settings_optimistic(this.settings.clone(), cx);
                this.toast(
                    ToastLevel::Error,
                    format!("Not saved{err}: Reopen my tabs next time is unchanged."),
                    cx,
                );
            },
        );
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
                            "Removed for now, but it could not be saved ({}). It may come back after a restart.",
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
                            "Removed for now, but it could not be saved ({}). It may come back after a restart.",
                            app::describe_store_error(&e)
                        ),
                        cx,
                    );
                }
            },
        );
    }
    pub(crate) fn open_dialog(
        &mut self,
        kind: DialogKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        self.reload_settings_quick_commands(cx);
        self.refresh_toolbar_refs(cx);
        cx.notify();
    }

    /// Open Settings on Quick commands and read its list once, as showing the page does.
    #[cfg(all(test, not(windows)))]
    pub(crate) fn open_settings_quick_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.phase = Phase::Ready;
        self.open_dialog(
            DialogKind::Settings(SettingsSection::QuickCommands),
            window,
            cx,
        );
        for m in &self.modals {
            if let Ok(d) = m
                .view
                .clone()
                .downcast::<crate::settings_ui::SettingsDialog>()
            {
                d.update(cx, |d, cx| d.quick_first_read_for_test(cx));
            }
        }
    }

    /// The open Settings dialog's quick command count (`None`: no Settings open or no read yet).
    #[cfg(all(test, not(windows)))]
    pub(crate) fn settings_quick_count_for_test(&self, cx: &gpui::App) -> Option<usize> {
        self.modals.iter().find_map(|m| {
            m.view
                .clone()
                .downcast::<crate::settings_ui::SettingsDialog>()
                .ok()
                .and_then(|d| d.read(cx).quick_list_len_for_test())
        })
    }

    /// An open Settings dialog reads its Quick commands list again (changed in another window, by
    /// a sync pull or an import; the dialog never keeps the list as the truth).
    fn reload_settings_quick_commands(&self, cx: &mut Context<Self>) {
        for m in &self.modals {
            if m.role == ModalRole::Settings
                && let Ok(d) = m
                    .view
                    .clone()
                    .downcast::<crate::settings_ui::SettingsDialog>()
            {
                d.update(cx, |d, cx| d.quick_changed_elsewhere(cx));
            }
        }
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
        self.dismiss_shell_hint(cx);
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
            on_storage: None,
            dismiss: None,
            _sub: Some(sub),
        });
        #[cfg(feature = "test-hooks")]
        eprintln!("E2E_EVENT modals n={}", self.modals.len());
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

    /// Register what dialog `id` does when the storage in use changes or passwords are moved.
    pub(crate) fn on_storage_changed_for(
        &mut self,
        id: u64,
        f: std::rc::Rc<dyn Fn(&mut Window, &mut gpui::App)>,
    ) {
        if let Some(m) = self.modal_mut(id) {
            m.on_storage = Some(f);
        }
    }

    /// Tell the open dialogs that where saved passwords are has changed.
    pub(crate) fn notify_storage_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::connect::flow::reset_left_behind();
        let fs: Vec<_> = self
            .modals
            .iter()
            .filter_map(|m| m.on_storage.clone())
            .collect();
        for f in fs {
            window.defer(cx, move |w, cx| f(w, cx));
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
        self.dismiss_shell_hint(cx);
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
            on_storage: None,
            dismiss: None,
            _sub: None,
        });
        #[cfg(feature = "test-hooks")]
        eprintln!("E2E_EVENT modals n={}", self.modals.len());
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

    /// A bookmark takes a password from an external password manager and this computer has not
    /// allowed that entry for that destination. Ask once for everything shown; an automatic
    /// reconnect does not ask and stops.
    #[allow(clippy::too_many_arguments)]
    fn ask_external(
        &mut self,
        bookmark_id: String,
        dest: Dest,
        expect: Option<String>,
        auto: bool,
        shown: Vec<ExtRef>,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_ledger_resumes.clear_bookmark(&bookmark_id);
        let managers = ext_connect::managers_of(&shown);
        // Nothing waits for the answer: what was reserved for this connect is let go now, so
        // Cancel leaves nothing behind.
        match &dest {
            Dest::Pane { id, .. } => {
                let id = *id;
                self.cancel_pane_drop_uploads(id, cx);
                if auto {
                    self.abort_auto_reconnect(id, cx);
                } else if let Some(ps) = self.pane_any(id) {
                    ps.view.notify_reconnect_question_open(cx);
                }
            }
            Dest::Replace(old) | Dest::ReplaceInPlace(old) => self.end_reconnect(*old, cx),
            Dest::Files(Placement::Dock) => {
                self.cancel_dock_opening(&files_toggle::HostKey::Bookmark(bookmark_id.clone()), cx);
            }
            _ => {}
        }
        if auto {
            self.toast(
                ToastLevel::Warning,
                format!(
                    "\"{title}\" was not reconnected: its password comes from {managers}, and that has not been allowed on this computer. Connect to it again to review it."
                ),
                cx,
            );
            return;
        }
        if self.ask_target_gone(&dest) {
            self.toast_ask_dropped(&title, cx);
            return;
        }
        let ask = ExternalAsk {
            bookmark_id,
            dest,
            expect,
            title,
        };
        // The dialog opens in this root's own window.
        if self.ext_asks_busy() || self.foreign(window) {
            self.ext_asks.push_back(ask);
            self.pump_external_asks(window, cx);
            return;
        }
        let title = ask.title.clone();
        let spec = self.external_question(ask, shown, cx);
        let opened = self.open_dialog_with_role(
            DialogKind::Confirm(spec),
            ModalRole::ExternalAsk,
            window,
            cx,
        );
        if opened.is_none() {
            self.toast(
                ToastLevel::Warning,
                format!(
                    "\"{title}\" was not connected: the question about its password could not be shown. Connect to it again."
                ),
                cx,
            );
        }
    }

    /// A question about a password manager entry is open, being prepared or being answered.
    fn ext_asks_busy(&self) -> bool {
        self.ext_ask_step != ExtAskStep::Idle
            || self.modals.iter().any(|m| m.role == ModalRole::ExternalAsk)
    }

    /// The pane, split target or Reconnect tab that `dest` is for is not in this window any more.
    fn ask_target_gone(&self, dest: &Dest) -> bool {
        match dest {
            Dest::Pane { id, .. } => self.pane_any(*id).is_none(),
            Dest::Replace(old) | Dest::ReplaceInPlace(old) => {
                stale_replace(dest, self.has_notice_pane(*old))
            }
            d => split_target(d).is_some_and(|id| self.ws.pane(id).is_none()),
        }
    }

    fn has_notice_pane(&self, id: PaneId) -> bool {
        self.ws
            .pane(id)
            .is_some_and(|p| matches!(&p.view, Pane::Notice(_)))
    }

    fn toast_ask_dropped(&mut self, title: &str, cx: &mut Context<Self>) {
        self.toast(
            ToastLevel::Info,
            format!("\"{title}\" was not connected: its pane is no longer in this window."),
            cx,
        );
    }

    /// Give the next waiting connect its turn, unless a question is open, being prepared or being
    /// answered.
    fn pump_external_asks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The question opens in this root's own window.
        if self.foreign(window) {
            self.in_own_window(true, cx, |r, window, cx| r.pump_external_asks(window, cx));
            return;
        }
        while !self.ext_asks_busy() {
            let Some(ask) = self.ext_asks.pop_front() else {
                return;
            };
            self.connect_in_turn(ask, window, cx);
        }
    }

    /// Prepare a connect of the queue again and go on with it as it is now: it asks, connects if
    /// it was allowed meanwhile, or ends with a message if the place it was for is gone. Then the
    /// next one has its turn.
    fn connect_in_turn(&mut self, ask: ExternalAsk, window: &mut Window, cx: &mut Context<Self>) {
        if self.ask_target_gone(&ask.dest) {
            self.toast_ask_dropped(&ask.title, cx);
            return;
        }
        let ExternalAsk {
            bookmark_id,
            dest,
            expect,
            title,
        } = ask;
        let Some(work) = self.prepare_work(&bookmark_id, &dest, expect.clone(), cx) else {
            return;
        };
        self.ext_ask_step = ExtAskStep::Preparing;
        app::bg_in(window, cx, work, move |root: &mut Root, r, window, cx| {
            root.ext_ask_step = ExtAskStep::Idle;
            if root.ask_target_gone(&dest) {
                match r {
                    Prepared::Stream(plan) => plan.release_password(),
                    Prepared::RemoteDesktop(plan) => plan.release_password(),
                    _ => {}
                }
                root.toast_ask_dropped(&title, cx);
            } else {
                root.on_prepared(bookmark_id, dest, expect, false, r, window, cx);
            }
            root.pump_external_asks(window, cx);
            root.sync_focus(window, cx);
        });
    }

    fn external_question(
        &self,
        ask: ExternalAsk,
        shown: Vec<ExtRef>,
        cx: &mut Context<Self>,
    ) -> app::ConfirmSpec {
        let this = cx.entity();
        let ExternalAsk {
            bookmark_id,
            dest,
            expect,
            title,
        } = ask;
        let managers = ext_connect::managers_of(&shown);
        let what = ext_connect::what_is_asked(&shown);
        let given = if shown.len() > 1 {
            "They will be given"
        } else {
            "It will be given"
        };
        let details = ext_connect::question_lines(&shown);
        app::ConfirmSpec {
            title: "Use a password from another password manager?".into(),
            message: format!(
                "\"{title}\" takes {what} from {managers}. {given} to what is listed below. Allow this only if you expect it."
            ),
            confirm_label: "Allow and connect".into(),
            cancel_label: None,
            danger: true,
            starts_on_confirm: false,
            unattended: true,
            quiet_period: false,
            alt: None,
            details,
            require_phrase: None,
            then: std::rc::Rc::new(move |window, cx| {
                let ask = ExternalAsk {
                    bookmark_id: bookmark_id.clone(),
                    dest: dest.clone(),
                    expect: expect.clone(),
                    title: title.clone(),
                };
                let shown = shown.clone();
                this.update(cx, |r, cx| r.allow_external(ask, shown, window, cx))
            }),
        }
    }

    /// Record the answer for exactly what was shown, then connect. A bookmark that changed
    /// meanwhile is still not allowed, so it is asked about again.
    fn allow_external(
        &mut self,
        ask: ExternalAsk,
        shown: Vec<ExtRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let svc = app::services(cx);
        self.ext_ask_step = ExtAskStep::Saving;
        app::bg_in(
            window,
            cx,
            move || {
                let svc = svc.ok_or_else(|| "the data store is not open".to_string())?;
                ext_connect::approve(&svc, &shown)
            },
            move |root: &mut Root, done, window, cx| {
                root.ext_ask_step = ExtAskStep::Idle;
                match done {
                    Ok(()) => root.connect_in_turn(ask, window, cx),
                    Err(e) => root.toast(
                        ToastLevel::Error,
                        format!("That could not be saved, so nothing was connected: {e}"),
                        cx,
                    ),
                }
                root.pump_external_asks(window, cx);
            },
        );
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
                cancel_label: None,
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
                    cancel_label: None,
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

    fn toggle_copy_mode_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_view(cx) {
            Some(v) => v.update(cx, |v, cx| v.toggle_copy_mode(window, cx)),
            None => self.toast(
                ToastLevel::Info,
                "There is no active terminal pane for Copy mode.".into(),
                cx,
            ),
        }
    }

    fn toggle_quick_select_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_view(cx) {
            Some(v) => v.update(cx, |v, cx| v.toggle_quick_select(window, cx)),
            None => self.toast(
                ToastLevel::Info,
                "There is no active terminal pane for Quick select.".into(),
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
            Action::SplitWithTab => {
                if let Some(t) = self.ws.tabs.get(self.ws.active) {
                    let id = t.id;
                    // A list of tabs to choose from, under the strip as the new-tab menu is.
                    let anchor = gpui::point(px(16.0), px(self.tab_bar_height()));
                    self.open_split_with_menu(id, anchor, window, cx);
                }
            }
            Action::NewTabWithShell => {
                let anchor = gpui::point(
                    (window.viewport_size().width - px(220.0)).max(px(16.0)),
                    px(self.tab_bar_height()),
                );
                self.open_shell_menu(gpui::Bounds::default(), anchor, window, cx);
            }
            Action::CloseTab => self.request_close_tab(self.ws.active, window, cx),
            Action::ReopenClosedTab => self.reopen_closed_tab(window, cx),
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
                // The place in the main row: a tmux session is one place.
                let rows = self.tmux_rows();
                if let Some(pos) = crate::ui::tab_number::target(index, rows.main.len()) {
                    let id = self.ws.tabs[rows.main[pos].tab_index].id;
                    self.select_main_entry(id, window, cx)
                }
            }
            Action::NextTmuxWindow => self.step_tmux_window(1, window, cx),
            Action::PreviousTmuxWindow => self.step_tmux_window(-1, window, cx),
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
            Action::OpenFiles => self.open_files_in_panel(window, cx),
            Action::OpenFilesPane => self.open_files(window, cx),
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
            Action::SearchAllTabs => {
                self.open_search_all_tabs(String::new(), Default::default(), window, cx)
            }
            Action::CopyMode => self.toggle_copy_mode_active(window, cx),
            Action::QuickSelect => self.toggle_quick_select_active(window, cx),
            Action::SwapPaneNext => self.swap_active_pane(true, window, cx),
            Action::SwapPanePrev => self.swap_active_pane(false, window, cx),
            Action::RotateSplit => self.rotate_active_split(window, cx),
            Action::EqualizeSplits => self.equalize_active_splits(window, cx),
            Action::TogglePinTab => {
                if let Some(id) = self.ws.tabs.get(self.ws.active).map(|t| t.id) {
                    self.toggle_pin_tab(id, window, cx);
                }
            }
            Action::AssignTabGroup => {
                if let Some(id) = self.ws.tabs.get(self.ws.active).map(|t| t.id) {
                    let at = gpui::point(px(120.0), px(self.tab_bar_height() + 4.0));
                    self.open_tab_group_menu(id, at, None, window, cx);
                }
            }
            Action::ToggleVerticalTabs => self.toggle_vertical_tabs(window, cx),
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
            Action::ToggleFlightRecorder => self.toggle_flight_panel(window, cx),
            Action::OpenTmuxSession => self.open_tmux_session(window, cx),
            Action::ManageMcpServers => self.open_dialog(DialogKind::McpServers, window, cx),
            Action::MultiHostRunner => self.open_dialog(DialogKind::MultiHostRunner, window, cx),
            Action::McpBridgeActivity => {
                self.open_dialog(DialogKind::McpBridgeActivity, window, cx)
            }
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
            Action::ImportBookmarks => self.open_dialog(DialogKind::ImportBookmarks, window, cx),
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
            Action::OpenCastReplay => self.open_cast_replay_picker(window, cx),
            Action::ToggleVisor => {
                cx.defer(|cx| {
                    let _ = crate::window_hub::toggle_visor(cx);
                });
            }
            Action::ClearScrollback => self.clear_scrollback_active(cx),
            Action::SaveOutputText => self.save_output_text(cx),
            Action::SerialToggleDtr => self.with_stream(cx, |v, cx| v.toggle_dtr(cx)),
            Action::SerialToggleRts => self.with_stream(cx, |v, cx| v.toggle_rts(cx)),
            Action::SerialSendBreak => self.with_stream(cx, |v, cx| v.send_break(cx)),
            Action::SerialBaudUp => self.with_stream(cx, |v, cx| v.step_baud(1, cx)),
            Action::SerialBaudDown => self.with_stream(cx, |v, cx| v.step_baud(-1, cx)),
            Action::SerialToggleHexView => self.with_stream(cx, |v, cx| v.toggle_hex_view(cx)),
            Action::SerialToggleTimestamps => self.with_stream(cx, |v, cx| v.toggle_timestamps(cx)),
            Action::SerialResetCounters => self.with_stream(cx, |v, cx| v.reset_counters(cx)),
            Action::SerialSendHex => self.with_stream(cx, |v, cx| v.toggle_send_hex(cx)),
            Action::SerialSendFile => self.with_stream(cx, |v, cx| v.toggle_send_file(cx)),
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
                // The same question and the same path as the tab menu's Reconnect
                // (`reconnect_pane`): one builder, so the palette, the keybinding and the toolbar
                // cannot word it differently.
                let target = self
                    .ws
                    .active_pane()
                    .filter(|(_, p)| {
                        matches!(
                            p.view,
                            Pane::Ssh(_) | Pane::Stream(_) | Pane::RemoteDesktop(_)
                        )
                    })
                    .map(|(id, _)| id);
                if let Some(id) = target {
                    self.reconnect_pane(id, window, cx);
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
                                "\"{title}\" still has a running session. Reconnecting ends this pane's session and opens a fresh separate SSH connection (sibling shared panes stay running)."
                            ),
                            confirm_label: "Reconnect".into(),
                            cancel_label: None,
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
    /// trust prompts, secrets, unlock). A local pane opens the same target: its bookmark, or its
    /// shell-list shell, container or discovered host (`split_to_origin`; one that cannot be
    /// opened again opens nothing and says why). A Private pane, a default-shell pane and a Files
    /// pane get a local shell with the default profile. `Local` is always a local shell. Ends the
    /// tab's zoom.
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
        match self.tmux_split_pane(target, axis, cx) {
            tmux::TmuxSplit::NotTmux => {}
            tmux::TmuxSplit::Routed => return,
            tmux::TmuxSplit::Refused => {
                self.toast(
                    ToastLevel::Info,
                    "tmux is moving this pane to another window; it cannot be split now.".into(),
                    cx,
                );
                return;
            }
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
            SplitTarget::Origin(_) => {
                let origin = self.ws.pane(target).map(|p| p.origin.clone());
                if let Some(origin) = origin {
                    self.split_to_origin(target, origin, at, window, cx);
                }
            }
            SplitTarget::LocalShell
            | SplitTarget::PrivateLocalShell
            | SplitTarget::EditedLocalShell => {
                let why = match choice {
                    SplitTarget::PrivateLocalShell => Some(
                        "This is a private tab, so the split opened a local shell. Use Quick connect with Private to open another private tab.",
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

    /// A plain split of a shell-list shell, container or discovered host: open the same target
    /// next to it. The target is rebuilt from its structured record by the validators and builders
    /// the live paths use (as Reconnect on a restored placeholder does). When it cannot be opened
    /// the split opens nothing and the toast says why; it never falls back to a host shell.
    fn split_to_origin(
        &mut self,
        pane: PaneId,
        origin: LocalOrigin,
        at: Placement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::pane_origin::RestoreTarget;
        // What the pane was called when it was opened (a discovered host keeps its label).
        let title = match &origin {
            LocalOrigin::Discovered { title, .. } => title.clone(),
            _ => String::new(),
        };
        let Some(target) = origin.split_restore_target() else {
            return;
        };
        if let Err(why) = pane_origin::check_target(&target) {
            self.toast(ToastLevel::Warning, why, cx);
            return;
        }
        let result = match &target {
            RestoreTarget::ShellProfile { id: profile_id, .. } => {
                let profile_id = profile_id.clone();
                let start_dir = self.start_dir_for_new_shell(cx);
                // The shell list is probed off the UI thread, as the new tab menu does.
                app::bg_in(
                    window,
                    cx,
                    nekoterm_core::shell::discover,
                    move |this, profiles, window, cx| {
                        if this.ws.pane(pane).is_none() {
                            return;
                        }
                        let Some(profile) = profiles.into_iter().find(|p| p.id == profile_id)
                        else {
                            this.toast(
                                ToastLevel::Warning,
                                format!("The shell \"{profile_id}\" is not available any more."),
                                cx,
                            );
                            return;
                        };
                        match this.open_profile_at(&profile, start_dir, at, window, cx) {
                            Ok(Some(_)) => {}
                            Ok(None) => this.toast(
                                ToastLevel::Warning,
                                "The shell could not be opened here.".into(),
                                cx,
                            ),
                            Err(e) => this.toast(ToastLevel::Warning, e, cx),
                        }
                    },
                );
                return;
            }
            t => {
                if let Some(a) = t.attach_target() {
                    self.attach_container_at(&a, at, window, cx)
                } else if let Some(opts) = t.kube_logs_options() {
                    self.tail_kube_logs_at(&opts, at, window, cx)
                } else if let Some(c) = t.host_connect() {
                    self.open_discovered_local_at(title.clone(), &c, t.platform(), at, window, cx)
                } else {
                    Err("This target is not valid, so it cannot be opened.".to_string())
                }
            }
        };
        match result {
            Ok(Some(_)) => {}
            Ok(None) => self.toast(
                ToastLevel::Warning,
                "The split could not be opened here.".into(),
                cx,
            ),
            Err(e) => self.toast(ToastLevel::Warning, e, cx),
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
                "No prompt mark that way. Marks come from shell integration (palette: Set up shell integration...).".into(),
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
            Ok(false) => ("Copied the output of the last command.", ToastLevel::Info),
            Ok(true) => (
                "Copied the output of the last command, cut at 1 MiB.",
                ToastLevel::Info,
            ),
            Err(miss) => (miss.message(), ToastLevel::Info),
        };
        self.toast(level, text.into(), cx);
    }

    fn toggle_ai_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ai_panel_visible = !self.ai_panel_visible;
        if self.ai_panel_visible {
            if f32::from(window.viewport_size().height) < 600.0 {
                self.set_widgets_visible(false, cx);
            }
            self.intent = Some(Intent::AiPanel);
        } else if self.any_ai_panel_has_focus(window, cx) {
            self.intent = Some(Intent::ActivePane);
        }
        self.resize_all(window, cx);
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// The one writer of widgets_panel_visible: the panel starts or stops its own timer with it.
    /// The first summary is read here and handed over: the panel must never read this root
    /// from inside a call made while this root is being updated.
    fn set_widgets_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.widgets_panel_visible = visible;
        let fleet = visible.then(|| self.fleet_summary(cx));
        self.widgets_panel
            .update(cx, |w, cx| w.set_visible(visible, fleet, cx));
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn toggle_widgets_panel_for_test(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_widgets_panel(window, cx);
    }

    #[cfg(all(test, not(windows)))]
    pub(crate) fn widgets_fleet_for_test(
        &self,
        cx: &gpui::App,
    ) -> crate::widgets_panel::FleetSummary {
        self.widgets_panel.read(cx).fleet_for_test()
    }

    fn toggle_widgets_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_widgets_visible(!self.widgets_panel_visible, cx);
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
        let open = self.bottom_drawer != Some(BottomDrawer::FleetDiff);
        self.bottom_drawer = open.then_some(BottomDrawer::FleetDiff);
        if open {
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
        if self.bottom_drawer != Some(BottomDrawer::FleetDiff) {
            self.bottom_drawer = Some(BottomDrawer::FleetDiff);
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
                if self.bottom_drawer == Some(BottomDrawer::FleetDiff) {
                    self.bottom_drawer = None;
                }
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

    /// Tell the AI panel whether the active pane is Private (a display hint; the send path asks
    /// Root again). Runs with the other state bookkeeping in `sync_focus_with`, and the frame's
    /// safety net (`focus_needs_attention`) asks for it when the panel is behind; never from
    /// `render`.
    fn sync_ai_private(&mut self, cx: &mut Context<Self>) {
        let active_private = self.active_pane_is_private(cx);
        self.ai_panel
            .update(cx, |panel, cx| panel.set_pane_private(active_private, cx));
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
        // The text and whether its source already cut it (the last-output capture and the screen
        // reader each have their own limit).
        let (context_text, context_pre_cut) =
            if !is_private && !input_hidden && self.ai_panel.read(cx).attach_wanted() {
                self.active_view(cx)
                    .and_then(|v| {
                        let tv = v.read(cx);
                        tv.last_command_output()
                            .filter(|(s, _)| !s.trim().is_empty())
                            .or_else(|| {
                                let (vis, cut) = tv.visible_context_text(8 * 1024);
                                (!vis.trim().is_empty()).then_some((vis, cut))
                            })
                    })
                    .map_or((None, false), |(s, cut)| (Some(s), cut))
            } else {
                (None, false)
            };
        crate::ai_panel::ActivePaneContext {
            is_private,
            input_hidden,
            context_text,
            context_pre_cut,
        }
    }

    fn pane_is_hidden_from_mcp(&self, id: PaneId, ps: &PaneState, cx: &gpui::App) -> bool {
        let gateway_private = self.tmux_gateway_of_pane(id).is_some_and(|gw_id| {
            self.pane_is_private(gw_id)
                || self.ws.pane(gw_id).is_some_and(|gps| {
                    gps.private || matches!(&gps.view, Pane::Ssh(v) if v.read(cx).is_private())
                })
        });
        ps.private
            || self.pane_is_private(id)
            || matches!(&ps.view, Pane::Ssh(v) if v.read(cx).is_private())
            || gateway_private
    }

    fn pane_is_mcp_terminal(&self, id: PaneId, ps: &PaneState, cx: &gpui::App) -> bool {
        if self.tmux_gateways.contains_key(&id) {
            return false;
        }
        match &ps.view {
            Pane::Local(_) | Pane::Stream(_) => true,
            Pane::Ssh(v) => !v.read(cx).is_files_pane(),
            Pane::RemoteDesktop(_) | Pane::Notice(_) | Pane::CastReplay(_) => false,
        }
    }

    fn pane_mcp_host_user(
        &self,
        ps: &PaneState,
        cx: &gpui::App,
    ) -> (Option<String>, Option<String>) {
        use nekoterm_core::stream::text::clean_line;
        let host = match &ps.view {
            Pane::Ssh(v) => {
                let h = &v.read(cx).options().target.host;
                (!h.is_empty()).then(|| clean_line(h, 256))
            }
            Pane::Stream(v) => {
                let h = v.read(cx).current_label();
                (!h.is_empty()).then(|| clean_line(&h, 256))
            }
            Pane::Local(_) => match &ps.origin {
                LocalOrigin::Container { target, .. } | LocalOrigin::Discovered { target, .. } => {
                    let h = target.log_host();
                    (!h.is_empty()).then(|| clean_line(&h, 256))
                }
                LocalOrigin::DefaultShell | LocalOrigin::ShellProfile { .. } => None,
            },
            Pane::RemoteDesktop(_) | Pane::Notice(_) | Pane::CastReplay(_) => None,
        };
        let user = match &ps.view {
            Pane::Ssh(v) => {
                let t = &v.read(cx).options().target;
                (!t.ask_user && !t.user.is_empty()).then(|| clean_line(&t.user, 128))
            }
            _ => None,
        };
        (host, user)
    }

    /// List all non-Private terminal panes in this window for the live MCP bridge.
    pub(crate) fn mcp_list_panes(
        &self,
        window_number: usize,
        cx: &gpui::App,
    ) -> Vec<nekoterm_ipc::mcp_bridge::PaneSummary> {
        use nekoterm_core::stream::text::clean_line;
        use nekoterm_ipc::mcp_bridge::PaneSummary;

        let mut out = Vec::new();
        for (tab_idx, tab) in self.ws.tabs.iter().enumerate() {
            let tab_private = self.tab_is_private(tab);
            if tab_private {
                continue;
            }
            let tab_title = clean_line(&tab.title, 200);
            for (pane_id, ps) in self.ws.panes_of(tab_idx) {
                let hidden = self.pane_is_hidden_from_mcp(pane_id, ps, cx);
                let is_terminal = self.pane_is_mcp_terminal(pane_id, ps, cx);
                if !mcp_pane_visible(tab_private, hidden, is_terminal) {
                    continue;
                }
                let tmux_gateway = self.tmux_gateway_of_pane(pane_id);
                let protocol = if tmux_gateway.is_some() {
                    "tmux".to_string()
                } else {
                    match &ps.view {
                        Pane::Ssh(_) => "ssh".to_string(),
                        Pane::Stream(v) => v.read(cx).protocol_label().to_string(),
                        Pane::Local(_) => {
                            crate::mcp_bridge::classify_local_protocol(&ps.origin).to_string()
                        }
                        Pane::RemoteDesktop(_) | Pane::Notice(_) | Pane::CastReplay(_) => continue,
                    }
                };
                let (mut host, mut user) = self.pane_mcp_host_user(ps, cx);
                if let Some(gw_id) = tmux_gateway
                    && let Some(gw_ps) = self.ws.pane(gw_id)
                {
                    let (gw_host, gw_user) = self.pane_mcp_host_user(gw_ps, cx);
                    if host.is_none() {
                        host = gw_host;
                    }
                    if user.is_none() {
                        user = gw_user;
                    }
                }
                let env_label = self.pane_state_env_label(pane_id, ps, cx).label_name;
                let tv = ps.view.terminal(cx);
                let cwd = tv.as_ref().and_then(|v| {
                    v.read(cx)
                        .shown_dir()
                        .map(|(d, _)| clean_line(&d.path, 512))
                });
                let last_exit_code = tv
                    .as_ref()
                    .and_then(|v| v.read(cx).last_command_exit_code());
                let title = if tab_title.is_empty() {
                    clean_line(&ps.stable_label(cx), 200)
                } else {
                    tab_title.clone()
                };
                out.push(PaneSummary {
                    pane_id: pane_id.raw(),
                    window_number,
                    tab_title: title,
                    protocol,
                    bookmark_id: ps.live_bookmark_id(cx).map(str::to_string),
                    host,
                    user,
                    env_label,
                    observe_mode: ps.view.is_observe(cx),
                    cwd,
                    last_exit_code,
                    connected: ps.view.is_live(cx),
                });
            }
        }
        out
    }

    /// Read bounded terminal output from a pane in this window for the live MCP bridge.
    ///
    /// Returns `None` when `pane_id` does not belong to this window. Private panes return
    /// `pane_not_found` so their existence is never disclosed.
    pub(crate) fn mcp_read_pane_output(
        &self,
        pane_id: u64,
        max_lines: Option<usize>,
        max_bytes: Option<usize>,
        raw_ansi: bool,
        cx: &gpui::App,
    ) -> Option<
        Result<nekoterm_ipc::mcp_bridge::PaneOutputResult, nekoterm_ipc::mcp_bridge::BridgeError>,
    > {
        use nekoterm_ipc::mcp_bridge::PaneOutputResult;

        let (id, ps) = self.ws.panes().find(|(id, _)| id.raw() == pane_id)?;
        let hidden = self.pane_is_hidden_from_mcp(id, ps, cx);
        let is_terminal = self.pane_is_mcp_terminal(id, ps, cx);
        let has_prompt = ps.view.has_prompt(cx);
        let tv = ps.view.terminal(cx);
        let input_hidden = tv.as_ref().is_some_and(|v| v.read(cx).input_hidden());
        if let Err(err) = mcp_pane_read_gate(hidden, is_terminal, has_prompt, input_hidden) {
            return Some(Err(err));
        }
        let Some(tv) = tv else {
            return Some(Ok(PaneOutputResult {
                pane_id,
                text: String::new(),
                truncated: false,
                lines_returned: 0,
            }));
        };
        let view = tv.read(cx);
        let (text, truncated, lines_returned) = view.read_bounded_output(
            crate::mcp_bridge::clamp_max_lines(max_lines),
            crate::mcp_bridge::clamp_max_bytes(max_bytes),
            raw_ansi,
        );
        Some(Ok(PaneOutputResult {
            pane_id,
            text,
            truncated,
            lines_returned,
        }))
    }

    /// Read the last finished OSC 133 command output and exit code from a pane in this window for
    /// the live MCP bridge.
    ///
    /// Returns `None` when `pane_id` does not belong to this window. Private panes return
    /// `pane_not_found` so their existence is never disclosed.
    pub(crate) fn mcp_read_last_command(
        &self,
        pane_id: u64,
        max_bytes: Option<usize>,
        raw_ansi: bool,
        cx: &gpui::App,
    ) -> Option<
        Result<nekoterm_ipc::mcp_bridge::LastCommandResult, nekoterm_ipc::mcp_bridge::BridgeError>,
    > {
        use nekoterm_ipc::mcp_bridge::LastCommandResult;

        let (id, ps) = self.ws.panes().find(|(id, _)| id.raw() == pane_id)?;
        let hidden = self.pane_is_hidden_from_mcp(id, ps, cx);
        let is_terminal = self.pane_is_mcp_terminal(id, ps, cx);
        let has_prompt = ps.view.has_prompt(cx);
        let tv = ps.view.terminal(cx);
        let input_hidden = tv.as_ref().is_some_and(|v| v.read(cx).input_hidden());
        if let Err(err) = mcp_pane_read_gate(hidden, is_terminal, has_prompt, input_hidden) {
            return Some(Err(err));
        }
        let Some(tv) = tv else {
            return Some(Ok(LastCommandResult {
                pane_id,
                has_mark: false,
                exit_code: None,
                text: String::new(),
                truncated: false,
            }));
        };
        let view = tv.read(cx);
        let (has_mark, exit_code, text, truncated) =
            view.last_command_for_mcp(crate::mcp_bridge::clamp_max_bytes(max_bytes), raw_ansi);
        Some(Ok(LastCommandResult {
            pane_id,
            has_mark,
            exit_code,
            text,
            truncated,
        }))
    }

    /// Resolve an active non-Private [`SshConnection`] for `pane_id` in this window (for read-only
    /// MCP SFTP access).
    ///
    /// Returns `None` if `pane_id` does not belong to this window. Private panes return
    /// `PaneNotFound` (never disclosing existence); non-SSH or disconnected panes return
    /// `NotConnected` (never dialing a new connection).
    pub(crate) fn mcp_resolve_ssh_connection_by_pane(
        &self,
        pane_id: u64,
        cx: &gpui::App,
    ) -> Option<Result<Arc<nekoterm_core::ssh::SshConnection>, nekoterm_ipc::mcp_bridge::BridgeError>>
    {
        let (id, ps) = self.ws.panes().find(|(id, _)| id.raw() == pane_id)?;
        let hidden = self.pane_is_hidden_from_mcp(id, ps, cx);
        let conn = if hidden {
            None
        } else if let Pane::Ssh(v) = &ps.view {
            v.read(cx).live_ssh_connection()
        } else if let Some(gw_id) = self.tmux_gateway_of_pane(id)
            && let Some(gw_ps) = self.ws.pane(gw_id)
            && !self.pane_is_hidden_from_mcp(gw_id, gw_ps, cx)
            && let Pane::Ssh(v) = &gw_ps.view
        {
            v.read(cx).live_ssh_connection()
        } else {
            None
        };
        Some(mcp_sftp_target_gate(hidden, conn))
    }

    /// Resolve an active non-Private [`SshConnection`] for `bookmark_id` in this window.
    ///
    /// Strictly skips Private tabs and Private panes and never dials a new SSH connection.
    pub(crate) fn mcp_resolve_ssh_connection_by_bookmark(
        &self,
        bookmark_id: &str,
        cx: &gpui::App,
    ) -> Option<Arc<nekoterm_core::ssh::SshConnection>> {
        for (tab_idx, tab) in self.ws.tabs.iter().enumerate() {
            if self.tab_is_private(tab) {
                continue;
            }
            for (pane_id, ps) in self.ws.panes_of(tab_idx) {
                if self.pane_is_hidden_from_mcp(pane_id, ps, cx) {
                    continue;
                }
                if ps.live_bookmark_id(cx) == Some(bookmark_id)
                    && let Pane::Ssh(v) = &ps.view
                    && let Some(conn) = v.read(cx).live_ssh_connection()
                {
                    return Some(conn);
                }
            }
        }
        None
    }

    /// Collect active SSH port forwards from non-Private SSH panes in this window.
    pub(crate) fn mcp_list_tunnels(
        &self,
        seen_forwards: &mut std::collections::HashSet<(u64, u64)>,
        cx: &gpui::App,
    ) -> Vec<nekoterm_ipc::mcp_bridge::TunnelSummary> {
        use nekoterm_core::stream::text::clean_line;

        let mut out = Vec::new();
        for (tab_idx, tab) in self.ws.tabs.iter().enumerate() {
            let tab_private = self.tab_is_private(tab);
            if tab_private {
                continue;
            }
            for (pane_id, ps) in self.ws.panes_of(tab_idx) {
                let hidden = self.pane_is_hidden_from_mcp(pane_id, ps, cx);
                if !mcp_tunnel_pane_visible(tab_private, hidden) {
                    continue;
                }
                let Pane::Ssh(v) = &ps.view else {
                    continue;
                };
                let ssh = v.read(cx);
                let (conn_id, forwards) = ssh.live_forwards();
                if forwards.is_empty() {
                    continue;
                }
                let host = clean_line(&ssh.endpoint().0, 256);
                let bookmark_id = ps.live_bookmark_id(cx).map(str::to_string);
                for info in &forwards {
                    if conn_id != 0 && !seen_forwards.insert((conn_id, info.id)) {
                        continue;
                    }
                    out.push(mcp_tunnel_summary(
                        pane_id.raw(),
                        bookmark_id.clone(),
                        &host,
                        info,
                    ));
                }
            }
        }
        out
    }

    /// Open an MCP approval `ConfirmDialog` tagged with `ModalRole::McpApproval(approval_id)` so
    /// closing/cancelling it notifies the approval queue cleanly. Refuses if the window is closing
    /// or already showing another modal.
    pub(crate) fn open_mcp_approval_dialog(
        &mut self,
        approval_id: u64,
        spec: app::ConfirmSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<u64> {
        if !self.can_show_mcp_approval() {
            return None;
        }
        self.open_dialog_with_role(
            DialogKind::Confirm(spec),
            ModalRole::McpApproval(approval_id),
            window,
            cx,
        )
    }

    pub(crate) fn is_closing_window(&self) -> bool {
        self.closing_window
    }

    pub(crate) fn can_show_mcp_approval(&self) -> bool {
        !self.closing_window && self.modals.is_empty()
    }

    /// Programmatically close a modal by its `id` (used when an MCP approval times out, its client
    /// disconnects, or the Kill Switch fires).
    pub(crate) fn close_modal_by_id(
        &mut self,
        modal_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remove_modal(modal_id, window, cx);
    }

    /// Resolve a pane's effective bookmark ID, falling back to its tmux gateway pane when the pane
    /// is a virtual tmux child pane.
    fn mcp_resolved_bookmark_id(&self, pane_id: PaneId, cx: &gpui::App) -> Option<String> {
        if let Some(ps) = self.ws.pane(pane_id)
            && let Some(bm) = ps.live_bookmark_id(cx)
        {
            return Some(bm.to_string());
        }
        if let Some(gw_id) = self.tmux_gateway_of_pane(pane_id)
            && let Some(gw_ps) = self.ws.pane(gw_id)
        {
            return gw_ps.live_bookmark_id(cx).map(str::to_string);
        }
        None
    }

    /// Shared SSH identity resolver across direct `Pane::Ssh` panes and virtual `tmux` child panes
    /// (inheriting gateway `conn`, `bookmark_id`, `host`, `user`, and fail-safe merged `env`).
    fn mcp_pane_ssh_identity(
        &self,
        pane_id: PaneId,
        ps: &PaneState,
        respect_gateway_privacy: bool,
        cx: &gpui::App,
    ) -> (
        Option<Arc<nekoterm_core::ssh::SshConnection>>,
        Option<String>,
        String,
        crate::prod_shield::PaneEnv,
    ) {
        let mut env = self.pane_state_env_label(pane_id, ps, cx);
        if let Some(gw_id) = self.tmux_gateway_of_pane(pane_id)
            && let Some(gw_ps) = self.ws.pane(gw_id)
        {
            let gw_env = self.pane_state_env_label(gw_id, gw_ps, cx);
            let (is_prod, label_name) = crate::mcp_bridge::merge_env_prod(
                env.is_production,
                env.label_name.take(),
                gw_env.is_production,
                gw_env.label_name,
            );
            env.is_production = is_prod;
            env.label_name = label_name;

            let conn = if respect_gateway_privacy && self.pane_is_hidden_from_mcp(gw_id, gw_ps, cx)
            {
                None
            } else if let Pane::Ssh(v) = &gw_ps.view {
                v.read(cx).live_ssh_connection()
            } else {
                None
            };
            let bookmark_id = ps
                .live_bookmark_id(cx)
                .or_else(|| gw_ps.live_bookmark_id(cx))
                .map(str::to_string);
            let (gw_host, gw_user) = self.pane_mcp_host_user(gw_ps, cx);
            let (own_host, own_user) = self.pane_mcp_host_user(ps, cx);
            let target_summary = match (gw_user.or(own_user), gw_host.or(own_host)) {
                (Some(u), Some(h)) => format!("{u}@{h}"),
                (None, Some(h)) => h,
                _ => gw_ps.stable_label(cx),
            };
            return (conn, bookmark_id, target_summary, env);
        }

        let conn = if let Pane::Ssh(v) = &ps.view {
            v.read(cx).live_ssh_connection()
        } else {
            None
        };
        let bookmark_id = ps.live_bookmark_id(cx).map(str::to_string);
        let (host, user) = self.pane_mcp_host_user(ps, cx);
        let target_summary = match (user, host) {
            (Some(u), Some(h)) => format!("{u}@{h}"),
            (None, Some(h)) => h,
            _ => ps.stable_label(cx),
        };
        (conn, bookmark_id, target_summary, env)
    }

    /// Collect Observe-mode and connection identity metadata for every open pane in this window
    /// (including tmux child panes inheriting their gateway's bookmark and SSH connection) so
    /// `Read + Act` calls can never bypass an Observe pane via `bookmark_id`, gateway/child
    /// indirection, or a pooled connection.
    pub(crate) fn mcp_collect_observe_panes(
        &self,
        cx: &gpui::App,
    ) -> Vec<crate::mcp_bridge::OpenPaneObserveInfo> {
        let mut out = Vec::new();
        for (pane_id, ps) in self.ws.panes() {
            let (conn, bookmark_id, _, _) = self.mcp_pane_ssh_identity(pane_id, ps, false, cx);
            out.push(crate::mcp_bridge::OpenPaneObserveInfo {
                pane_id: pane_id.raw(),
                bookmark_id,
                ssh_conn_id: conn.map(|c| c.id()),
                observe_mode: ps.view.is_observe(cx),
            });
        }
        out
    }

    /// Resolved environment classification for `pane_id` in this window (including tmux gateway
    /// inheritance, for session-grant PROD invalidation).
    pub(crate) fn mcp_pane_env(
        &self,
        pane_id: u64,
        cx: &gpui::App,
    ) -> Option<crate::prod_shield::PaneEnv> {
        let (id, ps) = self.ws.panes().find(|(id, _)| id.raw() == pane_id)?;
        let (_, _, _, env) = self.mcp_pane_ssh_identity(id, ps, false, cx);
        Some(env)
    }

    /// Inspect a single pane for `ssh_exec` target resolution. Private panes return `PaneNotFound`
    /// without disclosing their existence.
    pub(crate) fn mcp_inspect_ssh_pane(
        &self,
        pane_id: u64,
        cx: &gpui::App,
    ) -> Option<Result<crate::mcp_bridge::ResolvedSshPane, nekoterm_ipc::mcp_bridge::BridgeError>>
    {
        use nekoterm_ipc::mcp_bridge::{BridgeError, BridgeErrorCode};

        let (id, ps) = self.ws.panes().find(|(id, _)| id.raw() == pane_id)?;
        if self.pane_is_hidden_from_mcp(id, ps, cx) {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::PaneNotFound,
                "Pane not found.",
            )));
        }
        let (conn, bookmark_id, target_summary, env) = self.mcp_pane_ssh_identity(id, ps, true, cx);
        let Some(conn) = conn else {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::NotConnected,
                "Pane does not have an active SSH connection.",
            )));
        };
        Some(Ok(crate::mcp_bridge::ResolvedSshPane {
            pane_id: id.raw(),
            conn,
            bookmark_id,
            target_summary,
            is_prod: env.is_production,
            env_label: env.label_name,
        }))
    }

    /// Inspect a single pane for `send_to_pane` target resolution across all interactive terminal
    /// protocols (SSH, local/WSL, container, tmux child, telnet, serial).
    ///
    /// Private panes return `PaneNotFound`; Files, RemoteDesktop, Notice, and attached `tmux -CC`
    /// gateways return `InvalidTarget`; Observe panes return `ObserveMode`; ended/disconnected
    /// panes return `NotConnected`; hidden-input/password prompts return `HiddenInput`.
    pub(crate) fn mcp_inspect_input_pane(
        &self,
        pane_id: u64,
        cx: &gpui::App,
    ) -> Option<Result<crate::mcp_bridge::ResolvedInputPane, nekoterm_ipc::mcp_bridge::BridgeError>>
    {
        use nekoterm_ipc::mcp_bridge::{BridgeError, BridgeErrorCode};

        let (id, ps) = self.ws.panes().find(|(id, _)| id.raw() == pane_id)?;
        if self.pane_is_hidden_from_mcp(id, ps, cx) {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::PaneNotFound,
                "Pane not found.",
            )));
        }
        match &ps.view {
            Pane::RemoteDesktop(_) | Pane::Notice(_) | Pane::CastReplay(_) => {
                return Some(Err(BridgeError::new(
                    BridgeErrorCode::InvalidTarget,
                    "Pane is not an interactive terminal.",
                )));
            }
            Pane::Ssh(v) if v.read(cx).is_files_pane() => {
                return Some(Err(BridgeError::new(
                    BridgeErrorCode::InvalidTarget,
                    "Files pane does not accept terminal input.",
                )));
            }
            _ => {}
        }
        if ps.view.is_observe(cx) {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::ObserveMode,
                "Target session is in Observe mode (read-only).",
            )));
        }
        if ps.view.has_prompt(cx) {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::HiddenInput,
                "Refusing input while pane is showing a password or interactive prompt.",
            )));
        }
        let Some(tv) = ps.view.terminal(cx) else {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::NotConnected,
                "Pane is not connected to a live terminal.",
            )));
        };
        let tv_ref = tv.read(cx);
        if tv_ref.is_observe() {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::ObserveMode,
                "Target session is in Observe mode (read-only).",
            )));
        }
        if tv_ref.tmux_blocks_input() {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::InvalidTarget,
                "Pane is hosting an attached tmux control-mode gateway.",
            )));
        }
        if !tv_ref.session_live() || !ps.view.is_live(cx) {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::NotConnected,
                "Target pane session has ended.",
            )));
        }
        if tv_ref.input_hidden() {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::HiddenInput,
                "Refusing input while pane is showing a password or hidden-input prompt.",
            )));
        }
        if tv_ref.inband_blocks_input() || tv_ref.inband_blocks_batch() {
            return Some(Err(BridgeError::new(
                BridgeErrorCode::Busy,
                "Target pane is busy with an in-band file transfer.",
            )));
        }
        let session_token = tv_ref.session_token();
        let (conn, bookmark_id, target_summary, env) = self.mcp_pane_ssh_identity(id, ps, true, cx);
        Some(Ok(crate::mcp_bridge::ResolvedInputPane {
            pane_id: id.raw(),
            session_token,
            ssh_conn_id: conn.map(|c| c.id()),
            bookmark_id,
            target_summary,
            is_prod: env.is_production,
            env_label: env.label_name,
        }))
    }

    /// Deliver approved `send_to_pane` input into a live non-Private terminal pane inside this
    /// window, re-verifying every terminal guard and optional pinned `session_token` synchronously
    /// before writing.
    pub(crate) fn mcp_send_to_pane(
        &mut self,
        pane_id: u64,
        text: &str,
        press_enter: bool,
        expected_session_token: Option<u64>,
        cx: &mut Context<Self>,
    ) -> Option<Result<usize, nekoterm_ipc::mcp_bridge::BridgeError>> {
        let inspected = match self.mcp_inspect_input_pane(pane_id, cx)? {
            Ok(r) => r,
            Err(err) => return Some(Err(err)),
        };
        if let Err(err) = crate::mcp_bridge::verify_pinned_session(
            expected_session_token,
            Some(inspected.session_token),
            None,
            None,
        ) {
            return Some(Err(err));
        }
        let (_, ps) = self.ws.panes().find(|(id, _)| id.raw() == pane_id)?;
        let tv = ps.view.terminal(cx)?;
        let pane = self
            .ws
            .panes()
            .map(|(id, _)| id)
            .find(|id| id.raw() == pane_id)?;
        let sent = tv.update(cx, |v, cx| v.mcp_send_input(text, press_enter, cx));
        // `mcp_send_input` refuses at a password prompt, so hidden input is never recorded.
        if sent.is_ok() {
            self.flight_event(
                pane,
                crate::flight_recorder::SessionEventKind::McpAction,
                &format!("send_to_pane: {text}"),
                cx,
            );
        }
        Some(sent)
    }

    /// Inspect an active non-Private SSH pane matching `bookmark_id` in this window for `ssh_exec`.
    pub(crate) fn mcp_inspect_ssh_bookmark(
        &self,
        bookmark_id: &str,
        cx: &gpui::App,
    ) -> Option<crate::mcp_bridge::ResolvedSshPane> {
        let mut chosen: Option<crate::mcp_bridge::ResolvedSshPane> = None;
        for (tab_idx, tab) in self.ws.tabs.iter().enumerate() {
            if self.tab_is_private(tab) {
                continue;
            }
            for (pane_id, ps) in self.ws.panes_of(tab_idx) {
                if self.pane_is_hidden_from_mcp(pane_id, ps, cx) {
                    continue;
                }
                if ps.live_bookmark_id(cx) != Some(bookmark_id) {
                    continue;
                }
                let Pane::Ssh(v) = &ps.view else {
                    continue;
                };
                let Some(conn) = v.read(cx).live_ssh_connection() else {
                    continue;
                };
                let env = self.pane_state_env_label(pane_id, ps, cx);
                if let Some(ref mut cur) = chosen {
                    let (is_prod, env_label) = crate::mcp_bridge::merge_env_prod(
                        cur.is_prod,
                        cur.env_label.take(),
                        env.is_production,
                        env.label_name,
                    );
                    cur.is_prod = is_prod;
                    cur.env_label = env_label;
                } else {
                    let (host, user) = self.pane_mcp_host_user(ps, cx);
                    let target_summary = match (user, host) {
                        (Some(u), Some(h)) => format!("{u}@{h}"),
                        (None, Some(h)) => h,
                        _ => ps.stable_label(cx),
                    };
                    chosen = Some(crate::mcp_bridge::ResolvedSshPane {
                        pane_id: pane_id.raw(),
                        conn,
                        bookmark_id: Some(bookmark_id.to_string()),
                        target_summary,
                        is_prod: env.is_production,
                        env_label: env.label_name,
                    });
                }
            }
        }
        chosen
    }

    /// Find an existing live non-Private pane in this window matching `bookmark_id`.
    pub(crate) fn mcp_find_live_bookmark_pane(
        &self,
        bookmark_id: &str,
        cx: &gpui::App,
    ) -> Option<PaneId> {
        for (tab_idx, tab) in self.ws.tabs.iter().enumerate() {
            if self.tab_is_private(tab) {
                continue;
            }
            for (pane_id, ps) in self.ws.panes_of(tab_idx) {
                if self.pane_is_hidden_from_mcp(pane_id, ps, cx) {
                    continue;
                }
                if ps.live_bookmark_id(cx) == Some(bookmark_id) && ps.view.is_live(cx) {
                    return Some(pane_id);
                }
            }
        }
        None
    }

    /// Focus an existing pane inside this window for MCP `open_session(..., focus: true)`.
    pub(crate) fn mcp_focus_pane(
        &mut self,
        pane_id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self.focus_pane(pane_id, window, cx);
    }

    /// Open a saved bookmark session in a new tab (front or behind, matching `focus`) via
    /// NekoTerm's normal connect flow.
    pub(crate) fn mcp_open_new_bookmark_tab(
        &mut self,
        bookmark_id: String,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dest = if focus {
            Dest::NewTab
        } else {
            Dest::NewTabBehind
        };
        self.connect_bookmark(bookmark_id, dest, window, cx);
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
                self.set_widgets_visible(false, cx);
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
                self.flight_event(
                    src,
                    crate::flight_recorder::SessionEventKind::AiCommand,
                    &format!("inserted: {clean}"),
                    cx,
                );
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
            cancel_label: None,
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
                    if let Some(t) = r.ws.pane(src).and_then(|p| p.view.terminal(cx))
                        && t.update(cx, |v, cx| v.paste_text(&text, cx))
                    {
                        r.flight_event(
                            src,
                            crate::flight_recorder::SessionEventKind::AiCommand,
                            &format!("inserted: {text}"),
                            cx,
                        );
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
            cancel_label: None,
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
                        r.flight_event(
                            src,
                            crate::flight_recorder::SessionEventKind::AiCommand,
                            &format!("run: {text}"),
                            cx,
                        );
                    }
                });
            }),
        };
        self.open_dialog(DialogKind::Confirm(spec), window, cx);
    }

    fn fleet_summary(&self, cx: &gpui::App) -> crate::widgets_panel::FleetSummary {
        let mut out = crate::widgets_panel::FleetSummary {
            // The main row's tabs: a session's windows are not among them (it shows the session once).
            tabs: self.main_row_tab_ids().len(),
            broadcast_label: match self.effective_broadcast(cx).scope() {
                None => "Off".into(),
                Some(broadcast::Scope::Tab) => "This tab".into(),
                Some(broadcast::Scope::All) => "All tabs".into(),
            },
            ..Default::default()
        };
        for (id, ps) in self.ws.panes() {
            // A pane mirrored from a tmux window is the session's, not a local shell of its own.
            if self.is_tmux_pane(id) {
                out.tmux_panes += 1;
                continue;
            }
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
                Pane::Notice(_) | Pane::CastReplay(_) => {}
            }
        }
        out.transfers = crate::window_hub::active_transfers_across_windows_with_local(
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

    pub(super) fn rail_transfer_badge(&self, cx: &gpui::App) -> RailTransferBadge {
        let displayed = if self.server_visible() {
            self.active_host(cx).map(|a| a.0)
        } else {
            None
        };
        let running = crate::window_hub::active_transfers_across_windows_with_local(
            Some((self.window_id, self.unified_active_transfers(cx))),
            cx,
        );
        let unfocused = self.strip_unfocused(cx);
        let attention = self
            .docks_wanting_attention(cx)
            .iter()
            .any(|h| Some(h) != displayed.as_ref());
        let inband_attention = self
            .ws
            .panes()
            .filter(|(_, ps)| {
                ps.view
                    .terminal(cx)
                    .is_some_and(|t| t.read(cx).inband_needs_you())
            })
            .count();
        RailTransferBadge {
            running,
            unfocused,
            attention,
            inband_attention,
        }
    }

    pub(super) fn rail_transfer_badge_changed(&self, cx: &gpui::App) -> bool {
        let current = self.rail_transfer_badge(cx);
        if current != self.last_rail_transfer_badge.get() {
            self.last_rail_transfer_badge.set(current);
            true
        } else {
            false
        }
    }

    pub(crate) fn refresh_transfers_from_other_window(&mut self, cx: &mut Context<Self>) {
        if let Some(panel) = self.transfers_panel.clone() {
            cx.defer(move |cx| panel.update(cx, |p, cx| p.refresh_live(cx)));
        }
        self.refresh_strips(cx);
        if self.status_bar_visible() {
            self.notify_status_bar(cx);
        }
        // The rail's Files badge and in-band tab/pane attention marks are the only parts of Root
        // chrome that display transfer state directly (`WidgetsPanel` refreshes on its own 1s
        // timer); skip invalidating all of Root when none of them changed.
        if self.rail_transfer_badge_changed(cx) {
            cx.notify();
        }
    }

    pub(super) fn notify_transfers_changed(&mut self, cx: &mut Context<Self>) {
        self.refresh_transfers_from_other_window(cx);
        let win = self.window_id;
        cx.defer(move |cx| {
            crate::window_hub::broadcast_transfers_changed(Some(win), cx);
        });
    }

    pub(crate) fn unified_active_transfers_public(
        &self,
        cx: &gpui::App,
    ) -> crate::transfers_view::TransferCounts {
        self.unified_active_transfers(cx)
    }

    fn unified_active_transfers(&self, cx: &gpui::App) -> crate::transfers_view::TransferCounts {
        let mut counts = crate::transfers_view::TransferCounts::default();
        let add_files = |counts: &mut crate::transfers_view::TransferCounts,
                         f: &gpui::Entity<crate::files::FilesView>| {
            let f = f.read(cx);
            counts.unfinished += f.unfinished_transfers();
            counts.paused += f.paused_transfers();
        };
        for (id, ps) in self.ws.panes() {
            if let Some(f) = self.files_of_id(id, cx) {
                add_files(&mut counts, &f);
            }
            if let Some(tv) = ps.view.terminal(cx)
                && tv.read(cx).has_active_inband_transfer()
            {
                counts.unfinished += 1;
            }
        }
        for d in &self.docks {
            if let Some(f) = self.files_of_id(d.id, cx) {
                add_files(&mut counts, &f);
            }
        }
        counts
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
                        crate::files::Link::Down(_) | crate::files::Link::WaitingReconnect(_)
                            if offline.is_none() =>
                        {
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
                        crate::files::Link::Down(_) | crate::files::Link::WaitingReconnect(_)
                            if offline.is_none() =>
                        {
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
        let ssh_view = self
            .ws
            .active_pane()
            .and_then(|(_, ps)| ps.view.as_ssh().cloned());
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
        if let Some(why) = view.read(cx).no_forwards_reason() {
            self.toast(ToastLevel::Info, format!("Port forwards are {why}."), cx);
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
        // The bookmark this pane was opened from, if any: what "from bookmark" and "Save to
        // bookmark" are about. A quick connect has none, so every forward is this session's.
        let bookmark_id = self
            .ws
            .panes()
            .find(|(_, ps)| matches!(&ps.view, Pane::Ssh(v) if v == view))
            .and_then(|(_, ps)| ps.live_bookmark_id(cx).map(str::to_string));
        let store = cx.try_global::<Services>().map(|s| s.store().clone());
        let save: Option<app::SaveForwardCb> = bookmark_id.clone().map(|id| {
            let store = store.clone();
            let cb: app::SaveForwardCb = std::rc::Rc::new(move |spec, _cx| {
                let store = store
                    .as_ref()
                    .ok_or_else(|| "The bookmark store is not available.".to_string())?;
                store
                    .update_bookmark_merged(&id, |old, _| {
                        crate::forwards_ui::with_forward_saved(old, spec)
                    })
                    .map_err(|e| app::describe_store_error(&e))?
                    .map(|_| ())
            });
            cb
        });
        let connect_time = view.read(cx).configured_forwards();
        let record = std::rc::Rc::new(self.flight_forward_recorder(view, backend.clone(), cx));
        let make =
            move |backend, saved: Vec<nekoterm_core::ssh::ForwardSpec>| app::PortForwardsSpec {
                backend,
                on_change: Some(std::rc::Rc::new(move |cx| {
                    record(cx);
                    let _ = weak.update(cx, |_, cx| cx.notify());
                })),
                saved,
                save,
            };
        // The bookmark's forwards are read when the dialog opens, off the UI thread: a forward
        // saved earlier (or removed in the editor) shows as it is now, not as it was at connect
        // time. The connect-time list stands in when the store cannot be read.
        let (Some(id), Some(store)) = (bookmark_id, store) else {
            self.open_dialog(
                DialogKind::PortForwards(make(backend, connect_time)),
                window,
                cx,
            );
            return;
        };
        let read = cx.background_spawn(async move {
            store
                .get_bookmark(&id)
                .ok()
                .map(|b| crate::forwards_ui::saved_specs(&b))
        });
        let view = view.clone();
        cx.spawn_in(window, async move |this, cx| {
            let saved = read.await.unwrap_or(connect_time);
            let _ = this.update_in(cx, |root, window, cx| {
                if root.has_port_forwards_modal() {
                    return;
                }
                // The session may have ended while the store was read: say so, do not drop it.
                let Some(backend) = view.read(cx).forwards_backend() else {
                    root.toast(
                        ToastLevel::Info,
                        "Port forwards could not open: the SSH session is no longer connected."
                            .into(),
                        cx,
                    );
                    return;
                };
                if root.focus_state(window, cx).blocks_content() {
                    root.toast(
                        ToastLevel::Info,
                        "Port forwards could not open: close the dialog in the way first.".into(),
                        cx,
                    );
                    return;
                }
                root.open_dialog(DialogKind::PortForwards(make(backend, saved)), window, cx);
            });
        })
        .detach();
    }

    /// Open the file browser as a pane of the tab ("Open files as a pane"; "Open files for this
    /// host" is the side panel's Server view, `open_files_in_panel`). With a bookmark it goes
    /// next to the active SSH pane, or in a tab of its own when the active pane is not SSH. Without
    /// one (the action) it is for the active SSH pane's own host and needs that pane; any other
    /// pane is told to use a bookmark. The browser makes its own connection through the ordinary
    /// flow (trust, unlock and password prompts). A toggle per tab and host
    /// (`files_toggle::decide`): an existing Files pane for the host is focused, or closed when
    /// the keyboard is in it (the bookmark menu never closes).
    fn open_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.ws.active_pane().map(|(id, ps)| {
            let ssh_view = ps.view.as_ssh().cloned();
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
        if !is_ssh {
            self.toast(
                ToastLevel::Info,
                "A Files pane opens for an SSH tab. In the side panel, the Server view shows the files of the tab you are on."
                    .into(),
                cx,
            );
            return;
        }
        // Toggle: a Files pane for this host in this tab is focused, or closed when the keyboard
        // is already in it. The host is the bookmark's (the sidebar menu: it never closes, the
        // keyboard did not come through the pane) or the active SSH pane's own.
        let host = view.as_ref().map(|v| v.read(cx).host_key());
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

            // Closing needs the keyboard to have come through the panes (not the sidebar, the
            // quick-connect bar, the palette or a dialog) and not the bookmark menu.
            let owner = self.focus_state(window, cx).owner();
            let allow_close = files_toggle::may_close(owner, false);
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
                } else {
                    self.toast(
                        ToastLevel::Info,
                        "There is not enough room to split this pane.".into(),
                        cx,
                    );
                    return;
                }
            }
        }
        match pane_bookmark {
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
            // Nothing the user pressed ended it: say why the view changed.
            if let Some(text) = panes::zoom_end_notice(Some(zoomed), &prompts) {
                self.toast(ToastLevel::Info, text, cx);
            }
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
        // Worded for the tab the broadcast was started in: a tmux window is not "a tab".
        let tmux_window = self.broadcast_in_tmux_window(cx);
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
        self.broadcast_ended(ended, tmux_window, cx);
    }

    /// Whether the running broadcast is of one tab that is a tmux window (read before the hub ends
    /// it, which forgets its tab): the wording of why it ended depends on it.
    fn broadcast_in_tmux_window(&self, cx: &gpui::App) -> bool {
        crate::window_hub::global_broadcast(cx)
            .active_scope_tab()
            .is_some_and(|t| self.tmux_virtual_tab(t).is_some())
    }

    fn broadcast_active_closed(&mut self, id: PaneId, cx: &mut Context<Self>) {
        if crate::window_hub::global_broadcast(cx).is_on() {
            self.publish_local_prod_panes(cx);
            let tmux_window = self.broadcast_in_tmux_window(cx);
            let ended = crate::window_hub::broadcast_active_closed(Some(self.window_id), id, cx);
            self.broadcast_ended(ended, tmux_window, cx);
        }
    }

    /// Say why broadcast ended by itself.
    fn broadcast_ended(
        &mut self,
        ended: Option<broadcast::Ended>,
        tmux_window: bool,
        cx: &mut Context<Self>,
    ) {
        self.derive_broadcast_flags(cx);
        if let Some(e) = ended {
            self.toast(
                ToastLevel::Info,
                tmux::broadcast_end_text(e, tmux_window).into(),
                cx,
            );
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
            let tmux_window = self.broadcast_in_tmux_window(cx);
            let ended = crate::window_hub::broadcast_leave(Some(self.window_id), &plan.leave, cx);
            self.toast(
                ToastLevel::Info,
                "A password was typed: panes that were not asking for one left the broadcast."
                    .into(),
                cx,
            );
            self.broadcast_ended(ended, tmux_window, cx);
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
            // The legacy encoding decides: it sends a CR or LF for every key the other encodings
            // submit with, so a receiver in the Kitty keyboard mode is not missed.
            crate::view::Typed::Key {
                key,
                key_char,
                mods,
                pre_submit,
                ..
            } if crate::prod_shield::is_submit_key(
                key,
                key_char.as_deref(),
                *mods,
                alacritty_terminal::term::TermMode::NONE,
            ) && !receivers.is_empty() =>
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
            let typed = self.typed_prefixes_of_prod(&go, cx);
            if let Some(hit) = crate::prod_shield::inspect_paste(&typed, &text, &custom) {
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
                    cancel_label: None,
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
                                cancel_label: None,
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

    /// The window's tabs as the Files Prod locks depend on them: each SSH pane (with its tab's
    /// name as the strip shows it and its host) and each docked browser (with its host).
    fn files_lock_tabs(&self, cx: &gpui::App) -> Vec<FilesLockTab> {
        let mut out: Vec<FilesLockTab> = self
            .ws
            .panes()
            .filter_map(|(id, ps)| match &ps.view {
                Pane::Ssh(v) => Some(FilesLockTab {
                    pane: id,
                    tab: self.strip_name_of(id, ps),
                    host: v.read(cx).host_key(),
                }),
                _ => None,
            })
            .chain(self.docks.iter().map(|d| FilesLockTab {
                pane: d.id,
                tab: String::new(),
                host: d.host.clone(),
            }))
            .collect();
        out.sort_by_key(|t| t.pane);
        out
    }

    /// Zero-allocation check whether `self.files_lock_tabs(cx) == self.files_lock_seen`.
    /// Preserves the audit 2 K8 safety invariant in `cx.observe_self` without allocating a `Vec`,
    /// cloning `String`s, or running `O(P*T)` `tab_index_of` scans on every root notify.
    fn files_lock_matches(&self, cx: &gpui::App) -> bool {
        let mut matched = 0usize;
        let mut tab_panes = 0usize;
        for tab in &self.ws.tabs {
            let mismatch = tab.any_pane(|id| {
                let Some(ps) = self.ws.pane(id) else {
                    return false;
                };
                tab_panes += 1;
                let Pane::Ssh(v) = &ps.view else {
                    return false;
                };
                let Ok(idx) = self.files_lock_seen.binary_search_by_key(&id, |t| t.pane) else {
                    return true;
                };
                let seen = &self.files_lock_seen[idx];
                if seen.tab != tab.title || !v.read(cx).host_key_matches(&seen.host) {
                    return true;
                }
                matched += 1;
                false
            });
            if mismatch {
                return false;
            }
        }
        for d in &self.docks {
            let Ok(idx) = self.files_lock_seen.binary_search_by_key(&d.id, |t| t.pane) else {
                return false;
            };
            let seen = &self.files_lock_seen[idx];
            if !seen.tab.is_empty() || seen.host != d.host {
                return false;
            }
            matched += 1;
        }
        matched == self.files_lock_seen.len() && tab_panes == self.ws.panes().count()
    }

    /// The name the tab strip shows for the tab holding `pane` (its name, else its label).
    fn strip_name_of(&self, pane: PaneId, ps: &PaneState) -> String {
        self.ws
            .tab_index_of(pane)
            .and_then(|i| self.ws.tabs.get(i))
            .map(|t| t.title.clone())
            .unwrap_or_else(|| ps.title.clone())
    }

    /// Sync SFTP Prod-Lock onto every standalone and docked `FilesView` in this window.
    /// For docked views, Production status is the union of `Dock::state` and every open SSH pane
    /// sharing `Dock::host` (fail-safe).
    pub(super) fn sync_files_prod_locks(&mut self, cx: &mut Context<Self>) {
        self.files_lock_seen = self.files_lock_tabs(cx);
        let lock_on = crate::prod_shield::sftp_lock_enabled(&self.settings);
        // The open SSH tabs per host, with their tab labels: a docked browser's lock follows
        // them and names the one that made it Production (`files::files_prod_lock`).
        let mut by_host: HashMap<
            files_toggle::HostKey,
            Vec<(String, crate::prod_shield::PaneEnv)>,
        > = HashMap::new();
        let mut locks: Vec<(
            Entity<crate::files::FilesView>,
            Option<crate::files::ProdLockInfo>,
        )> = Vec::new();
        let mut production: Vec<PaneId> = Vec::new();
        for (id, ps) in self.ws.panes() {
            let env = self.pane_state_env_label(id, ps, cx);
            if env.is_production {
                production.push(id);
            }
            if let Pane::Ssh(v) = &ps.view {
                if let Some(f) = v.read(cx).files_view() {
                    locks.push((f, crate::files::files_prod_lock(lock_on, &env, &[])));
                }
                // Named as the tab strip shows its tab (the tab's name, else its label).
                let tab = self.strip_name_of(id, ps);
                by_host
                    .entry(v.read(cx).host_key())
                    .or_default()
                    .push((tab, env));
            }
        }
        for d in &self.docks {
            let own = self.pane_state_env_label(d.id, &d.state, cx);
            let same_host = by_host.get(&d.host).map(Vec::as_slice).unwrap_or(&[]);
            if let Some(f) = d.state.view.files(cx) {
                locks.push((f, crate::files::files_prod_lock(lock_on, &own, same_host)));
            }
        }
        for (f, info) in locks {
            f.update(cx, |v, cx| v.set_prod_lock(info, cx));
        }
        if lock_on {
            for pane in production {
                crate::files::flight_undo::RunningUndos::stop_pane_turned_prod(pane, cx);
            }
        }
    }

    /// Collect all live connected remote `FilesView`s in this window (excluding `exclude_owner`)
    /// as destination candidates for direct SFTP server-to-server copy.
    fn collect_remote_copy_targets(
        &self,
        exclude_owner: u64,
        cx: &gpui::App,
    ) -> Vec<crate::files::server_copy::RemoteCopyTarget> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut push_view = |f: Entity<crate::files::FilesView>| {
            let fv = f.read(cx);
            let oid = fv.owner_id();
            if oid == exclude_owner || !seen.insert(oid) {
                return;
            }
            if let Some(target) = fv.copy_target_info(f.downgrade()) {
                out.push(target);
            }
        };
        for (_, ps) in self.ws.panes() {
            if let Pane::Ssh(v) = &ps.view
                && let Some(f) = v.read(cx).files_view()
            {
                push_view(f);
            }
        }
        for d in &self.docks {
            if let Some(f) = d.state.view.files(cx) {
                push_view(f);
            }
        }
        out
    }

    /// Open the remote-to-remote copy destination modal and stream selected items directly from
    /// source SFTP client to destination SFTP client via `run_transfer_with` (zero local temp files).
    pub(super) fn open_server_copy_dialog(
        &mut self,
        req: crate::files::CopyToServerRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = self.collect_remote_copy_targets(req.src_owner, cx);
        if targets.is_empty() {
            self.toast(
                ToastLevel::Info,
                "Open another connected server's Files view first to copy between servers.".into(),
                cx,
            );
            return;
        }
        let (initial_idx, initial_dest) = match &req.preferred_target {
            Some((oid, dir)) => match targets.iter().position(|t| t.owner_id == *oid) {
                Some(i) => (i, Some(dir.clone())),
                None => (0, None),
            },
            None => (0, None),
        };
        let count = req.items.len();
        let summary = if count == 1 {
            format!(
                "Copy \"{}\" from {}",
                crate::files::model::safe_text(&req.items[0].0),
                crate::ui::display::display_text(&req.src_label, 60)
            )
        } else {
            format!(
                "Copy {count} items from {}",
                crate::ui::display::display_text(&req.src_label, 60)
            )
        };
        let targets_for_run = targets.clone();
        let dialog = cx.new(|cx| {
            crate::files::server_copy::ServerCopyDialog::new(
                summary,
                targets,
                initial_idx,
                initial_dest,
                cx,
            )
        });
        let focus = dialog.read(cx).focus_handle(cx);
        let modal_id = self.push_custom_modal(dialog.clone().into(), focus, None, window, cx);
        let sub = cx.subscribe_in(
            &dialog,
            window,
            move |this, _d, ev: &crate::files::server_copy::ServerCopyEvent, window, cx| {
                this.remove_modal(modal_id, window, cx);
                let crate::files::server_copy::ServerCopyEvent::Copy {
                    target_idx,
                    dest_dir,
                    confirmed_for_prod,
                } = ev
                else {
                    return;
                };
                let Some(target) = targets_for_run.get(*target_idx).cloned() else {
                    return;
                };
                // Fail closed if the destination view closed or disconnected while the modal was open.
                let Some(dest_view) = target.view.upgrade() else {
                    this.toast(
                        ToastLevel::Warning,
                        "Destination file browser was closed; copy cancelled.".into(),
                        cx,
                    );
                    return;
                };
                if dest_view.read(cx).current_client().is_none() {
                    this.toast(
                        ToastLevel::Warning,
                        "Destination server disconnected; copy cancelled.".into(),
                        cx,
                    );
                    return;
                }
                // Re-check Prod-Lock on the live destination view (mid-dialog TOCTOU guard).
                let live_prod = dest_view.read(cx).is_prod_locked();
                if crate::files::dialogs::prod_lock_mid_dialog_aborted(
                    *confirmed_for_prod,
                    live_prod,
                ) {
                    this.toast(
                        ToastLevel::Warning,
                        "Destination became Production-locked while the dialog was open; copy cancelled."
                            .into(),
                        cx,
                    );
                    return;
                }
                this.start_remote_to_remote_copy(req.clone(), target, dest_dir.clone(), cx);
            },
        );
        if let Some(m) = self.modals.iter_mut().find(|m| m.id == modal_id) {
            m._sub = Some(sub);
        }
        cx.notify();
    }

    fn start_remote_to_remote_copy(
        &mut self,
        req: crate::files::CopyToServerRequest,
        target: crate::files::server_copy::RemoteCopyTarget,
        dest_dir: nekoterm_core::ssh::sftp::RemotePath,
        cx: &mut Context<Self>,
    ) {
        let count = req.items.len();
        let dst_label = crate::ui::display::display_text(&target.label, 60);
        self.toast(
            ToastLevel::Info,
            format!(
                "Copying {count} item{} directly to {dst_label}...",
                if count == 1 { "" } else { "s" }
            ),
            cx,
        );

        let src_client = req.src_client.clone();
        let dst_client = target.client.clone();
        let from_dir = req.from_dir.clone();
        let items = req.items.clone();
        let dest_view = target.view.clone();

        let Ok(job) = nekoterm_core::ssh::runtime::spawn(async move {
            use nekoterm_core::ssh::sftp::{
                ConflictPolicy, ControlToken, Place, RemoteNames, TransferHooks, TransferOptions,
                run_transfer_with,
            };
            let mut ok_count = 0usize;
            let mut first_err: Option<String> = None;
            for (raw_name, _kind) in items {
                let src = Place::Remote(src_client.clone(), from_dir.join(&raw_name));
                let dst = Place::Remote(dst_client.clone(), dest_dir.join(&raw_name));
                let opts = TransferOptions {
                    conflict: ConflictPolicy::Rename,
                    remote_to_remote_names: RemoteNames::Sanitize,
                    ..TransferOptions::default()
                };
                match run_transfer_with(
                    &src,
                    &dst,
                    opts,
                    ControlToken::new(),
                    TransferHooks::default(),
                )
                .await
                {
                    Ok(_) => ok_count += 1,
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e.to_string());
                        }
                    }
                }
            }
            (ok_count, first_err)
        }) else {
            self.toast(
                ToastLevel::Error,
                "Background SSH runtime is unavailable.".into(),
                cx,
            );
            return;
        };

        cx.spawn(async move |this, cx| {
            let res = cx.background_spawn(job).await;
            let _ = this.update(cx, |root, cx| {
                if let Some(dv) = dest_view.upgrade() {
                    dv.update(cx, |v, cx| v.refresh(cx));
                }
                match res {
                    Ok((ok_count, None)) => root.toast(
                        ToastLevel::Success,
                        format!(
                            "Copied {ok_count} item{} to {dst_label}.",
                            if ok_count == 1 { "" } else { "s" }
                        ),
                        cx,
                    ),
                    Ok((ok_count, Some(err))) => root.toast(
                        ToastLevel::Warning,
                        format!(
                            "Copied {ok_count} of {count} items to {dst_label} (error: {err})."
                        ),
                        cx,
                    ),
                    Err(_) => root.toast(
                        ToastLevel::Error,
                        "Server-to-server copy was interrupted.".into(),
                        cx,
                    ),
                }
            });
        })
        .detach();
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

    /// The text already typed on the line of each Production pane in `panes`: a paste with a line
    /// break runs together with it.
    fn typed_prefixes_of_prod(&self, panes: &[PaneId], cx: &gpui::App) -> Vec<String> {
        let envs = self.pane_envs_for(panes, cx);
        panes
            .iter()
            .filter(|p| envs.get(p).is_some_and(|e| e.is_production))
            .filter_map(|p| self.ws.pane(*p).and_then(|ps| ps.view.terminal(cx)))
            .flat_map(|tv| tv.read(cx).typed_prefixes())
            .collect()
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
            if let Some((line, hit)) = tv.read(cx).firewall_hit(custom_rules) {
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
        let (title, message) = crate::prod_shield::block_wording(hit.rule, bc_targets.len());
        let this = cx.entity();
        let spec = app::ConfirmSpec {
            title,
            message,
            confirm_label: "Run anyway".into(),
            cancel_label: None,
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
        if matches!(
            ps.view,
            Pane::RemoteDesktop(_) | Pane::Notice(_) | Pane::CastReplay(_)
        ) {
            return;
        }
        let next = !ps.view.is_observe(cx);
        if next {
            crate::files::flight_undo::RunningUndos::stop_all(cx);
        }
        let Some(ps) = self.ws.pane(pane) else {
            return;
        };
        let (conn, own_bm, _, _) = self.mcp_pane_ssh_identity(pane, ps, false, cx);
        let ssh_conn_id = conn.map(|c| c.id());
        let mut observe_panes = vec![pane.raw()];
        let mut observe_bms = Vec::new();
        if let Some(bm) = own_bm {
            observe_bms.push(bm);
        }
        if next {
            // Include tmux gateway (if `pane` is a tmux child) and all tmux child panes of the
            // gateway (or of `pane` if `pane` itself is a gateway).
            let gateway_id = self
                .tmux_gateway_of_pane(pane)
                .or_else(|| self.tmux_gateways.contains_key(&pane).then_some(pane));
            if let Some(gw_id) = gateway_id {
                if !observe_panes.contains(&gw_id.raw()) {
                    observe_panes.push(gw_id.raw());
                }
                if let Some(gw_bm) = self.mcp_resolved_bookmark_id(gw_id, cx)
                    && !observe_bms.contains(&gw_bm)
                {
                    observe_bms.push(gw_bm);
                }
                for (cid, _) in self.ws.panes() {
                    if self.tmux_gateway_of_pane(cid) == Some(gw_id)
                        && !observe_panes.contains(&cid.raw())
                    {
                        observe_panes.push(cid.raw());
                    }
                }
            }
        }
        if let Some(ps) = self.ws.pane(pane) {
            ps.view.set_observe(next, cx);
        }
        if next {
            crate::mcp_bridge::on_observe_enabled(&observe_panes, &observe_bms, ssh_conn_id, cx);
        }
        // A gateway's Observe is its tmux panes' too, those that exist already included.
        if self.tmux_gateways.contains_key(&pane) {
            self.reapply_tmux_observe(pane, cx);
        }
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

    /// Clear and return the open context menu only if its entity matches `id`, so a stale
    /// dismiss/choose event from an already-replaced menu cannot clobber the current one.
    pub(super) fn take_active_menu_if(&mut self, id: gpui::EntityId) -> Option<ActiveMenu> {
        if self
            .active_menu
            .as_ref()
            .is_some_and(|m| m.menu.entity_id() == id)
        {
            self.active_menu.take()
        } else {
            None
        }
    }

    /// Open a root-owned context menu, enforcing `blocks_content()`, wiring the shared
    /// `MenuEvent::{Chosen, Dismissed}` lifecycle (entity-ID-guarded clearing, outside-dismiss
    /// toggle slot recording, focus restoration, `sync_focus`, and `cx.notify()`), and storing
    /// the menu in `self.active_menu`.
    pub(super) fn show_context_menu(
        &mut self,
        spec: ContextMenuSpec<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_choose: impl FnOnce(&mut Self, &str, MenuKind, &mut Window, &mut Context<Self>) + 'static,
    ) {
        use crate::ui::menu::{ContextMenu, MenuEvent};
        if self.focus_state(window, cx).blocks_content() {
            return;
        }
        let submenu = spec.parent.is_some();
        let items = match spec.parent {
            Some(p) => crate::ui::menu::with_back_row(spec.items, p),
            None => spec.items,
        };
        let menu = cx.new(|cx| {
            let m = ContextMenu::new(items, spec.at, self.palette, cx);
            if submenu { m.with_back() } else { m }
        });
        let focus = spec.focus;
        let dismiss_slot = spec.dismiss_slot;
        let mut on_choose = Some(on_choose);
        let sub = cx.subscribe_in(&menu, window, move |this, m, ev: &MenuEvent, window, cx| {
            let Some(active) = this.take_active_menu_if(m.entity_id()) else {
                return;
            };
            if matches!(ev, MenuEvent::Dismissed)
                && let Some(pos) = m.read(cx).dismissed_outside_at()
            {
                match dismiss_slot {
                    MenuDismissSlot::None => {}
                    MenuDismissSlot::ShellMenu => {
                        this.shell_menu_dismissed = Some((Instant::now(), pos));
                    }
                    MenuDismissSlot::EntryMenu => {
                        this.entry_menu_dismissed = Some((Instant::now(), pos));
                    }
                }
            }
            match focus {
                MenuFocusPolicy::RestoreActivePane | MenuFocusPolicy::RestoreActivePaneOnEvent => {
                    let restore = match (focus, ev) {
                        (_, MenuEvent::Chosen(_))
                        | (MenuFocusPolicy::RestoreActivePaneOnEvent, MenuEvent::Dismissed) => true,
                        (MenuFocusPolicy::RestoreActivePane, MenuEvent::Dismissed) => {
                            crate::ui::focus::restore_after_dismiss(
                                window.focused(cx),
                                m.focus_handle(cx),
                            )
                        }
                        (MenuFocusPolicy::KeepFocus, _) => false,
                    };
                    if restore {
                        this.intent = Some(Intent::ActivePane);
                    }
                    this.sync_focus(window, cx);
                    if let MenuEvent::Chosen(id) = ev
                        && let Some(cb) = on_choose.take()
                    {
                        cb(this, id, active.kind, window, cx);
                    }
                }
                MenuFocusPolicy::KeepFocus => {
                    if let MenuEvent::Chosen(id) = ev
                        && let Some(cb) = on_choose.take()
                    {
                        cb(this, id, active.kind, window, cx);
                    }
                    this.sync_focus(window, cx);
                }
            }
            cx.notify();
        });
        self.active_menu = Some(ActiveMenu {
            kind: spec.kind,
            stale: spec.stale,
            focus,
            menu,
            _sub: sub,
        });
        self.sync_focus(window, cx);
        cx.notify();
    }

    /// Close the open root-owned context menu when its [`MenuStaleRule`] says what it was opened
    /// for is gone (window deactivated, palette/modal opened, pane/tab closed, toolbar hidden).
    pub(super) fn check_active_menu(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(active) = &self.active_menu else {
            return;
        };
        let (rule, focus) = (active.stale, active.focus);
        let ctx = MenuStaleContext {
            window_active: window.is_window_active(),
            palette_open: self.palette_view.is_some(),
            modals_open: !self.modals.is_empty(),
            pane_question_open: self.window_question(window, cx).is_some(),
            toolbar_editor_open: self.toolbar_editor.is_some(),
            toolbar_visible: self.toolbar_height() > 0.0,
        };
        let stale = rule.is_stale(
            ctx,
            |pane| self.ws.is_active(pane),
            |pane| self.ws.tab_index_of(pane) == Some(self.ws.active),
            |tab_id| self.ws.tab_index_by_id(tab_id).is_some(),
            || !self.ws.tabs.is_empty(),
        );
        if stale {
            self.active_menu = None;
            let restore_pane = focus == MenuFocusPolicy::RestoreActivePane;
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| {
                    if restore_pane {
                        r.intent = Some(Intent::ActivePane);
                    }
                    r.sync_focus(window, cx);
                    cx.notify();
                })
            });
        }
    }

    fn open_pane_header_menu(
        &mut self,
        pane: PaneId,
        at: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        let items = tab_menu::pane_options_items(
            observe,
            opt_out,
            self.keymap.label(&Action::ToggleObserveMode),
        );
        self.show_context_menu(
            ContextMenuSpec::new(
                MenuKind::PaneHeader,
                MenuStaleRule::PaneInActiveTab(pane),
                MenuFocusPolicy::RestoreActivePane,
                at,
                items,
            ),
            window,
            cx,
            move |this, id, _, window, cx| match id {
                "pane_toggle_observe" => this.toggle_observe_pane(pane, window, cx),
                "pane_toggle_broadcast_opt_out" => {
                    this.toggle_pane_broadcast_opt_out(pane, window, cx)
                }
                "toggle_broadcast_tab" => this.run_action(
                    Action::ToggleBroadcast {
                        scope: crate::ui::broadcast::Scope::Tab,
                    },
                    window,
                    cx,
                ),
                "toggle_broadcast_all" => this.run_action(
                    Action::ToggleBroadcast {
                        scope: crate::ui::broadcast::Scope::All,
                    },
                    window,
                    cx,
                ),
                _ => {}
            },
        );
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
        if self.tmux_refuses_move(&[pane], &[]) {
            self.toast(
                ToastLevel::Info,
                "A tmux pane stays in its tmux window's tab.".into(),
                cx,
            );
            return;
        }
        let from_tab_id = self
            .ws
            .tab_index_of(pane)
            .and_then(|i| self.ws.tabs.get(i))
            .map(|t| t.id);
        let tab_id = panes::alloc_tab_id();
        let shown_before = self.shown_tab();
        if self.ws.detach_pane(pane, tab_id, title).is_none() {
            self.toast(
                ToastLevel::Info,
                "This tab has one pane: there is nothing to detach.".into(),
                cx,
            );
            return;
        }
        if self.tmux_gateways.contains_key(&pane)
            && let Some(from) = from_tab_id
        {
            crate::ui::tmux_rows::rekey_last(&mut self.tmux_last_window, from, tab_id);
        }
        // The new tab is shown now: a tab change like a drag to the strip.
        self.on_shown_tab_changed(shown_before, window, cx);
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
        self.show_context_menu(
            ContextMenuSpec::new(
                MenuKind::Snap,
                MenuStaleRule::PaneInActiveTab(pane),
                MenuFocusPolicy::RestoreActivePane,
                at,
                tab_menu::snap_menu_items(),
            ),
            window,
            cx,
            move |this, id, _, window, cx| {
                if let Some(idx) = id
                    .strip_prefix("snap_")
                    .and_then(|s| s.parse::<usize>().ok())
                    && let Some(zone) = SnapZone::ALL.get(idx).copied()
                {
                    this.snap_pane(pane, zone, window, cx);
                }
            },
        );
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
        // Between the toolbar + vertical tab bar when attached left, and the drawer + toolbar +
        // vertical tab bar when attached right.
        let ins = self.rail_insets();
        let (v_left, v_right) = self.vertical_tab_insets();
        let start = ins.left + v_left;
        let end = f32::from(window.viewport_size().width)
            - self.active_right_drawer_width(window)
            - ins.right
            - v_right;
        let (l, r) = crate::left_panel::drag_side(
            side,
            x,
            start,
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
        let (v_left, v_right) = self.vertical_tab_insets();
        let x = match side {
            // The bottom dock has its own grip (`nudge_bottom_height`).
            Side::Left | Side::Bottom => ins.left + v_left + l + dx,
            Side::Right => {
                f32::from(window.viewport_size().width)
                    - self.active_right_drawer_width(window)
                    - ins.right
                    - v_right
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
        let widths = [self.sidebar_width.max(min), self.right_width.max(min)];
        let widths = [0, 1].map(|i| which[i].then_some(widths[i]));
        if widths.iter().all(Option::is_none) {
            return;
        }
        // The widths before a pair widened a side are part of the panel's memory: the widths go
        // in the same write as the app's panel value (`Root::send_panel`).
        self.send_panel(widths, cx);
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
        ps.view.protocol_label(cx)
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
        // A tmux window is listed as "<session> › <window>".
        // The numbers are the main row's (what the strip shows and Ctrl+Alt+N reaches), and a
        // window has none.
        let (listed_specs, numbers) = self.picker_specs(cx);
        let listed: HashMap<u64, String> =
            listed_specs.into_iter().map(|s| (s.id, s.title)).collect();
        let opened_from_private = self
            .ws
            .tabs
            .get(self.ws.active)
            .is_some_and(|t| self.tab_is_private(t));
        let tab_entries: Vec<crate::palette_view::TabEntry> = self
            .ws
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| crate::palette_view::TabEntry {
                tab_id: t.id,
                number: numbers.get(i).copied().flatten(),
                title: listed
                    .get(&t.id)
                    .cloned()
                    .unwrap_or_else(|| t.title.clone()),
                protocol: self.tab_protocol(t, cx),
                private: self.tab_is_private(t),
            })
            .collect();
        let initial_mru = self.palette_mru.clone();
        let p = cx.new(|cx| {
            let mut pal = CommandPalette::new(window, log_ended, cx);
            pal.set_mru(initial_mru, cx);
            pal.set_tabs(tab_entries, cx);
            pal
        });
        let sub = cx.subscribe_in(
            &p,
            window,
            move |this, pal, req: &AppRequest, window, cx| {
                let mru_key = pal.update(cx, |p, _| p.take_last_mru_key());
                if matches!(
                    req,
                    AppRequest::CloseDialog
                        | AppRequest::Run(_)
                        | AppRequest::OpenShellProfile(_)
                        | AppRequest::SelectTab(_)
                        | AppRequest::Open(_)
                        | AppRequest::ConnectQuick(_)
                ) {
                    this.close_palette(window, cx);
                }
                if !matches!(req, AppRequest::CloseDialog) {
                    if !opened_from_private
                        && let Some(key) = mru_key
                        && (this.settings.history_enabled || !key.starts_with("recent:"))
                    {
                        this.palette_mru.record(key);
                    }
                    this.handle_request(req.clone(), None, window, cx);
                }
            },
        );
        let weak = p.downgrade();
        if !self.discovered_shells.is_empty() {
            let shells = self.discovered_shells.clone();
            p.update(cx, |p, cx| p.set_shells(shells, cx));
        }
        self.ensure_shells_fresh(cx);
        self.palette_view = Some((p, sub));
        let history_enabled = self.settings.history_enabled;
        let max_recent = (self.settings.history_max_quick_connect as usize).min(20);
        // Quick commands, saved bookmarks, layouts, and recent quick-connects are read off the UI
        // thread and added to the open palette when they arrive; the palette is usable meanwhile.
        // Guarded by the palette's weak handle so a closed-and-reopened palette never receives a
        // stale load.
        app::with_store(
            cx,
            move |svc| {
                let quick = svc.store().list_quick_commands().ok().unwrap_or_default();
                let layouts = svc.store().list_layouts().ok();
                let bookmarks = svc.store().list_bookmarks().ok().unwrap_or_default();
                let recents = if history_enabled && max_recent > 0 {
                    svc.store()
                        .recent_quick_connects(max_recent)
                        .ok()
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                (quick, layouts, bookmarks, recents)
            },
            move |root: &mut Root, res, cx| {
                let Some((quick_list, layouts_opt, bm_list, recent_list)) = res else {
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
                let bookmarks: Vec<crate::palette_view::BookmarkEntry> = bm_list
                    .into_iter()
                    .filter(|b| crate::sidebar::kind_available(&b.kind_str()))
                    .map(|b| crate::palette_view::BookmarkEntry {
                        destination: palette_bookmark_hint(&b),
                        id: b.id,
                        title: b.title,
                    })
                    .collect();
                let recents = crate::palette_view::deduplicate_recents(
                    recent_list
                        .into_iter()
                        .map(|r| crate::palette_view::RecentEntry { raw_text: r.text })
                        .collect(),
                    &bookmarks,
                );
                target.update(cx, |p, cx| {
                    p.set_recents(recents, cx);
                    p.set_store_entries(quick, bookmarks, cx);
                });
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
                QuickEvent::Connect {
                    text,
                    private,
                    session,
                } => {
                    if let Err(r) =
                        this.connect_quick_text_as(text, *private, *session, true, window, cx)
                    {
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

    /// [`Self::connect_quick_text`] with the bar's "Session" choice.
    fn connect_quick_text_as(
        &mut self,
        text: &str,
        private: bool,
        session: Option<crate::resilient::Kind>,
        close_bar: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<PaneId, quick_form::Refusal> {
        self.quick_session = session;
        let r = self.connect_quick_text(text, private, close_bar, window, cx);
        self.quick_session = None;
        r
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
        if let quick_form::Prepared::Ssh(start) = &mut prepared {
            // The bar's choice, or for a split the kind of the pane it splits.
            let kind = match at {
                Placement::Split { target, .. } => match self.ws.pane(target).map(|p| &p.view) {
                    Some(Pane::Ssh(v)) => v.read(cx).wanted_kind(),
                    _ => None,
                },
                _ => self.quick_session,
            };
            start.resilient = kind.map(|kind| crate::resilient::Plan {
                kind,
                options: Default::default(),
            });
        }
        // A split of a tab opened with `nekoterm ssh -i key` logs in with that key too.
        if let (Placement::Split { target, .. }, quick_form::Prepared::Ssh(start)) =
            (at, &mut prepared)
            && let Some(Pane::Ssh(v)) = self.ws.pane(target).map(|p| &p.view)
        {
            let v = v.read(cx);
            start.take_identity_files_of(v.options());
            start.keyed_address = v.keyed_address().map(str::to_string);
        }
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
        // A placeholder let go after another pane of its destination signed in takes that pane's
        // connection instead of logging in again.
        if let (Some(donor), quick_form::Prepared::Ssh(start)) = (self.lease_donor, &mut prepared)
            && !matches!(at, Placement::Split { .. })
            && !start.private
            && !start.force_new_connection
            && !start.degraded_secrets
            && self.settings.ssh_connection_sharing
            && !app::is_temporary(cx)
            && let Some(Pane::Ssh(v)) = self.ws.pane(donor).map(|p| &p.view)
        {
            let auth_mat =
                crate::connect::prompter::SavedSecrets::default().auth_material_for_bookmark(None);
            start.reuse_lease = v.read(cx).active_lease_for_split(
                &start.opts,
                &auth_mat,
                self.settings.ssh_connection_sharing,
            );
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
            Placement::NewTab
            | Placement::NewTabBehind
            | Placement::Dock
            | Placement::ReplaceInPlace(_) => None,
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
            && p.live_bookmark_id(cx).is_none()
            && !matches!(&p.view, Pane::Ssh(v) if v.read(cx).keyed_address().is_some())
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
        // Logged in somewhere else than the text says ("Edit and retry"): nothing to offer.
        if self
            .ws
            .pane(pane)
            .is_none_or(|ps| ps.live_quick_text(cx).is_none())
        {
            self.quick_saves.checked(pane, true);
            return;
        }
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

    /// The bookmarks changed: a "Save as bookmark" bar that is up for an address that is a bookmark
    /// now (saved from the bar, the Recent list, the sidebar ...) goes, instead of offering the
    /// same thing again.
    fn quick_offers_recheck(&mut self, cx: &mut Context<Self>) {
        let offers = self.quick_saves.offered_texts();
        if offers.is_empty() {
            return;
        }
        app::with_store(
            cx,
            move |s| -> Vec<PaneId> {
                let Ok(tree) = s.store().tree() else {
                    return Vec::new();
                };
                offers
                    .into_iter()
                    .filter(|(_, text)| {
                        !quick_save::bookmarks_for(s.store(), &tree, text).is_empty()
                    })
                    .map(|(pane, _)| pane)
                    .collect()
            },
            move |root: &mut Root, saved, cx| {
                let saved = saved.unwrap_or_default();
                for pane in &saved {
                    root.quick_saves.bookmarked(*pane);
                }
                if !saved.is_empty() {
                    cx.notify();
                }
            },
        );
    }

    /// "Save as bookmark" on the bar: the editor opens filled in from the address (the same path
    /// as "Save" in the Recent list).
    fn quick_save_accept(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        if self.quick_offer(pane, cx).is_none() {
            return;
        }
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

    /// "Save" on the bar: the bookmark is made at once from what was typed (its title is the
    /// host), with no editor in between, and the tab belongs to it. A password typed for the login
    /// goes to the vault through the usual save path (asking for the master password if there is
    /// none or it is locked): pressing Save is the one decision. The editor stays one click away
    /// ("Edit first...", or Edit on the bookmark afterwards).
    fn quick_save_now(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        if self.quick_offer(pane, cx).is_none() {
            return;
        }
        let Some(text) = self.quick_saves.accept(pane, now) else {
            return;
        };
        let b = match quick_save::prefill(&text) {
            Ok(b) => b,
            Err(e) => {
                self.quick_saves.finish_direct(pane, false);
                self.toast(ToastLevel::Warning, e, cx);
                cx.notify();
                return;
            }
        };
        let Some(svc) = app::services(cx) else {
            self.quick_saves.finish_direct(pane, false);
            return;
        };
        app::bg_in(
            window,
            cx,
            move || svc.store().create_bookmark(b),
            move |root: &mut Root, r, window, cx| match r {
                Ok(saved) => {
                    // Made: the tab is done now, whatever the look for it below finds.
                    root.quick_saves.finish_direct(pane, true);
                    root.toast(
                        ToastLevel::Success,
                        format!(
                            "Saved \"{}\".",
                            crate::ui::display::display_text(&saved.title, 60)
                        ),
                        cx,
                    );
                    root.on_bookmarks_changed(window, cx);
                    cx.defer(crate::window_hub::broadcast_bookmarks_changed);
                    root.quick_look_for_saved(vec![(pane, text, now)], true, window, cx);
                }
                Err(e) => {
                    root.quick_saves.finish_direct(pane, false);
                    root.toast(ToastLevel::Error, app::describe_store_error(&e), cx);
                    cx.notify();
                }
            },
        );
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
        self.quick_look_for_saved(waiting, false, window, cx);
    }

    /// Look for the bookmarks the tabs in `waiting` (pane, address, time the button was pressed)
    /// asked for, and let each tab that finds its bookmark adopt it. `keep_password`: the bookmark
    /// was made by the bar's Save, so the password typed for the login is saved with it at once
    /// instead of being offered again.
    fn quick_look_for_saved(
        &mut self,
        waiting: Vec<(PaneId, String, i64)>,
        keep_password: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
            move |root: &mut Root, found, window, cx| {
                let mut adopted = Vec::new();
                let mut pin_copies: Vec<(String, String)> = Vec::new();
                for (pane, found_bm) in found {
                    root.quick_saves.resolved(pane, found_bm.is_some());
                    if let Some((b, fp)) = found_bm
                        && let Some(ps) = root.ws.pane_mut(pane)
                    {
                        let old_host = ps.view.host_key(cx);
                        // A tab that "Edit and retry" sent elsewhere is not the saved address:
                        // it takes nothing from the bookmark (the view refuses it too).
                        let edited = ps.is_edited(cx);
                        if !ps.opened_from.adopt(b.id.clone(), edited) {
                            continue;
                        }
                        let layers = Layers::of(&b);
                        let dest = nekoterm_store::Destination::of_session(&b.session);
                        ps.quick_text = None;
                        ps.layers = layers.clone();
                        ps.fingerprint = Some(fp.clone());
                        adopted.push(pane);
                        if let Pane::Ssh(v) = &ps.view {
                            let v = v.clone();
                            v.update(cx, |v, cx| v.adopt_bookmark(b.id.clone(), dest.clone(), cx));
                            if keep_password {
                                v.update(cx, |v, cx| v.accept_offer(cx));
                            }
                        }
                        // The pinned folders of the quick-connect address go with the tab: the
                        // bookmark has its own pin namespace (copied, not moved: another tab may
                        // still use the old address).
                        if let Some(old) = &old_host
                            && let Some(from) = crate::files::pins::pin_host_key_for(old)
                            && let Some(to) = crate::files::pins::pin_host_key_for(
                                &files_toggle::HostKey::Bookmark(b.id.clone()),
                            )
                        {
                            pin_copies.push((from, to));
                        }
                        // If a docked Files browser was open for the quick-connect host and no
                        // other tab pane still uses that quick-connect host key, adopt the dock
                        // into the new bookmark too so it stays matched and is not orphaned.
                        if let Some(old_host) = old_host {
                            let new_host = files_toggle::HostKey::Bookmark(b.id.clone());
                            let other_uses_old = root
                                .ws
                                .panes()
                                .any(|(_, p)| p.view.host_key(cx).as_ref() == Some(&old_host));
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
                                    // The dock browses the tab's own (unedited) session.
                                    let _ = d.state.opened_from.adopt(b.id.clone(), false);
                                    d.state.layers = layers;
                                    d.state.fingerprint = Some(fp);
                                    let dock_id = d.id;
                                    let dock_view = d.state.view.as_ssh().cloned();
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
                if !pin_copies.is_empty()
                    && let Some(svc) = app::services(cx)
                {
                    // The store tells every Files view to reload its pins when this lands.
                    app::bg_in(
                        window,
                        cx,
                        move || {
                            pin_copies
                                .iter()
                                .filter(|(from, to)| {
                                    svc.store().copy_pinned_paths(from, to).is_err()
                                })
                                .count()
                        },
                        |root: &mut Root, failed, _, cx| {
                            if failed > 0 {
                                root.toast(
                                    ToastLevel::Warning,
                                    "The pinned folders could not be copied to the new bookmark."
                                        .into(),
                                    cx,
                                );
                            }
                        },
                    );
                }
                cx.notify();
            },
        );
    }

    /// The "Save as bookmark" offer for `pane`, if one is up. Only while the pane is still at
    /// the address it was opened from (`live_quick_text`): after "Edit and retry" the text names
    /// a place the tab no longer is.
    fn quick_offer(&self, pane: PaneId, cx: &gpui::App) -> Option<&str> {
        self.ws.pane(pane)?.live_quick_text(cx)?;
        self.quick_saves.offer(pane)
    }

    /// The small bar under the tab strip for the active pane's quick connect: save what was typed
    /// as a bookmark, or not now. It never takes the keyboard.
    fn quick_save_bar(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let pane = self.ws.active_pane_id()?;
        let text = self.quick_offer(pane, cx)?.to_string();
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
                .text_size(srem(T_SMALL))
                .child(div().flex_1().min_w_0().truncate().child(label))
                .child(crate::ui::widgets::button(
                    "quick-save-yes",
                    "Save",
                    crate::ui::widgets::ButtonKind::Primary,
                    true,
                    &p,
                    cx.listener(move |this, _e, window, cx| this.quick_save_now(pane, window, cx)),
                ))
                .child(crate::ui::widgets::button(
                    "quick-save-edit",
                    "Edit first...",
                    crate::ui::widgets::ButtonKind::Secondary,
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

    /// The active pane when it has ended or failed (a login that failed, a closed session, a
    /// dropped stream or remote desktop), with the bookmark it was opened from. The one place that
    /// says which tab `Dest::ActiveIfDead` replaces; the sidebar's "Connect" label reads it too.
    pub(super) fn active_ended_pane(&self, cx: &gpui::App) -> Option<(PaneId, Option<String>)> {
        let (id, ps) = self.ws.active_pane()?;
        ps.view
            .is_ended(cx)
            .then(|| (id, ps.live_bookmark_id(cx).map(str::to_string)))
    }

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
        let Some(work) = self.prepare_work(&bookmark_id, &dest, expect.clone(), cx) else {
            return;
        };
        app::bg_in(window, cx, work, move |root: &mut Root, r, window, cx| {
            root.on_prepared(bookmark_id, dest, expect, auto, r, window, cx);
            root.sync_focus(window, cx);
        });
    }

    /// The BLOCKING half of a connect. `None`: there is no store, which was said, and what was
    /// reserved for this connect was let go.
    fn prepare_work(
        &mut self,
        bookmark_id: &str,
        dest: &Dest,
        want: Option<String>,
        cx: &mut Context<Self>,
    ) -> Option<impl FnOnce() -> Prepared + Send + use<>> {
        let Some(svc) = app::services(cx) else {
            self.pending_ledger_resumes.clear_bookmark(bookmark_id);
            match *dest {
                Dest::Files(Placement::Dock) => {
                    let key = files_toggle::HostKey::Bookmark(bookmark_id.to_string());
                    self.cancel_dock_opening(&key, cx);
                }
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
            return None;
        };
        let id = bookmark_id.to_string();
        let settings = app::settings(cx);
        // ssh_config is read on the worker (cached by file stamps), once, and the plan carries what it said.
        Some(move || {
            flow::prepare(
                &svc,
                &id,
                &PlanDefaults::from_ssh_config_with_settings(&settings),
                want.as_deref(),
            )
        })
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
        if let Dest::Replace(old) | Dest::ReplaceInPlace(old) = &dest
            && stale_replace(&dest, self.has_notice_pane(*old))
        {
            match r {
                Prepared::Stream(plan) => plan.release_password(),
                Prepared::RemoteDesktop(plan) => plan.release_password(),
                _ => {}
            }
            return;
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
                    cancel_label: None,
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
                        ps.view.notify_reconnect_question_open(cx);
                    }
                }
                self.open_dialog(DialogKind::Confirm(spec), window, cx);
                return;
            }
        }
        // A password from another password manager goes only where the user allowed it.
        if !r.approval().is_empty() {
            let shown = r.approval().to_vec();
            let title = r
                .trust()
                .map(|t| crate::ui::display::title_text(&t.title, "this bookmark"))
                .unwrap_or_else(|| "this bookmark".to_string());
            match r {
                Prepared::Stream(plan) => plan.release_password(),
                Prepared::RemoteDesktop(plan) => plan.release_password(),
                _ => {}
            }
            self.ask_external(bookmark_id, dest, expect, auto, shown, title, window, cx);
            return;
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
                left_behind,
                degraded_secrets,
                external,
                ..
            } => {
                let mut notices = notes;
                notices.extend(crate::connect::flow::claim_left_behind(
                    &bookmark.id,
                    left_behind,
                ));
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
                    .and_then(|ps| ps.view.as_ssh().cloned());
                let target_plain = target_pane
                    .as_ref()
                    .is_some_and(|v| v.read(cx).wants_plain_reconnect());
                let target_independent = target_pane
                    .as_ref()
                    .is_some_and(|v| v.read(cx).is_independent());
                let existing_independent = match &dest {
                    Dest::Pane { id, .. } => self.pane_any(*id).is_some_and(
                        |p| matches!(&p.view, Pane::Ssh(v) if v.read(cx).is_independent()),
                    ),
                    _ => false,
                };
                let existing_plain = match &dest {
                    Dest::Pane { id, .. } => self.pane_any(*id).is_some_and(
                        |p| matches!(&p.view, Pane::Ssh(v) if v.read(cx).wants_plain_reconnect()),
                    ),
                    _ => false,
                };
                let plain = matches!(dest, Dest::NewTabPlain) || target_plain || existing_plain;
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
                    keyed_address: None,
                    degraded_secrets,
                    external: external.refs.clone(),
                    ext_unattended: auto,
                    force_new_connection,
                    reuse_lease: None,
                    retargets: Default::default(),
                    resilient: (!is_files && !plain).then_some(plan.resilient).flatten(),
                    plain,
                };
                if start.files
                    && !start.force_new_connection
                    && !start.degraded_secrets
                    && self.settings.ssh_connection_sharing
                    && !app::is_temporary(cx)
                {
                    let auth_mat = start.external.tag_material(
                        saved.auth_material_for_bookmark(Some(&bookmark.id)),
                        Some(&bookmark.id),
                    );
                    let candidate = target_pane
                        .into_iter()
                        .chain(
                            self.ws
                                .active_pane()
                                .into_iter()
                                .filter_map(|(_, ps)| ps.view.as_ssh().cloned()),
                        )
                        .chain(self.ws.panes().filter_map(|(_, ps)| {
                            ps.view
                                .as_ssh()
                                .filter(|v| v.read(cx).bookmark_id() == Some(bookmark.id.as_str()))
                                .cloned()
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
                        .and_then(|p| p.view.as_ssh().map(|v| (id, v.clone())))
                        .or_else(|| self.dock_view(id).map(|v| (id, v))),
                    Dest::ActiveIfDead => match self.active_ended_pane(cx) {
                        Some((id, live)) if live.as_deref() == Some(bookmark.id.as_str()) => self
                            .ws
                            .pane(id)
                            .and_then(|p| p.view.as_ssh().map(|v| (id, v.clone()))),
                        _ => None,
                    },
                    Dest::NewTab
                    | Dest::NewTabBehind
                    | Dest::NewTabFresh
                    | Dest::NewTabPlain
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
                        if let Some(p) = self.ws.pane_mut(pane) {
                            p.log.kind = match start.resilient.as_ref().map(|p| p.kind) {
                                Some(crate::resilient::Kind::Mosh) => "mosh",
                                Some(crate::resilient::Kind::Et) => "et",
                                None => "ssh",
                            };
                        }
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
            Prepared::Stream(mut plan) => {
                plan.external.unattended = auto;
                let existing = match dest {
                    Dest::Pane { id, .. } => self
                        .ws
                        .pane(id)
                        .and_then(|p| p.view.as_stream().map(|v| (id, v.clone()))),
                    Dest::ActiveIfDead => match self.active_ended_pane(cx) {
                        Some((id, live))
                            if plan.bookmark_id.is_some()
                                && live.as_deref() == plan.bookmark_id.as_deref() =>
                        {
                            self.ws
                                .pane(id)
                                .and_then(|p| p.view.as_stream().map(|v| (id, v.clone())))
                        }
                        _ => None,
                    },
                    Dest::NewTab
                    | Dest::NewTabBehind
                    | Dest::NewTabFresh
                    | Dest::NewTabPlain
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
            Prepared::RemoteDesktop(mut plan) => {
                plan.external.unattended = auto;
                let existing = match dest {
                    Dest::Pane { id, .. } => self
                        .ws
                        .pane(id)
                        .and_then(|p| p.view.as_remote_desktop().map(|v| (id, v.clone()))),
                    Dest::ActiveIfDead => match self.active_ended_pane(cx) {
                        Some((id, live))
                            if plan.bookmark_id.is_some()
                                && live.as_deref() == plan.bookmark_id.as_deref() =>
                        {
                            self.ws
                                .pane(id)
                                .and_then(|p| p.view.as_remote_desktop().map(|v| (id, v.clone())))
                        }
                        _ => None,
                    },
                    Dest::NewTab
                    | Dest::NewTabBehind
                    | Dest::NewTabFresh
                    | Dest::NewTabPlain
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
                    && let Some(pane) = self.new_local_at_with_kind(
                        Some((l.clone(), bookmark.title.clone())),
                        crate::host_discovery_ui::bookmark_shell_kind(&bookmark),
                        Some(bookmark.id.clone()),
                        Layers::of(&bookmark),
                        bookmark.log.clone(),
                        None,
                        None,
                        LocalOrigin::DefaultShell,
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
                        let title =
                            crate::ui::display::title_text(&bookmark_title, "this bookmark");
                        self.toast(
                            ToastLevel::Warning,
                            format!(
                                "\"{title}\" was not reconnected: the password vault is locked."
                            ),
                            cx,
                        );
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
                self.sync_reconnect_all_now(cx);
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
        if !crate::ui::palette::is_modifier_key(&ks.key) {
            self.set_focus_visible(true, cx);
        }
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
                    .rounded(px(R_CARD))
                    .text_color(hsla(p.text))
                    .text_size(srem(T_BODY))
                    .child(div().text_size(srem(T_HEADING)).text_color(hsla(p.danger)).child(title))
                    .child(div().child(f.message.clone()))
                    .child(div().text_color(hsla(p.text_dim)).child(format!("Data file: {}", f.path.display())))
                    .child(div().text_color(hsla(p.text_dim)).child("Nothing was changed or overwritten. Fix the problem (or install the newer version) and retry, or continue with a temporary, empty data folder whose changes are not saved."))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(crate::ui::widgets::button("retry", "Retry", crate::ui::widgets::ButtonKind::Primary, true, &p, cx.listener(|_this, _e, _window, cx| {
                                cx.defer(crate::window_hub::start_store_open);
                            })))
                            .child(crate::ui::widgets::button("temp", "Use a temporary, empty data folder", crate::ui::widgets::ButtonKind::Secondary, true, &p, cx.listener(|_this, _e, _window, cx| {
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
fn ctrl_alt_is_text(key: &str, key_char: Option<&str>, ctrl: bool, alt: bool, shift: bool) -> bool {
    // The one rule is `keys::altgr_text` (the terminal's encoder uses it too); here it applies on
    // every platform, as before, because this only decides whether a shortcut is looked up.
    let mods = crate::keys::Mods {
        ctrl,
        alt,
        shift,
        super_key: false,
    };
    crate::keys::altgr_text(key, key_char, mods, true).is_some()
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
            matches!(
                self.active_menu,
                Some(ActiveMenu {
                    kind: MenuKind::Term,
                    ..
                })
            ),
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
        let zoom_label = if is_zoomed {
            "Unzoom pane"
        } else {
            "Zoom pane"
        };
        let zoom_tip = crate::discover::action_tip(&self.keymap, zoom_label, &Action::ToggleZoom);
        let close_tip = crate::discover::action_tip(&self.keymap, "Close pane", &Action::ClosePane);
        let float_tip = crate::discover::action_tip(
            &self.keymap,
            crate::term_menu::FLOAT_PANE_LABEL,
            &Action::ToggleFloatPane,
        );
        let mut headed: Vec<PaneId> = Vec::new();
        for (id, r) in panes {
            let Some(ps) = self.ws.pane(id) else { continue };
            let chip = if several {
                crate::ui::mark_bar::chip(&self.pane_marking_shown(id, cx).0, &p)
            } else {
                None
            };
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
            if let Some(overlay) = self.render_tmux_gateway_overlay(id, header, &p, cx) {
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
                let flags = self.pane_header_flags(id, ps, cx);
                let (t_zoom, t_close) = (this.clone(), this.clone());
                // The active dot and the mark chip have a slot of their own that never shrinks, so a
                // narrow header cannot take them away (the chip can carry a Prod Shield badge).
                let mut lead = div()
                    .flex_none()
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
                            .rounded_full()
                            .bg(hsla(dot_color)),
                    );
                if let Some(chip) = chip {
                    lead = lead.child(chip.flex_none());
                }
                // `overflow_hidden`: in a narrow header the badges and the title are cut at this
                // part's edge instead of being drawn over the buttons beside it.
                let title_part = div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .h_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .capture_any_mouse_down(
                        cx.listener(move |this, _e, window, cx| this.pane_clicked(id, window, cx)),
                    )
                    .children(pane_header_badges(
                        id,
                        PaneHeaderKind::Tiled,
                        flags,
                        p,
                        &this,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(srem(T_CAPTION))
                            .text_color(hsla(title_color))
                            .child(pane_title),
                    );
                let hdr = div()
                    .id(("pane-header", id.raw()))
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(header))
                    .overflow_hidden()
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
                                    _esc: escape_cancels_drag(None, cx),
                                })
                            }
                        },
                    )
                    .child(lead)
                    .child(title_part)
                    .when(flags.supports_obs, |d| {
                        let (obs_btn, menu_btn) = pane_header_observe_and_menu_btns(
                            id,
                            PaneHeaderKind::Tiled,
                            flags.observe,
                            p,
                            &this,
                        );
                        d.child(obs_btn).child(menu_btn)
                    })
                    .child(pane_header_float_btn(
                        id,
                        PaneHeaderKind::Tiled,
                        float_tip.clone(),
                        p,
                        &this,
                    ))
                    .child(
                        div()
                            .id(("pane-zoom", id.raw()))
                            .flex_none()
                            .debug_selector(move || format!("pane-zoom-{}", id.raw()))
                            .w(px(18.0))
                            .h(px(16.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(R_CONTROL))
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
                            .flex_none()
                            .debug_selector(move || format!("pane-close-{}", id.raw()))
                            .w(px(18.0))
                            .h(px(16.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(R_CONTROL))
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
                        .rounded(px(R_CONTROL))
                        .bg(hsla(p.warn))
                        .text_size(srem(T_CAPTION))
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
                        .rounded(px(R_CONTROL))
                        .bg(hsla(p.panel))
                        .border_1()
                        .border_color(hsla(bc))
                        .text_size(srem(T_CAPTION))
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
                        .rounded(px(R_CONTROL))
                        .bg(hsla(p.panel))
                        .border_1()
                        .border_color(hsla(p.accent))
                        .text_size(srem(T_CAPTION))
                        .text_color(hsla(p.text))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hsla(p.hover)))
                        .tooltip(crate::ui::tooltip::chrome_tooltip(zoom_tip.clone(), p))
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
                SplitLook::Hairline,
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
            let chip = crate::ui::mark_bar::chip(&self.pane_marking_shown(id, cx).0, &p);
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
            let f_flags = self.pane_header_flags(id, ps, cx);
            let (t_move, t_esc, t_snap, t_zoom, t_close) = (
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
                            _esc: escape_cancels_drag(Some(cancel_this), cx),
                        })
                    },
                )
                .child(
                    div()
                        .id(("float-grip", id.raw()))
                        .px(px(3.0))
                        .rounded(px(R_CONTROL))
                        .text_size(srem(T_CAPTION))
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
                                        _esc: escape_cancels_drag(None, cx),
                                    })
                                }
                            },
                        )
                        .child("\u{22EE}\u{22EE}"),
                );
            if let Some(chip) = chip {
                hdr = hdr.child(chip);
            }
            let dock_tip = crate::discover::action_tip(
                &self.keymap,
                crate::term_menu::DOCK_PANE_LABEL,
                &Action::ToggleFloatPane,
            );
            hdr = hdr
                .children(pane_header_badges(
                    id,
                    PaneHeaderKind::Float,
                    f_flags,
                    p,
                    &this,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(srem(T_CAPTION))
                        .text_color(hsla(if id == active { p.text } else { p.text_dim }))
                        .truncate()
                        .child(drag_title),
                )
                .when(f_flags.supports_obs, |d| {
                    let (obs_btn, menu_btn) = pane_header_observe_and_menu_btns(
                        id,
                        PaneHeaderKind::Float,
                        f_flags.observe,
                        p,
                        &this,
                    );
                    d.child(obs_btn).child(menu_btn)
                })
                .child(
                    pane_header_btn_base("float-snap-btn", id, p.text_dim, p)
                        .on_click(move |ev, window, cx| {
                            t_snap
                                .update(cx, |r, cx| r.open_snap_menu(id, ev.position(), window, cx))
                        })
                        .child("Snap"),
                )
                .child(pane_header_float_btn(
                    id,
                    PaneHeaderKind::Float,
                    dock_tip,
                    p,
                    &this,
                ));
            if total_panes >= 2 {
                hdr = hdr.child(
                    pane_header_btn_base("float-zoom-btn", id, p.text_dim, p)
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
                pane_header_btn_base("float-close-btn", id, p.text_dim, p)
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
                .rounded(px(R_CONTROL))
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
                        .rounded(px(R_CONTROL))
                        .bg(hsla(p.warn))
                        .text_size(srem(T_CAPTION))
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
                        .rounded(px(R_CONTROL))
                        .bg(hsla(p.panel))
                        .border_1()
                        .border_color(hsla(bc))
                        .text_size(srem(T_CAPTION))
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
                                _esc: escape_cancels_drag(Some(cancel_this), cx),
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
                    .text_size(srem(T_BODY))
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
        let (partner, dragged) = if cx.has_active_drag() {
            (
                self.drag_partner(tab_id, boxed),
                self.active_tab_drag.as_ref().map(|d| d.title.clone()),
            )
        } else {
            (None, None)
        };
        crate::ui::tab_drag::attach_dock_area(
            area, tab_id, dock_rects, partner, dragged, &hooks, &p,
        )
        .into_any_element()
    }
}

impl Root {
    /// What the broadcast bar and the toolbar chip both say: the scope and the one summary of who
    /// receives typing. None when broadcast is off or this window has no participating panes.
    fn broadcast_summary(&self, cx: &gpui::App) -> Option<(broadcast::Scope, broadcast::Summary)> {
        let bc_state = self.effective_broadcast(cx);
        let scope = bc_state.scope()?;
        let local_all = self.all_panes();
        if !bc_state.participates(&local_all) {
            return None;
        }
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
        Some((scope, sum))
    }

    /// The strip that says typing goes to several panes, with the way to stop it. None when
    /// broadcast is off or when this window has no participating panes in an `All` broadcast.
    fn broadcast_bar(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (scope, sum) = self.broadcast_summary(cx)?;
        let bc_state = self.effective_broadcast(cx);
        let p = self.palette;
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
            .text_size(srem(T_SMALL));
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
            .rounded(px(R_CONTROL))
            .border_1()
            .border_color(hsla(
                if self.bottom_drawer == Some(BottomDrawer::FleetDiff) {
                    p.accent
                } else {
                    p.border
                },
            ))
            .bg(hsla(fleet_bg))
            .text_color(hsla(fleet_fg))
            .text_size(srem(T_CAPTION))
            .cursor_pointer()
            .on_click(cx.listener(|this, _e, window, cx| {
                this.toggle_fleet_diff_panel(window, cx);
            }))
            .child(fleet_label);
        // Live Fleet Diff pill sits strictly to the LEFT of `Stop` so `Stop` stays at the far right.
        let mut text = div()
            .id("broadcast-bar-text")
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .child(broadcast::bar_text(scope, &sum));
        // Where the receivers are and who left: behind the line, not in it.
        if let Some(d) = broadcast::bar_details(scope, &sum) {
            text = text.tooltip(crate::ui::tooltip::chrome_tooltip(d, p));
        }
        Some(
            bar.child(text)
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
    fn reveal_active_tab(&mut self, rows: &crate::ui::tmux_rows::Rows, cx: &mut Context<Self>) {
        let Some(active) = self.ws.tabs.get(self.ws.active).map(|t| t.id) else {
            return;
        };
        // The strip shows the main row only: a session's windows are not in it.
        let main_active = rows.active_main.unwrap_or(0);
        let seen = (active, main_active, rows.main.len());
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
        let Some(item) = h.bounds_for_item(main_active).filter(|_| fresh) else {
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
        // The second row's own strip: its children are the items only (the "+" is outside it).
        if let Some(row) = &rows.second {
            let (h2, n2) = (&self.tmux_row_scroll, row.items.len());
            let fresh =
                n2 > 0 && h2.bounds_for_item(n2 - 1).is_some() && h2.bounds_for_item(n2).is_none();
            let Some(item) = h2.bounds_for_item(row.active).filter(|_| fresh) else {
                cx.notify();
                return;
            };
            let view = h2.bounds();
            let cur = h2.offset();
            let x = crate::ui::tabs::reveal_offset(
                f32::from(view.left()),
                f32::from(view.right()),
                f32::from(item.left()),
                f32::from(item.right()),
                f32::from(cur.x),
                f32::from(h2.max_offset().width),
            );
            if (x - f32::from(cur.x)).abs() > 0.5 {
                h2.set_offset(gpui::point(px(x), cur.y));
            }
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
        if !(self.effective_broadcast(cx).is_on()
            || self.bottom_drawer == Some(BottomDrawer::FleetDiff))
        {
            return false;
        }
        crate::window_hub::fleet_is_outlier(pane, cx)
    }

    fn pane_header_flags(&self, pane: PaneId, ps: &PaneState, cx: &gpui::App) -> PaneHeaderFlags {
        let supports_obs = ps.view.supports_observe();
        PaneHeaderFlags {
            supports_obs,
            observe: supports_obs && ps.view.is_observe(cx),
            opt_out: supports_obs && ps.broadcast_opt_out,
            outlier: self.pane_is_fleet_outlier(pane, cx),
            casting: ps.view.is_casting(cx),
        }
    }

    /// The height of the strip above `pane` that holds its header (drag handle, mark chip, actions):
    /// floating panes always have one (unless zoomed), casting/Observe/opt-out/outlier panes always
    /// have one (even on single-pane or zoomed tabs), multi-pane tabs reserve one for every pane,
    /// and a plain single tiled pane or zoomed pane reserves none.
    fn pane_header(&self, pane: PaneId, cx: &gpui::App) -> f32 {
        let Some(tab) = self.ws.tab_index_of(pane).and_then(|i| self.ws.tabs.get(i)) else {
            return 0.0;
        };
        if tab.is_floating(pane) && tab.zoomed != Some(pane) {
            return crate::ui::floating::FLOATING_HEADER_HEIGHT;
        }
        let Some(ps) = self.ws.pane(pane) else {
            return 0.0;
        };
        let flags = self.pane_header_flags(pane, ps, cx);
        tiled_pane_header_height(
            tab.pane_count(),
            tab.zoomed == Some(pane),
            flags.casting,
            flags.observe,
            flags.opt_out,
            flags.outlier,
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
                has_hover,
                self.main_row_tab_ids().len(),
            )
        {
            cx.defer(move |cx| {
                crate::window_hub::tear_off_tab_to_new_window(this_win, drag.tab_id, cx);
            });
        }
        cx.notify();
    }

    pub(super) fn tab_specs(&self, cx: &gpui::App) -> Vec<TabSpec> {
        let live = crate::share_chip::live_windows(cx);
        self.ws
            .tabs
            .iter()
            .enumerate()
            // A prompt in a tab that is not shown cannot take the keyboard: the tab gets a marker.
            .map(|(i, t)| {
                let marking = self.pane_marking_shown(t.active, cx);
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
                                let n = v.read(cx).sharing_tab_count_in(&live, cx);
                                (n > 1).then_some(n)
                            }
                            _ => None,
                        });
                        let text = match shared {
                            Some(n) => format!(
                                "{base}\n{}",
                                crate::share_chip::tab_tooltip_line(n).unwrap_or_default()
                            ),
                            None => base,
                        };
                        match self.shield_limit(t.active, cx) {
                            Some(limit) => {
                                // The server wording is for SSH panes only on purpose: a local
                                // shell has no server to set up, and telnet or serial panes have
                                // no shell snippet to source.
                                let remote = matches!(
                                    self.ws.pane(t.active).map(|p| &p.view),
                                    Some(Pane::Ssh(_))
                                );
                                format!("{text}\n{}", limit.tip_for(remote))
                            }
                            None => text,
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
                    zoom: if t.zoom_indicator().is_some() {
                        if i == self.ws.active {
                            crate::ui::tabs::ZoomBadge::Interactive
                        } else {
                            crate::ui::tabs::ZoomBadge::Passive
                        }
                    } else {
                        crate::ui::tabs::ZoomBadge::None
                    },
                    tmux: self.is_tmux_tab(t.id),
                    session: None,
                    slot: i,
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
                    pinned: t.pinned,
                    group: t.group_id.and_then(|gid| {
                        let g = self.ws.tab_group(gid)?;
                        let count = self
                            .ws
                            .tabs
                            .iter()
                            .filter(|other| other.group_id == Some(gid))
                            .count();
                        Some(crate::ui::tabs::TabGroupBadge {
                            id: g.id,
                            name: g.name.clone(),
                            color: panes::tab_group_color(g.color_index),
                            collapsed: g.collapsed,
                            count,
                        })
                    }),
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

    /// Open Search All Tabs dialog scoped to open terminal panes of this window (in-memory only).
    pub(super) fn open_search_all_tabs(
        &mut self,
        initial_query: String,
        initial_opts: nekoterm_term_core::find::FindOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak_collect = cx.weak_entity();
        let weak_jump = cx.weak_entity();
        let spec = crate::search_all::SearchAllSpec {
            initial_query,
            initial_opts,
            collect_targets: std::rc::Rc::new(move |cx| {
                let Some(root) = weak_collect.upgrade() else {
                    return Vec::new();
                };
                let r = root.read(cx);
                let mut out = Vec::new();
                for tab in &r.ws.tabs {
                    let tab_priv = r.tab_is_private(tab);
                    for pane_id in tab.all_panes() {
                        let Some(ps) = r.ws.pane(pane_id) else {
                            continue;
                        };
                        let Some(tv) = ps.view.terminal(cx) else {
                            continue;
                        };
                        let Some(term) = tv.read(cx).terminal() else {
                            continue;
                        };
                        out.push(crate::search_all::SearchPaneTarget {
                            pane_id,
                            tab_title: tab.title.clone(),
                            pane_title: ps.title.clone(),
                            is_private: ps.private || tab_priv,
                            term: term.term.clone(),
                        });
                    }
                }
                out
            }),
            on_jump: std::rc::Rc::new(move |jump, window, cx| {
                let Some(root) = weak_jump.upgrade() else {
                    return;
                };
                root.update(cx, |r, cx| {
                    if !r.focus_pane(jump.pane_id, window, cx) {
                        return;
                    }
                    if let Some(tv) = r.ws.pane(jump.pane_id).and_then(|ps| ps.view.terminal(cx)) {
                        tv.update(cx, |v, cx| {
                            v.jump_to_find_row(&jump.query, jump.opts, jump.stable_row, window, cx);
                        });
                    }
                });
            }),
        };
        self.open_dialog(DialogKind::SearchAllTabs(spec), window, cx);
    }

    /// Swap the active pane with the next (`forward == true`) or previous pane in layout order.
    pub(super) fn swap_active_pane(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.ws.tabs.get(self.ws.active) else {
            return;
        };
        let panes = tab.all_panes();
        if panes.len() < 2 {
            return;
        }
        let from = tab.active;
        let Some(pos) = panes.iter().position(|&p| p == from) else {
            return;
        };
        let target_idx = if forward {
            (pos + 1) % panes.len()
        } else {
            (pos + panes.len() - 1) % panes.len()
        };
        let target = panes[target_idx];
        if from == target || self.tmux_refuses_move(&[from, target], &[]) {
            return;
        }
        self.ws.tabs[self.ws.active].zoomed = None;
        if self.ws.swap_panes(from, target) {
            self.finish_pane_move(window, cx);
        }
    }

    /// Rotate the immediate parent split of the active pane in the active tab.
    pub(super) fn rotate_active_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rotate_tab_split(self.ws.active, window, cx);
    }

    pub(super) fn rotate_tab_split(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.ws.tabs.get(tab_idx) else {
            return;
        };
        let pane = tab.active;
        let tab_id = tab.id;
        if tab.tiled_count() < 2
            || tab.is_floating(pane)
            || self.tmux_refuses_move(&[pane], &[tab_id])
        {
            return;
        }
        self.ws.tabs[tab_idx].zoomed = None;
        if self.ws.rotate_split(tab_idx, pane) {
            self.finish_pane_move(window, cx);
        }
    }

    /// Equalize every split ratio in the active tab.
    pub(super) fn equalize_active_splits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.equalize_tab_splits(self.ws.active, window, cx);
    }

    pub(super) fn equalize_tab_splits(
        &mut self,
        tab_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.ws.tabs.get(tab_idx) else {
            return;
        };
        let tab_id = tab.id;
        if tab.tiled_count() < 2 || self.tmux_refuses_move(&[], &[tab_id]) {
            return;
        }
        let was_zoomed = self.ws.tabs[tab_idx].zoomed.take().is_some();
        let changed = self.ws.equalize_splits(tab_idx);
        if was_zoomed || changed {
            self.apply_sizes(window, cx);
            self.schedule_session_save(cx);
            cx.notify();
        }
    }

    /// Toggle pinned state on `tab_id` (refusing virtual tmux tabs).
    pub(super) fn toggle_pin_tab(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_tmux_tab(tab_id) {
            self.toast(
                ToastLevel::Info,
                "A tmux window can't be pinned.".into(),
                cx,
            );
            return;
        }
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return;
        };
        let next = !self.ws.tabs[idx].pinned;
        if self.ws.set_tab_pinned(tab_id, next) {
            self.schedule_session_save(cx);
            self.refresh_titles(window, cx);
        }
    }

    pub(super) fn open_tab_group_menu(
        &mut self,
        tab_id: u64,
        at: gpui::Point<gpui::Pixels>,
        parent: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return;
        };
        if self.ws.tabs[idx].pinned {
            self.toast(
                ToastLevel::Info,
                "Pinned tabs can't be added to a group.".into(),
                cx,
            );
            return;
        }
        let current = self.ws.tabs[idx].group_id;
        let items = tab_menu::tab_group_items(&self.ws.tab_groups, current);
        self.show_tab_group_popup(tab_id, items, at, parent, window, cx);
    }

    pub(super) fn prompt_new_tab_group(
        &mut self,
        tab_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.ws.tab_index_by_id(tab_id) else {
            return;
        };
        if self.ws.tabs[idx].pinned {
            self.toast(
                ToastLevel::Info,
                "Pinned tabs can't be added to a group.".into(),
                cx,
            );
            return;
        }
        let this = cx.entity();
        let spec = app::PromptSpec {
            title: "New tab group".into(),
            label: "Group name".into(),
            initial: String::new(),
            confirm_label: "Create group".into(),
            allow_empty: false,
            shown: None,
            then: std::rc::Rc::new(move |raw, _window, cx| {
                this.update(cx, |r, cx| {
                    let Some(clean) = crate::tab_label::clean_name(&raw) else {
                        return;
                    };
                    let Some(i) = r.ws.tab_index_by_id(tab_id) else {
                        return;
                    };
                    if r.ws.tabs[i].pinned {
                        r.toast(
                            ToastLevel::Info,
                            "Pinned tabs can't be added to a group.".into(),
                            cx,
                        );
                        return;
                    }
                    let color_index = r.ws.tab_groups.len() % panes::TAB_GROUP_COLOR_COUNT;
                    let gid = r.ws.create_tab_group(clean, color_index);
                    r.ws.assign_tab_group(tab_id, Some(gid));
                    r.schedule_session_save(cx);
                    cx.notify();
                });
            }),
        };
        self.open_dialog(DialogKind::Prompt(spec), window, cx);
    }

    pub(super) fn prompt_rename_tab_group(
        &mut self,
        group_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(initial) = self.ws.tab_group(group_id).map(|g| g.name.clone()) else {
            return;
        };
        let this = cx.entity();
        let spec = app::PromptSpec {
            title: "Rename tab group".into(),
            label: "Group name".into(),
            initial,
            confirm_label: "Rename".into(),
            allow_empty: false,
            shown: None,
            then: std::rc::Rc::new(move |raw, _window, cx| {
                this.update(cx, |r, cx| {
                    if let Some(clean) = crate::tab_label::clean_name(&raw)
                        && r.ws.rename_tab_group(group_id, clean)
                    {
                        r.schedule_session_save(cx);
                        cx.notify();
                    }
                });
            }),
        };
        self.open_dialog(DialogKind::Prompt(spec), window, cx);
    }

    pub(super) fn assign_tab_to_group(
        &mut self,
        tab_id: u64,
        group_id: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if self.ws.assign_tab_group(tab_id, group_id) {
            self.schedule_session_save(cx);
            cx.notify();
        }
    }

    pub(super) fn cycle_tab_group_color(&mut self, group_id: u64, cx: &mut Context<Self>) {
        let Some(next) = self
            .ws
            .tab_group(group_id)
            .map(|g| (g.color_index + 1) % panes::TAB_GROUP_COLOR_COUNT)
        else {
            return;
        };
        if self.ws.recolor_tab_group(group_id, next) {
            self.schedule_session_save(cx);
            cx.notify();
        }
    }

    pub(super) fn toggle_tab_group_collapsed(&mut self, group_id: u64, cx: &mut Context<Self>) {
        if self.ws.toggle_tab_group_collapsed(group_id).is_some() {
            self.schedule_session_save(cx);
            cx.notify();
        }
    }

    /// Toggle `ui.tab_bar_position` between `"top"` and `"left"`, persisting to settings,
    /// broadcasting to all open windows, and immediately recomputing terminal grid dimensions.
    pub(super) fn toggle_vertical_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::ui::tabs::{TAB_BAR_POSITION_KEY, TabBarPosition};
        let next = match TabBarPosition::chosen(&self.settings) {
            TabBarPosition::Top => TabBarPosition::Left,
            TabBarPosition::Left | TabBarPosition::Right => TabBarPosition::Top,
        };
        let mut updated = (*self.settings).clone();
        if next == TabBarPosition::Top {
            updated.extra.remove(TAB_BAR_POSITION_KEY);
        } else {
            updated.extra.insert(
                TAB_BAR_POSITION_KEY.to_string(),
                serde_json::json!(next.serialize()),
            );
        }
        let updated_arc = Arc::new(updated);
        self.set_settings(updated_arc.clone());
        crate::window_hub::update_settings_optimistic(updated_arc, cx);
        app::with_store(
            cx,
            move |svc| {
                svc.store()
                    .update_settings(|s| {
                        if next == TabBarPosition::Top {
                            s.extra.remove(TAB_BAR_POSITION_KEY);
                        } else {
                            s.extra.insert(
                                TAB_BAR_POSITION_KEY.to_string(),
                                serde_json::json!(next.serialize()),
                            );
                        }
                    })
                    .is_ok()
            },
            |_r, done, cx| {
                if done == Some(true) {
                    crate::window_hub::reload_all(false, None, cx);
                }
            },
        );
        self.resize_all(window, cx);
        cx.notify();
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(all(test, not(windows)))]
        self.render_count.set(self.render_count.get() + 1);
        // Another window may have shown or hidden the focus ring since this one last drew.
        self.follow_focus_visible(cx);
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
        self.check_active_menu(window, cx);
        self.check_sidebar_menu(window, cx);
        self.sync_reconnect_all(window, cx);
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
        // A pending "Open files" retries on the next frames until the panel is drawn and owns the keyboard.
        if crate::left_panel::dock_retry_due(self.focus_dock_for.is_some(), self.focus_dock_retries)
        {
            self.focus_dock_retries += 1;
            let this = cx.entity();
            window.defer(cx, move |window, cx| {
                this.update(cx, |r, cx| r.retry_dock_focus(window, cx))
            });
        }
        // A dialog, the palette or a menu that opened since the last frame drops the tooltips
        // that were showing (their element is now covered, and gpui keeps such a tooltip).
        let layers = self.layers_open(cx);
        if crate::ui::tooltip::layer_opened(self.layers_seen, layers) {
            crate::ui::tooltip::modal_opened(cx);
        }
        self.layers_seen = layers;
        // The tab rows, worked out once for this frame.
        let all_specs = self.tab_specs(cx);
        let tmux_sessions = self.tmux_sessions(&all_specs);
        let ids: Vec<u64> = self.ws.tabs.iter().map(|t| t.id).collect();
        let tmux_rows = crate::ui::tmux_rows::build_rows(&ids, self.ws.active, &tmux_sessions);
        let tmux_h = crate::ui::tmux_rows::row_height(&tmux_rows);
        if self.note_tmux_row_height(tmux_h).is_some() {
            // The second row came or went: the tiled area measured under the old height is stale
            // (it is measured again as it paints, and the panes are sized for it).
            self.measured.set(None);
        }
        let keychain_waiting = crate::window_hub::keychain_waiting(cx);
        self.toasts.update(cx, |t, _| {
            t.set_palette(p);
            t.set_top(crate::ui::toast::toast_top(
                keychain_waiting,
                self.toolbar_height() + tmux_h,
            ));
        });
        self.settle_activity();
        let (specs, main_active, tmux_second) =
            self.main_row_specs(&all_specs, &tmux_rows, &tmux_sessions);
        let this = cx.entity();
        self.reveal_active_tab(&tmux_rows, cx);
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
                    self.tab_drag_hover.is_some(),
                    self.main_row_tab_ids().len(),
                );
            self.tab_tear_off_hint.set(tear);
        }
        let (t_sel, t_close, t_new_win, t_set, t_ov, t_win_close) = (
            this.clone(),
            this.clone(),
            this.clone(),
            this.clone(),
            this.clone(),
            this.clone(),
        );
        let (t_keys, t_pal, t_split, t_app) =
            (this.clone(), this.clone(), this.clone(), this.clone());
        // Tooltips of the icon-only buttons, each with its shortcut from the live keymap.
        let tip = |label: &str, a: &Action| crate::discover::action_tip(&self.keymap, label, a);
        let set_tip = tip("Settings", &Action::Settings);
        let new_win_tip = tip("New window", &Action::NewWindow);
        let split_cell = self.split_btn_bounds.clone();
        let split_cell2 = self.split_btn_bounds.clone();
        let app_cell = self.app_btn_bounds.clone();
        let app_cell2 = self.app_btn_bounds.clone();
        let split_tip = crate::entry_menus::split_tooltip(
            self.keymap
                .label(&crate::entry_menus::SplitEntry::Right.action())
                .as_deref(),
            self.keymap
                .label(&crate::entry_menus::SplitEntry::Down.action())
                .as_deref(),
        );
        let keys_tip = tip("Keyboard shortcuts", &Action::ShowShortcuts);
        let pal_tip = tip("Command palette", &Action::CommandPalette);
        let hover = p.hover;
        let text_hover = p.text;
        let tab_pos = crate::ui::tabs::TabBarPosition::chosen(&self.settings);
        let tab_bar_mid: gpui::AnyElement = if tab_pos.is_vertical() {
            let active_title = specs
                .get(main_active)
                .map(|t| t.title.clone())
                .unwrap_or_else(|| "NekoTerm".into());
            crate::ui::titlebar::attach_drag_region(
                div()
                    .id("vtab-titlebar-drag")
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .text_size(srem(T_SMALL))
                    .text_color(hsla(p.text_dim))
                    .truncate()
                    .child(active_title),
                titlebar_layout,
            )
            .into_any_element()
        } else {
            let (t_sel_h, t_close_h, t_ov_h) = (t_sel.clone(), t_close.clone(), t_ov.clone());
            div()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .child(tab_strip(
                    "tabs",
                    &specs,
                    main_active,
                    false,
                    &p,
                    move |id, window, cx| {
                        t_sel_h.update(cx, |r, cx| {
                            // A tmux session's entry shows the window it showed last.
                            r.select_main_entry(id, window, cx);
                            // A click on a tab that is partly hidden brings it fully into view.
                            r.tab_reveal = TAB_REVEAL_FRAMES;
                        })
                    },
                    move |id, window, cx| {
                        t_close_h.update(cx, |r, cx| {
                            if let Some(i) = r.ws.tab_index_by_id(id) {
                                r.request_close_tab(i, window, cx);
                            }
                        })
                    },
                    &tab_hooks,
                    &self.tab_scroll,
                    self.tab_overflow,
                    move |next, window, cx| {
                        let t_ov = t_ov_h.clone();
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
                ))
                .into_any_element()
        };
        let tab_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .h(px(self.tab_bar_height()))
            .flex_none()
            .bg(p.chrome(p.panel))
            .children(crate::ui::titlebar::left_inset(titlebar_layout))
            .child(tab_bar_mid)
            .children(crate::ui::titlebar::drag_spacer(titlebar_layout))
            .children(self.update.read(cx).mark().map(|v| {
                crate::update::mark::mark_button("update-mark", v, p, self.update.clone())
            }))
            .child(
                div()
                    .id("split-menu")
                    .relative()
                    .px(px(8.0))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_color(hsla(p.text_dim))
                    .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_hover)))
                    .child(crate::ui::icons::icon(
                        crate::ui::icons::SPLIT_RIGHT,
                        hsla(p.text_dim),
                    ))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(split_tip, p))
                    .child({
                        let cell = split_cell.clone();
                        gpui::canvas(move |b, _w, _cx| cell.set(b), |_, _, _, _| {})
                            .absolute()
                            .size_full()
                    })
                    .on_click(move |e, window, cx| {
                        let (button, press) =
                            (split_cell2.get(), crate::ui::menu::press_position(e));
                        t_split.update(cx, |r, cx| r.open_split_menu(button, press, window, cx))
                    }),
            )
            .child(
                div()
                    .id("app-menu")
                    .relative()
                    .px(px(8.0))
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_color(hsla(p.text_dim))
                    .hover(move |s| s.bg(hsla(hover)).text_color(hsla(text_hover)))
                    .child(crate::ui::icons::icon(
                        crate::ui::icons::MENU,
                        hsla(p.text_dim),
                    ))
                    .tooltip(crate::ui::tooltip::chrome_tooltip(
                        crate::entry_menus::APP_MENU_TIP.to_string(),
                        p,
                    ))
                    .child({
                        let cell = app_cell.clone();
                        gpui::canvas(move |b, _w, _cx| cell.set(b), |_, _, _, _| {})
                            .absolute()
                            .size_full()
                    })
                    .on_click(move |e, window, cx| {
                        let (button, press) = (app_cell2.get(), crate::ui::menu::press_position(e));
                        t_app.update(cx, |r, cx| r.open_app_menu(button, press, window, cx))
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
                if tab_pos == crate::ui::tabs::TabBarPosition::Left {
                    let (t_sel_v, t_close_v) = (t_sel.clone(), t_close.clone());
                    row = row.child(crate::ui::tabs::vertical_tab_strip(
                        "vertical-tabs",
                        &specs,
                        main_active,
                        true,
                        &p,
                        move |id, window, cx| {
                            t_sel_v.update(cx, |r, cx| {
                                r.select_main_entry(id, window, cx);
                            })
                        },
                        move |id, window, cx| {
                            t_close_v.update(cx, |r, cx| {
                                if let Some(i) = r.ws.tab_index_by_id(id) {
                                    r.request_close_tab(i, window, cx);
                                }
                            })
                        },
                        &tab_hooks,
                        &self.vertical_tab_scroll,
                    ));
                }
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
                            SplitLook::SheetEdge { sheet_before: true },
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
                            SplitLook::SheetEdge {
                                sheet_before: false,
                            },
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
                    .when(tab_pos == crate::ui::tabs::TabBarPosition::Right, |d| {
                        let (t_sel_v, t_close_v) = (t_sel.clone(), t_close.clone());
                        d.child(crate::ui::tabs::vertical_tab_strip(
                            "vertical-tabs",
                            &specs,
                            main_active,
                            false,
                            &p,
                            move |id, window, cx| {
                                t_sel_v.update(cx, |r, cx| {
                                    r.select_main_entry(id, window, cx);
                                })
                            },
                            move |id, window, cx| {
                                t_close_v.update(cx, |r, cx| {
                                    if let Some(i) = r.ws.tab_index_by_id(id) {
                                        r.request_close_tab(i, window, cx);
                                    }
                                })
                            },
                            &tab_hooks,
                            &self.vertical_tab_scroll,
                        ))
                    })
                    .children(edges);
                // The bottom dock (the owner's design, step 5): under the terminal area and both
                // sides, above a toolbar attached at the bottom and the status bar, with its
                // height grip on its top edge; across the whole window width, or from a toolbar
                // attached left or right to the other edge (`left_panel::bottom_span`). Only in a
                // terminal window: a view's own window draws that view alone
                // (`view_window_content`).
                let bottom_h = self.bottom_drawn_height(window);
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
                                SplitLook::Hairline,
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
                let flight_open = self.bottom_drawer == Some(BottomDrawer::Flight);
                if flight_open {
                    self.sync_flight_target(cx);
                }
                let drawer_view: gpui::AnyView = if flight_open {
                    self.flight_panel.clone().into()
                } else {
                    self.fleet_diff_panel.clone().into()
                };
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
                            SplitLook::Hairline,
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
                                .child(drawer_view),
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
                .text_size(srem(T_SMALL))
                .child("Temporary data folder: nothing is saved. Bookmarks, settings and saved passwords are lost when NekoTerm closes.")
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
            .on_mouse_move(cx.listener(|this, _e, _w, cx| {
                // A flag left by a drag of another window, or one that ended elsewhere, goes
                // with the first move that has no drag in flight.
                if !cx.has_active_drag() {
                    this.files_drag = false;
                }
            }))
            // Whatever the release does, the flag is gone after this event (the region captures
            // below have read it by then).
            .capture_any_mouse_up(cx.listener(|_this, _e, window, cx| {
                let this = cx.entity();
                window.defer(cx, move |_w, cx| {
                    this.update(cx, |r, _| r.files_drag = false)
                });
            }))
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
                            this.tab_drag_hover.is_some(),
                            this.main_row_tab_ids().len(),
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
            // A mouse press hides the keyboard focus ring until the next key (`set_focus_visible`).
            .capture_any_mouse_down(
                cx.listener(|this, _e, _window, cx| this.set_focus_visible(false, cx)),
            )
            .capture_key_up(cx.listener(|this, ev: &gpui::KeyUpEvent, _w, _cx| {
                this.key_repeat.release(&ev.keystroke.key, Instant::now());
            }))
            .child(activity_capture)
            .child(tab_bar);
        // The second row of a tmux session, right under the main row.
        if let Some((row, color)) = &tmux_second {
            let (r_sel, r_close, r_new) = (this.clone(), this.clone(), this.clone());
            let (r_rename, r_menu) = (this.clone(), this.clone());
            let gateway_pane = row.gateway_pane;
            root = root.child(crate::ui::tmux_rows::second_row_view(
                row,
                *color,
                &p,
                move |id, window, cx| {
                    r_sel.update(cx, |r, cx| {
                        r.select_tmux_tab(id, window, cx);
                        cx.notify();
                    })
                },
                move |id, window, cx| {
                    r_close.update(cx, |r, cx| {
                        if let Some(i) = r.ws.tab_index_by_id(id) {
                            r.request_close_tab(i, window, cx);
                        }
                    })
                },
                move |id, window, cx| {
                    r_rename.update(cx, |r, cx| {
                        if let Some(i) = r.ws.tab_index_by_id(id) {
                            r.rename_tab_prompt(i, window, cx);
                        }
                    })
                },
                move |id, at, window, cx| {
                    r_menu.update(cx, |r, cx| r.open_tab_menu(id, at, window, cx))
                },
                &self.tmux_row_scroll,
                move |_window, cx| {
                    r_new.update(cx, |r, cx| {
                        r.tmux_new_window(gateway_pane, cx);
                    })
                },
            ));
        }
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
        if self.status_bar_visible() {
            workspace_area = workspace_area.child(
                AnyView::from(self.status_bar.clone()).cached(
                    gpui::StyleRefinement::default()
                        .w_full()
                        .h(px(self.status_bar_height()))
                        .flex_none(),
                ),
            );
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
        let wait_text = crate::lasting_status::KEYCHAIN_WAIT_LINE;
        if keychain_waiting {
            root = root.child(
                div()
                    .id("keychain-wait")
                    .absolute()
                    .top(px(self.tab_bar_height()
                        + tmux_h
                        + self.toolbar_height()
                        + 8.0))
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
                            .rounded(px(R_CARD))
                            .bg(hsla(p.panel))
                            .border_1()
                            .border_color(hsla(p.accent))
                            .text_size(srem(T_BODY))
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
            root = root.child(crate::ui::modal::backdrop_dismissable_with(
                "palette-backdrop",
                0.25,
                Some(px(crate::palette_view::PALETTE_TOP)),
                Some(std::rc::Rc::new(move |w, cx| {
                    close_pal.update(cx, |r, cx| r.close_palette(w, cx));
                })),
                pv.clone(),
            ));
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

/// What the Files view kept for a tab's panes, the docked browsers that go with it, and what the
/// strips held for them, when the tab moves to another window (`tab_move`;
/// `Root::take_moved_files`, `Root::adopt_moved_files`).
pub(crate) struct MovedFiles {
    places: Vec<((PaneId, files_toggle::HostKey), crate::files::Place)>,
    follow: crate::files_follow::Followed<PaneId, crate::ssh_view::ConnectionIdentity>,
    docks: Vec<left::Dock>,
    strip: crate::transfer_strip_view::MovedStrip,
    queue: MovedQueue,
}

/// Drop uploads that waited for a browser of a host whose last pane moved, and that browser's
/// opening, per host; `from`: the window they were taken from (`tab_move::queue_arrival`).
pub(crate) struct MovedQueue {
    from: gpui::WindowId,
    hosts: Vec<(
        files_toggle::HostKey,
        Option<Vec<left::PendingDropUpload>>,
        Option<Instant>,
    )>,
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

/// What Reconnect of a restored container or discovered-host placeholder opens. One decision
/// from the structured target and the placeholder's label, so the reopened tab keeps the title
/// the placeholder showed (the label is sanitised where the tab is built).
#[derive(Debug, PartialEq, Eq)]
enum RestoredOpen {
    Container(nekoterm_core::containers::AttachTarget),
    KubernetesLogs(nekoterm_core::containers::KubeLogOptions),
    Discovered {
        title: String,
        connect: nekoterm_core::host_discovery::HostConnect,
        platform: nekoterm_core::host_discovery::HostPlatform,
    },
}

fn restored_open(target: &crate::pane_origin::RestoreTarget, label: &str) -> Option<RestoredOpen> {
    if let Some(a) = target.attach_target() {
        Some(RestoredOpen::Container(a))
    } else if let Some(opts) = target.kube_logs_options() {
        Some(RestoredOpen::KubernetesLogs(opts))
    } else {
        target
            .host_connect()
            .map(|connect| RestoredOpen::Discovered {
                title: label.to_string(),
                connect,
                platform: target.platform(),
            })
    }
}

/// True when the bottom status bar is rendered for `settings` (either explicitly enabled by the
/// user or automatically shown to surface the Live MCP Bridge indicator & Kill Switch).
pub(crate) fn status_bar_visible_for(settings: &AppSettings) -> bool {
    crate::status_bar::enabled(settings)
        || crate::mcp_bridge::bridge_mode(settings) != nekoterm_ipc::mcp_bridge::BridgeMode::Off
}

/// Pure MCP visibility predicate shared by `Root::mcp_list_panes`.
fn mcp_pane_visible(tab_private: bool, hidden_from_mcp: bool, is_mcp_terminal: bool) -> bool {
    !tab_private && !hidden_from_mcp && is_mcp_terminal
}

/// Pure MCP visibility predicate shared by `Root::mcp_list_tunnels`.
fn mcp_tunnel_pane_visible(tab_private: bool, hidden_from_mcp: bool) -> bool {
    !tab_private && !hidden_from_mcp
}

/// Pure MCP SFTP target gate shared by `Root::mcp_resolve_ssh_connection_by_pane`.
///
/// Private panes always return `PaneNotFound` (never revealing existence); non-Private panes
/// without an active SSH connection return `NotConnected`.
fn mcp_sftp_target_gate<T>(
    hidden_from_mcp: bool,
    conn: Option<T>,
) -> Result<T, nekoterm_ipc::mcp_bridge::BridgeError> {
    use nekoterm_ipc::mcp_bridge::{BridgeError, BridgeErrorCode};
    if hidden_from_mcp {
        return Err(BridgeError::new(
            BridgeErrorCode::PaneNotFound,
            "Pane not found.",
        ));
    }
    conn.ok_or_else(|| {
        BridgeError::new(
            BridgeErrorCode::NotConnected,
            "No active SSH connection for this pane. Read-only mode never opens new SSH connections.",
        )
    })
}

/// Map one live SSH [`nekoterm_core::ssh::ForwardInfo`] into a sanitized MCP [`TunnelSummary`].
fn mcp_tunnel_summary(
    pane_id: u64,
    bookmark_id: Option<String>,
    host: &str,
    info: &nekoterm_core::ssh::ForwardInfo,
) -> nekoterm_ipc::mcp_bridge::TunnelSummary {
    use nekoterm_core::mcp::strip_ansi_and_sanitize;
    use nekoterm_core::ssh::{ForwardSpec, ForwardState};
    use nekoterm_core::stream::text::clean_line;
    use nekoterm_ipc::mcp_bridge::TunnelSummary;

    let clean = |s: &str, max: usize| clean_line(&strip_ansi_and_sanitize(s), max);

    let (kind, bind_host, dest_host, dest_port) = match &info.spec {
        ForwardSpec::Local {
            bind_host,
            dest_host,
            dest_port,
            ..
        } => (
            "local",
            bind_host.as_deref().unwrap_or("127.0.0.1"),
            Some(clean(dest_host, 256)),
            Some(*dest_port),
        ),
        ForwardSpec::Remote {
            bind_host,
            dest_host,
            dest_port,
            ..
        } => (
            "remote",
            bind_host.as_deref().unwrap_or("localhost"),
            Some(clean(dest_host, 256)),
            Some(*dest_port),
        ),
        ForwardSpec::Dynamic { bind_host, .. } => (
            "dynamic",
            bind_host.as_deref().unwrap_or("127.0.0.1"),
            None,
            None,
        ),
    };
    let state = match info.state {
        ForwardState::Active => "active",
        ForwardState::Failed => "failed",
        ForwardState::Stopped => "stopped",
    };
    TunnelSummary {
        pane_id,
        bookmark_id,
        host: clean(host, 256),
        kind: kind.to_string(),
        bind_host: clean(bind_host, 128),
        bind_port: info.bound_port,
        dest_host,
        dest_port,
        active_connections: info.active_connections,
        state: state.to_string(),
    }
}

/// Pure MCP read-access gate shared by `Root::mcp_read_pane_output` and
/// `Root::mcp_read_last_command`. Private or non-terminal panes always return `PaneNotFound`
/// (indistinguishable from non-existent IDs) before checking hidden-input/prompt state.
fn mcp_pane_read_gate(
    hidden_from_mcp: bool,
    is_mcp_terminal: bool,
    has_prompt: bool,
    input_hidden: bool,
) -> Result<(), nekoterm_ipc::mcp_bridge::BridgeError> {
    use nekoterm_ipc::mcp_bridge::{BridgeError, BridgeErrorCode};
    if hidden_from_mcp || !is_mcp_terminal {
        return Err(BridgeError::new(
            BridgeErrorCode::PaneNotFound,
            "Pane not found.",
        ));
    }
    if has_prompt {
        return Err(BridgeError::new(
            BridgeErrorCode::HiddenInput,
            "Pane is currently awaiting prompt input.",
        ));
    }
    if input_hidden {
        return Err(BridgeError::new(
            BridgeErrorCode::HiddenInput,
            "Pane is currently at a password or hidden-input prompt.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
#[cfg(all(test, not(windows)))]
use tests::gpui::gpui_tests;
