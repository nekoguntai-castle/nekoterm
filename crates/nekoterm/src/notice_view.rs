//! Two kinds of tab that hold no session: the "What's new" tab shown once after an update, and a
//! Reconnect tab, the placeholder for a session that was open before the update restarted
//! NekoTerm. Neither connects to anything by itself: the Reconnect tab waits for Enter or a click
//! and then asks the window to open the session the usual way (with all the usual questions:
//! host key, unlock, password).
//!
//! The text shown is untrusted (release notes come from a server, titles from remote programs):
//! it was written out and bounded before it got here (`update::restore`), and is drawn as plain
//! text, never as markup or a link.

use crate::actions::Action;
use crate::app::KeymapGlobal;
use crate::pane_origin::RestoreTarget;
use crate::ui::flex::LayoutExt;
use crate::ui::palette::{self, hsla};
use crate::ui::scroll::scroll_container;
use crate::ui::widgets::{Btn, checkbox, focus_ring};
use crate::update::restore::{TabKind, TabRecord};
use crate::whats_new::WhatsNew;
use gpui::{
    Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, ScrollHandle, StatefulInteractiveElement, Styled, Window, div, px,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WelcomeAction {
    QuickConnect,
    ImportBookmarks,
    SettingsAppearance,
    ShellIntegration,
    NewLocalTerminal,
    /// The "Reopen my tabs next time" switch, flipped to this value.
    ReopenTabs(bool),
}

/// One card of the Welcome tab: the whole card is the button.
struct WelcomeCard {
    id: &'static str,
    title: &'static str,
    desc: &'static str,
    /// The action whose shortcut the card shows (read from the live keymap), if it has one.
    chord: Option<Action>,
    primary: bool,
    action: WelcomeAction,
}

/// The Welcome cards in display order: Quick connect (the one primary card) first.
fn welcome_cards() -> [WelcomeCard; 5] {
    let c = |id, title, desc, chord, action| WelcomeCard {
        id,
        title,
        desc,
        chord,
        primary: false,
        action,
    };
    [
        WelcomeCard {
            primary: true,
            ..c(
                "welcome-quick-connect",
                "Quick connect...",
                "SSH, telnet, serial, RDP or VNC, without saving a bookmark first.",
                Some(Action::QuickConnect),
                WelcomeAction::QuickConnect,
            )
        },
        c(
            "welcome-new-local",
            "New tab",
            "Your default shell in a new tab.",
            Some(Action::NewTab),
            WelcomeAction::NewLocalTerminal,
        ),
        c(
            "welcome-import-bookmarks",
            IMPORT_BOOKMARKS_LABEL,
            "From your SSH config, a backup or another terminal client.",
            None,
            WelcomeAction::ImportBookmarks,
        ),
        c(
            "welcome-settings-appearance",
            "Appearance...",
            "Theme, font, opacity or a picture.",
            Some(Action::Settings),
            WelcomeAction::SettingsAppearance,
        ),
        c(
            "welcome-shell-integration",
            "Set up shell integration...",
            "Prompt jumps, folder titles, copy last output.",
            None,
            WelcomeAction::ShellIntegration,
        ),
    ]
}

/// The Welcome cards as `(id, title, description, key action, primary)`, for the ways-in dump
/// (`root/ui_map.rs`).
#[cfg(test)]
pub(crate) fn ui_map_welcome_cards() -> Vec<(
    &'static str,
    &'static str,
    &'static str,
    Option<Action>,
    bool,
)> {
    welcome_cards()
        .into_iter()
        .map(|c| (c.id, c.title, c.desc, c.chord, c.primary))
        .collect()
}

/// The import button's words, on the Welcome card and in the sidebar's empty state.
pub const IMPORT_BOOKMARKS_LABEL: &str = "Import bookmarks...";

/// The Welcome tab's switch; the same words as Settings, Window, "When NekoTerm starts".
pub const REOPEN_TABS_LABEL: &str = "Reopen my tabs next time";

/// The note under the Welcome check box when it cannot be used: a saved layout is chosen.
pub fn reopen_note(state: crate::layouts_ui::ReopenTabs) -> Option<&'static str> {
    match state {
        crate::layouts_ui::ReopenTabs::SavedLayout => {
            Some("Opens a saved layout. Change it in Settings.")
        }
        _ => None,
    }
}

/// One line of the Welcome tab's "Basics": what to do and the key that does it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Basic {
    pub id: &'static str,
    pub label: &'static str,
    /// The bound key; None when the action is unbound (the row then shows no key).
    pub chord: Option<String>,
    /// A second way to do it that has no key.
    pub also: Option<&'static str>,
}

impl Basic {
    /// What the row shows for the key: the key, or "not set" when the action is unbound.
    pub fn key_text(&self) -> &str {
        self.chord.as_deref().unwrap_or("not set")
    }
}

/// The Basics rows: Copy, Paste, Find and Split, with the keys read from the live `keymap` (so a
/// rebound key shows) and, for copy and paste, the terminal's own clipboard keys (`mac` picks
/// Cmd instead of Ctrl+Shift). Pure.
pub fn welcome_basics(keymap: &crate::actions::Keymap, mac: bool) -> [Basic; 4] {
    let (copy, paste) = crate::term_menu::clipboard_chords(mac);
    [
        Basic {
            id: "welcome-basic-copy",
            label: "Copy",
            chord: Some(copy.to_string()),
            also: None,
        },
        Basic {
            id: "welcome-basic-paste",
            label: "Paste",
            chord: Some(paste.to_string()),
            also: Some("or right-click"),
        },
        Basic {
            id: "welcome-basic-find",
            label: "Find",
            chord: keymap.label(&Action::FindInTerminal),
            also: None,
        },
        Basic {
            id: "welcome-basic-split",
            label: "Split",
            chord: keymap.label(&Action::SplitPane {
                direction: crate::ui::tiles::SplitDirection::Right,
            }),
            also: None,
        },
    ]
}

pub enum NoticeKind {
    WhatsNew(WhatsNew),
    /// First-run onboarding tab shown once on a brand-new profile (`welcome.rs`).
    Welcome,
    /// A session from before the update; Reconnect opens it and closes this tab.
    Reconnect(TabRecord),
    /// A remote session restored from `session-restore.json` or a startup layout; Reconnect
    /// replaces this pane in place inside its split tree (preserving split axes and ratios).
    SessionReconnect {
        record: TabRecord,
        error: Option<String>,
    },
    /// A container shell, discovered host or listed shell from a restored workspace. Reconnect
    /// rebuilds it from the structured target through the usual validators; a target that fails
    /// them (`invalid`) offers only Close.
    RestoredTarget {
        target: RestoreTarget,
        /// The tab title only; what the notice says comes from `target`.
        label: String,
        /// Why the target cannot be opened at all (failed the validators): only Close is offered.
        invalid: Option<String>,
        /// A message about the last Reconnect (the shell is gone, nothing could be placed):
        /// Reconnect stays.
        message: Option<String>,
    },
    /// A placeholder for a bookmark in a saved layout that no longer exists.
    Unavailable {
        title: String,
        message: String,
    },
}

impl NoticeKind {
    /// A placeholder for a restored target. A target that fails the validators the live paths
    /// use is marked invalid now, so it never offers Reconnect.
    pub fn restored_target(target: RestoreTarget, label: String) -> NoticeKind {
        NoticeKind::RestoredTarget {
            invalid: crate::pane_origin::check_target(&target).err(),
            target,
            label,
            message: None,
        }
    }
}

pub enum NoticeEvent {
    Reconnect,
    /// Reconnect every restored tab that is waiting (the button shows with two or more).
    ReconnectAll,
    Close,
    WelcomeAction(WelcomeAction),
}

/// The label of the one control that reconnects every waiting tab: only when two or more wait
/// (with one, Reconnect already does it).
pub fn reconnect_all_label(waiting: usize) -> Option<String> {
    (waiting >= 2).then(|| format!("Reconnect all ({waiting})"))
}

/// The label of the key bound to Close pane (which closes a notice tab, the only pane in it).
fn close_chord(keymap: &crate::actions::Keymap) -> Option<String> {
    keymap.label(&Action::ClosePane)
}

/// What the What's new tab says about closing it, with the key now bound (or the button).
fn close_tab_sentence(chord: Option<&str>) -> String {
    match chord {
        Some(k) => format!("Close this tab with {k} when you are done. It is not shown again."),
        None => "Close this tab with the \u{d7} button on its tab when you are done. It is not shown again."
            .to_string(),
    }
}

/// What a Reconnect tab says about Enter and closing it.
fn reconnect_close_hint(chord: Option<&str>) -> String {
    match chord {
        Some(k) => format!("or press Enter. {k} closes this tab."),
        None => "or press Enter. The \u{d7} button on the tab closes it.".to_string(),
    }
}

/// The Welcome tab's Tab stops: five cards, the reopen switch and Close.
const WELCOME_STOPS: usize = 7;

/// The stop Tab (`forward`) or Shift+Tab moves to from `at` (none focused: the first or the
/// last), wrapping round. Pure.
fn next_stop(at: Option<usize>, n: usize, forward: bool) -> Option<usize> {
    if n == 0 {
        return None;
    }
    Some(match (at, forward) {
        (None, true) => 0,
        (None, false) => n - 1,
        (Some(i), true) => (i + 1) % n,
        (Some(i), false) => (i + n - 1) % n,
    })
}

pub struct NoticeView {
    kind: NoticeKind,
    gate: ReconnectGate,
    /// How many placeholders in this window wait for a Reconnect (this one included); the window
    /// keeps it current. Two or more show the Reconnect all button.
    waiting: usize,
    focus: FocusHandle,
    /// The Welcome tab's stops for Tab, in order: the five cards, then Close. They are listed in
    /// `handles`, so the window counts a focused card as this tab's own (it would otherwise
    /// take the keyboard back to the tab).
    stops: Vec<FocusHandle>,
    scroll: ScrollHandle,
}

impl EventEmitter<NoticeEvent> for NoticeView {}

impl Focusable for NoticeView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

/// The tab's title.
pub fn title_of(kind: &NoticeKind) -> String {
    match kind {
        NoticeKind::WhatsNew(w) => format!("What's new in {}", w.version),
        NoticeKind::Welcome => "Welcome".to_string(),
        NoticeKind::Reconnect(r) | NoticeKind::SessionReconnect { record: r, .. } => {
            if let Some(n) = &r.name {
                n.clone()
            } else if r.title.is_empty() {
                "Reconnect".to_string()
            } else {
                r.title.clone()
            }
        }
        NoticeKind::RestoredTarget { label, .. } => {
            crate::ui::display::title_text(label, "Restored session")
        }
        NoticeKind::Unavailable { title, .. } => {
            crate::ui::display::title_text(title, "Unavailable")
        }
    }
}

/// What the Reconnect tab says about the session it stands for (no address is shown: it may be
/// long, and the title already names it).
pub fn describe(r: &TabRecord) -> &'static str {
    match &r.kind {
        TabKind::Local => "A local shell",
        TabKind::Bookmark { .. } => "A saved connection",
        TabKind::Quick { .. } => "A quick connect",
        TabKind::Target { target } => target.kind().noun(),
        TabKind::Unknown => "A saved session",
    }
}

/// The address a Reconnect tab shows, so the tab's title (which a planted file could set to
/// anything) is never the only thing saying where Reconnect goes: written out and cut to one
/// line. Only a quick connect has one; a bookmark is opened by its id, and the tab says so.
pub fn address_of(r: &TabRecord) -> Option<String> {
    match &r.kind {
        TabKind::Quick { text } => Some(nekoterm_core::update::text::title(text, ADDRESS_MAX)),
        TabKind::Local | TabKind::Bookmark { .. } | TabKind::Target { .. } | TabKind::Unknown => {
            None
        }
    }
}

/// Most characters of an address shown.
const ADDRESS_MAX: usize = 80;

/// Enter on a Reconnect tab: a plain Enter pressed once. A held key repeats, and the repeat must
/// not reconnect (or reconnect again) behind the person's back.
pub fn enter_reconnects(key: &str, ctrl: bool, alt: bool, shift: bool, held: bool) -> bool {
    key == "enter" && !ctrl && !alt && !shift && !held
}

/// Whether a Reconnect press may start a connect. The connect is asynchronous (it prepares the
/// bookmark off the UI thread), so a second press before it answers must not start another one.
#[derive(Debug, Default)]
pub struct ReconnectGate {
    busy: bool,
}

impl ReconnectGate {
    /// True when this press starts the connect; false while one is already in flight.
    pub fn begin(&mut self) -> bool {
        !std::mem::replace(&mut self.busy, true)
    }

    /// The connect answered (it opened, asked a question, or failed): the next press may retry.
    pub fn end(&mut self) {
        self.busy = false;
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }
}

pub fn sanitize_unavailable(title: &str, message: &str) -> (String, String) {
    (
        crate::ui::display::title_text(title, "Unavailable"),
        crate::ui::display::message_text(message),
    )
}

/// What a restored target placeholder says: what the pane was and that nothing was started.
pub fn restored_target_text(target: &RestoreTarget, connecting: bool) -> String {
    if connecting {
        return "Connecting...".to_string();
    }
    format!(
        "{} ({}) was open here. Nothing starts again by itself.",
        target.kind().noun(),
        crate::ui::display::message_text(&target.describe()),
    )
}

pub fn sanitize_reconnect_error(error: &str) -> String {
    crate::ui::display::message_text(error)
}

pub fn session_reconnect_status(r: &TabRecord, connecting: bool) -> String {
    if connecting {
        "Connecting...".to_string()
    } else {
        format!(
            "{} from your restored workspace. Nothing reconnects automatically on startup, and no password was kept.",
            describe(r)
        )
    }
}

impl NoticeView {
    pub fn new(kind: NoticeKind, cx: &mut Context<Self>) -> NoticeView {
        // The Welcome cards show shortcuts from the keymap: draw again when it is rebound.
        cx.observe_global::<KeymapGlobal>(|_, cx| cx.notify())
            .detach();
        // The reopen switch shows the setting: draw again when Settings (or another window)
        // changes it.
        cx.observe_global::<crate::app::SettingsGlobal>(|_, cx| cx.notify())
            .detach();
        NoticeView {
            kind,
            gate: ReconnectGate::default(),
            waiting: 0,
            focus: cx.focus_handle(),
            stops: (0..WELCOME_STOPS).map(|_| cx.focus_handle()).collect(),
            scroll: ScrollHandle::new(),
        }
    }

    pub fn title(&self) -> String {
        title_of(&self.kind)
    }

    /// Does this placeholder wait for a Reconnect (a connect is not already running)?
    pub fn waits_for_reconnect(&self) -> bool {
        !self.gate.is_busy() && (self.record().is_some() || self.reconnectable_target().is_some())
    }

    pub fn waiting(&self) -> usize {
        self.waiting
    }

    /// The Reconnect all button, when this placeholder can reconnect and others wait too.
    fn reconnect_all_btn(
        &self,
        p: &crate::ui::palette::Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        if !self.waits_for_reconnect() {
            return None;
        }
        let label = reconnect_all_label(self.waiting)?;
        Some(Btn::secondary("reconnect-all", label, p).on(
            cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| cx.emit(NoticeEvent::ReconnectAll)),
        ))
    }

    /// The window's count of waiting placeholders changed.
    pub fn set_waiting(&mut self, n: usize, cx: &mut Context<Self>) {
        if self.waiting != n {
            self.waiting = n;
            cx.notify();
        }
    }

    /// The next (or previous) Welcome stop, wrapping round; from the tab itself, the first (or
    /// last).
    fn move_focus(&mut self, window: &mut Window, cx: &mut Context<Self>, forward: bool) {
        let at = self.stops.iter().position(|h| h.is_focused(window));
        let Some(next) = next_stop(at, self.stops.len(), forward) else {
            return;
        };
        window.focus(&self.stops[next]);
        cx.notify();
    }

    /// A Reconnect press: true when it may start a connect (none is in flight).
    pub fn begin_reconnect(&mut self, cx: &mut Context<Self>) -> bool {
        let started = self.gate.begin();
        if started {
            cx.notify();
        }
        started
    }

    /// The connect answered; the next press may retry.
    pub fn end_reconnect(&mut self, cx: &mut Context<Self>) {
        if self.gate.is_busy() {
            self.gate.end();
            cx.notify();
        }
    }

    /// The record of a Reconnect pane, or None.
    pub fn record(&self) -> Option<&TabRecord> {
        match &self.kind {
            NoticeKind::Reconnect(r) | NoticeKind::SessionReconnect { record: r, .. } => Some(r),
            NoticeKind::WhatsNew(_)
            | NoticeKind::Welcome
            | NoticeKind::RestoredTarget { .. }
            | NoticeKind::Unavailable { .. } => None,
        }
    }

    /// The target a restored placeholder names, or None.
    pub fn restored_target(&self) -> Option<(&RestoreTarget, &str)> {
        match &self.kind {
            NoticeKind::RestoredTarget { target, label, .. } => Some((target, label.as_str())),
            _ => None,
        }
    }

    /// The target Reconnect may rebuild: a restored placeholder that has not failed.
    pub fn reconnectable_target(&self) -> Option<&RestoreTarget> {
        match &self.kind {
            NoticeKind::RestoredTarget {
                target,
                invalid: None,
                ..
            } => Some(target),
            _ => None,
        }
    }

    pub fn is_session_reconnect(&self) -> bool {
        matches!(self.kind, NoticeKind::SessionReconnect { .. })
    }

    pub fn set_reconnect_error(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        match &mut self.kind {
            NoticeKind::SessionReconnect { error: slot, .. }
            | NoticeKind::RestoredTarget { message: slot, .. } => {
                *slot = error;
                cx.notify();
            }
            _ => {}
        }
    }

    pub fn set_unavailable(&mut self, message: String, cx: &mut Context<Self>) {
        let title = title_of(&self.kind);
        self.gate.end();
        self.kind = NoticeKind::Unavailable { title, message };
        cx.notify();
    }

    pub fn handles(&self) -> Vec<FocusHandle> {
        let mut v = vec![self.focus.clone()];
        v.extend(self.stops.iter().cloned());
        v
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let m = ev.keystroke.modifiers;
        // Tab and Shift+Tab move between the Welcome cards and Close, and stay in this tab.
        if matches!(self.kind, NoticeKind::Welcome)
            && ev.keystroke.key == "tab"
            && !m.control
            && !m.alt
            && !m.platform
        {
            cx.stop_propagation();
            self.move_focus(window, cx, !m.shift);
            return;
        }
        if !self.gate.is_busy()
            && (matches!(
                self.kind,
                NoticeKind::Reconnect(_) | NoticeKind::SessionReconnect { .. }
            ) || self.reconnectable_target().is_some())
            && enter_reconnects(&ev.keystroke.key, m.control, m.alt, m.shift, ev.is_held)
        {
            cx.stop_propagation();
            cx.emit(NoticeEvent::Reconnect);
        }
    }
}

impl Render for NoticeView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        let welcome = matches!(self.kind, NoticeKind::Welcome);
        let close_label = cx
            .try_global::<KeymapGlobal>()
            .and_then(|k| close_chord(&k.0));
        // One centred column for every notice. The Welcome tab puts its title on the ground and
        // its cards on sheets; the other notices are one sheet (their text is mostly dim).
        let mut col = div()
            .vbox()
            // Its width comes from the flex basis (shrinking in a narrow pane), not from a
            // max width: a card clamped by max_w was given its height for a wider width, so when
            // its text wrapped further the buttons hung out of the bottom of the card.
            .flex_basis(px(if welcome { 560.0 } else { 640.0 }))
            .flex_shrink()
            .min_w_0()
            .gap(px(10.0))
            .text_color(hsla(p.text))
            .debug_selector(|| "notice-card".into());
        col = if welcome {
            col.px(px(24.0)).py(px(40.0))
        } else {
            col.p(px(20.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(hsla(p.border))
                .bg(p.sheet(p.raised))
        };
        match &self.kind {
            NoticeKind::WhatsNew(w) => {
                col = col.child(
                    div()
                        .text_size(px(20.0))
                        .child(format!("What's new in {}", w.version)),
                );
                col = col.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child("NekoTerm was updated. This is what changed in this version."),
                );
                if w.notes.is_empty() {
                    col = col.child(
                        div()
                            .text_color(hsla(p.text_dim))
                            .child("This release has no notes."),
                    );
                } else {
                    let mut lines = div().vbox().px_2().py_1().text_size(px(13.0));
                    for line in w.notes.lines() {
                        lines = lines.child(div().min_h(px(8.0)).child(line.to_string()));
                    }
                    col = col.child(
                        scroll_container("whats-new-notes", &self.scroll, &p)
                            .max_h(px(420.0))
                            .border_1()
                            .border_color(hsla(p.border))
                            .rounded(px(4.0))
                            .child(lines),
                    );
                }
                col = col.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child(close_tab_sentence(close_label.as_deref())),
                );
            }
            NoticeKind::Welcome => {
                // Title and intro sit on the ground (full-strength text, which `ground_ui` keeps
                // at 4.5:1); everything with dim text is on a sheet.
                let keymap = cx
                    .try_global::<KeymapGlobal>()
                    .map(|k| k.0.clone())
                    .unwrap_or_default();
                col = col.child(
                    div()
                        .text_size(px(24.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("Welcome to NekoTerm"),
                );
                col = col.child(div().text_size(px(13.0)).pb(px(6.0)).child(
                    "Local shells, SSH, SFTP, telnet, serial, RDP and VNC in one native app.",
                ));
                let stops = self.stops.clone();
                let card = |c: WelcomeCard, stop: usize, cx: &mut Context<Self>| {
                    let action = c.action;
                    let hover = p.sheet(p.hover);
                    let title = div()
                        .hbox_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(div().text_size(px(13.0)).child(c.title))
                        .children(c.chord.as_ref().and_then(|a| keymap.label(a)).map(|k| {
                            div()
                                .flex_none()
                                .px(px(6.0))
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(hsla(p.border))
                                .text_size(px(11.0))
                                .text_color(hsla(p.text_dim))
                                .child(k)
                        }));
                    let el = div()
                        .id(c.id)
                        .track_focus(&stops[stop])
                        .tab_index(0)
                        .cursor_pointer()
                        // Two cards in a row share it evenly, whatever their text.
                        .flex_1()
                        .flex_basis(px(0.0))
                        .min_w_0()
                        .vbox()
                        .gap(px(2.0))
                        .px(px(14.0))
                        .py(px(10.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(hsla(if c.primary { p.accent } else { p.border }))
                        .bg(p.sheet(p.raised))
                        .hover(move |s| s.bg(hover))
                        .child(title)
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(hsla(p.text_dim))
                                .child(c.desc),
                        )
                        .on_click(cx.listener(move |_this, _e: &gpui::ClickEvent, _w, cx| {
                            cx.emit(NoticeEvent::WelcomeAction(action));
                        }));
                    focus_ring(el, &p)
                };
                let [quick, local, import, look, shell] = welcome_cards();
                col = col
                    .child(card(quick, 0, cx))
                    .child(
                        div()
                            .hbox()
                            .gap(px(8.0))
                            .child(card(local, 1, cx))
                            .child(card(import, 2, cx)),
                    )
                    .child(
                        div()
                            .hbox()
                            .gap(px(8.0))
                            .child(card(look, 3, cx))
                            .child(card(shell, 4, cx)),
                    );
                // Basics: the keys a new user needs first, read from the live keymap.
                let mut basics = div().vbox().gap(px(6.0)).child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("Basics"),
                );
                let mut row_of_two = div().hbox().gap(px(16.0));
                let mut in_row = 0;
                for b in welcome_basics(&keymap, cfg!(target_os = "macos")) {
                    let mut item = div()
                        .id(b.id)
                        .flex_1()
                        .flex_basis(px(0.0))
                        .min_w_0()
                        .hbox_center()
                        .gap(px(8.0))
                        .child(div().text_size(px(12.0)).w(px(40.0)).child(b.label));
                    let key = b.key_text().to_string();
                    item = item.child(if b.chord.is_some() {
                        div()
                            .flex_none()
                            .px(px(6.0))
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(hsla(p.border))
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .child(key)
                    } else {
                        div()
                            .flex_none()
                            .text_size(px(11.0))
                            .text_color(hsla(p.text_dim))
                            .child(key)
                    });
                    if let Some(a) = b.also {
                        item = item.child(
                            div()
                                .text_size(px(11.0))
                                .text_color(hsla(p.text_dim))
                                .child(a),
                        );
                    }
                    row_of_two = row_of_two.child(item);
                    in_row += 1;
                    if in_row == 2 {
                        basics = basics.child(row_of_two);
                        row_of_two = div().hbox().gap(px(16.0));
                        in_row = 0;
                    }
                }
                let reopen_state = cx
                    .try_global::<crate::app::SettingsGlobal>()
                    .map(|s| crate::layouts_ui::reopen_tabs_state(&s.0))
                    .unwrap_or(crate::layouts_ui::ReopenTabs::Off);
                let reopen_on = reopen_state == crate::layouts_ui::ReopenTabs::On;
                let reopen_note = reopen_note(reopen_state);
                let reopen = checkbox(
                    "welcome-reopen-tabs",
                    REOPEN_TABS_LABEL,
                    reopen_on,
                    reopen_note.is_none(),
                    &p,
                    cx.listener(move |_this, _e: &gpui::ClickEvent, _w, cx| {
                        cx.emit(NoticeEvent::WelcomeAction(WelcomeAction::ReopenTabs(
                            !reopen_on,
                        )));
                    }),
                )
                .track_focus(&stops[5]);
                col = col.child(
                    div()
                        .vbox()
                        .gap(px(8.0))
                        .px(px(14.0))
                        .py(px(10.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(hsla(p.border))
                        .bg(p.sheet(p.raised))
                        .child(basics)
                        .child(reopen)
                        .children(reopen_note.map(|n| {
                            div()
                                .text_size(px(11.0))
                                .text_color(hsla(p.text_dim))
                                .child(n)
                        })),
                );
                let palette_hint = keymap
                    .label(&Action::CommandPalette)
                    .map(|k| format!("{k} opens the command palette"))
                    .unwrap_or_default();
                col = col.child(
                    div()
                        .hbox_center()
                        .justify_between()
                        .gap(px(8.0))
                        .pt(px(6.0))
                        .child(div().text_size(px(12.0)).child(palette_hint))
                        .child(
                            Btn::secondary("welcome-close", "Close tab", &p)
                                .on(cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                                    cx.emit(NoticeEvent::Close);
                                }))
                                .track_focus(&stops[WELCOME_STOPS - 1]),
                        ),
                );
            }
            NoticeKind::Reconnect(r) => {
                col = col.child(div().text_size(px(20.0)).child(title_of(&self.kind)));
                col = col.child(div().text_color(hsla(p.text_dim)).child(format!(
                    "{} that was open before NekoTerm updated. It is not connected: nothing reconnects by itself, and no password was kept.",
                    describe(r)
                )));
                if let Some(a) = address_of(r) {
                    col = col.child(div().child(format!("Address: {a}")));
                }
                col =
                    col.child(
                        div()
                            .debug_selector(|| "notice-actions".into())
                            .flex_items_center()
                            .gap(px(8.0))
                            .child(Btn::primary("restored-reconnect", "Reconnect", &p).on(
                                cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                                    cx.emit(NoticeEvent::Reconnect)
                                }),
                            ))
                            .children(self.reconnect_all_btn(&p, cx))
                            .child(
                                div()
                                    .text_color(hsla(p.text_dim))
                                    .child(reconnect_close_hint(close_label.as_deref())),
                            ),
                    );
            }
            NoticeKind::SessionReconnect { record: r, error } => {
                let connecting = self.gate.is_busy();
                col = col.child(div().text_size(px(20.0)).child(title_of(&self.kind)));
                col = col.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child(session_reconnect_status(r, connecting)),
                );
                if let Some(a) = address_of(r) {
                    col = col.child(div().child(format!("Address: {a}")));
                }
                if let Some(err) = error {
                    let clean = sanitize_reconnect_error(err);
                    if !clean.is_empty() {
                        col = col.child(div().text_color(hsla(p.danger)).child(clean));
                    }
                }
                let mut row = div()
                    .debug_selector(|| "notice-actions".into())
                    .flex_items_center()
                    .gap(px(8.0))
                    .child(
                        Btn::primary(
                            "session-reconnect",
                            if connecting {
                                "Connecting..."
                            } else {
                                "Reconnect"
                            },
                            &p,
                        )
                        .enabled(!connecting)
                        .on(cx.listener(
                            |this, _e: &gpui::ClickEvent, _w, cx| {
                                if !this.gate.is_busy() {
                                    cx.emit(NoticeEvent::Reconnect);
                                }
                            },
                        )),
                    )
                    .children(self.reconnect_all_btn(&p, cx))
                    .child(
                        Btn::secondary("session-reconnect-close", "Close pane", &p)
                            .on(cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                                cx.emit(NoticeEvent::Close)
                            })),
                    );
                if !connecting {
                    row = row.child(
                        div()
                            .text_color(hsla(p.text_dim))
                            .child("or press Enter to reconnect."),
                    );
                }
                col = col.child(row);
            }
            NoticeKind::RestoredTarget {
                target,
                invalid,
                message,
                ..
            } => {
                let connecting = self.gate.is_busy();
                col = col.child(div().text_size(px(20.0)).child(title_of(&self.kind)));
                col = col.child(
                    div()
                        .text_color(hsla(p.text_dim))
                        .child(restored_target_text(target, connecting)),
                );
                if let Some(err) = invalid.as_ref().or(message.as_ref()) {
                    let clean = sanitize_reconnect_error(err);
                    if !clean.is_empty() {
                        col = col.child(div().text_color(hsla(p.danger)).child(clean));
                    }
                }
                let mut row = div()
                    .debug_selector(|| "notice-actions".into())
                    .flex_items_center()
                    .gap(px(8.0));
                if invalid.is_none() {
                    row = row.child(
                        Btn::primary(
                            "restored-target-reconnect",
                            if connecting {
                                "Connecting..."
                            } else {
                                "Reconnect"
                            },
                            &p,
                        )
                        .enabled(!connecting)
                        .on(cx.listener(
                            |this, _e: &gpui::ClickEvent, _w, cx| {
                                if !this.gate.is_busy() {
                                    cx.emit(NoticeEvent::Reconnect);
                                }
                            },
                        )),
                    );
                }
                row = row.children(self.reconnect_all_btn(&p, cx));
                row = row.child(
                    Btn::secondary("notice-restored-target-close", "Close pane", &p)
                        .on(cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                            cx.emit(NoticeEvent::Close)
                        })),
                );
                col = col.child(row);
            }
            NoticeKind::Unavailable { title, message } => {
                let (clean_title, clean_msg) = sanitize_unavailable(title, message);
                col = col.child(div().text_size(px(20.0)).child(clean_title));
                col = col.child(div().text_color(hsla(p.text_dim)).child(clean_msg));
                col = col.child(
                    div()
                        .debug_selector(|| "notice-actions".into())
                        .flex()
                        .gap(px(8.0))
                        .child(
                            Btn::secondary("notice-unavailable-close", "Close pane", &p)
                                .on(cx.listener(|_this, _e: &gpui::ClickEvent, _w, cx| {
                                    cx.emit(NoticeEvent::Close)
                                })),
                        ),
                );
            }
        }
        let mut root = div()
            .id("notice-view")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .flex()
            .justify_center()
            .items_start()
            .bg(p.ground_ui(p.bg));
        if welcome {
            root = root.overflow_y_scroll();
        } else {
            root = root.pt(px(40.0)).px(px(16.0));
        }
        root.child(col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_welcome_card_for_quick_connect_uses_the_one_name() {
        let [quick, ..] = welcome_cards();
        assert_eq!(quick.title, "Quick connect...");
    }

    #[test]
    fn tab_steps_through_the_welcome_stops_and_wraps() {
        // Seen on screen: Tab did nothing on the Welcome tab.
        assert_eq!(next_stop(None, 6, true), Some(0));
        assert_eq!(next_stop(None, 6, false), Some(5));
        assert_eq!(next_stop(Some(0), 6, true), Some(1));
        assert_eq!(next_stop(Some(5), 6, true), Some(0), "wraps");
        assert_eq!(next_stop(Some(0), 6, false), Some(5), "wraps backwards");
        assert_eq!(next_stop(None, 0, true), None);
    }

    fn chords(basics: &[Basic]) -> Vec<(&'static str, Option<String>)> {
        basics.iter().map(|b| (b.label, b.chord.clone())).collect()
    }

    #[test]
    fn welcome_basics_read_the_live_keys_for_both_key_sets() {
        use crate::actions::Keymap;
        use std::collections::BTreeMap;
        let km = Keymap::from_overrides(&BTreeMap::new());
        let some = |s: &str| Some(s.to_string());
        assert_eq!(
            chords(&welcome_basics(&km, false)),
            vec![
                ("Copy", some("Ctrl+Shift+C")),
                ("Paste", some("Ctrl+Shift+V")),
                ("Find", some("Ctrl+Shift+F")),
                ("Split", some("Ctrl+Shift+D")),
            ]
        );
        let mac = welcome_basics(&km, true);
        assert_eq!(mac[0].chord, some("Cmd+C"));
        assert_eq!(mac[1].chord, some("Cmd+V"));
        // Right-click is named next to Paste only.
        assert_eq!(mac[1].also, Some("or right-click"));
        assert!(mac.iter().filter(|b| b.also.is_some()).count() == 1);
    }

    #[test]
    fn welcome_basics_follow_rebound_and_unbound_keys() {
        use crate::actions::Keymap;
        use std::collections::BTreeMap;
        let mut o = BTreeMap::new();
        o.insert("find_in_terminal".to_string(), "ctrl-alt-f".to_string());
        o.insert("split_right".to_string(), String::new());
        let b = welcome_basics(&Keymap::from_overrides(&o), false);
        assert_eq!(b[2].chord.as_deref(), Some("Ctrl+Alt+F"));
        assert_eq!(b[3].chord, None, "an unbound action shows no key");
        assert_eq!(b[3].key_text(), "not set");
        assert_eq!(b[2].key_text(), "Ctrl+Alt+F");
    }

    #[test]
    fn the_welcome_import_card_mentions_the_ssh_config() {
        let card = welcome_cards()
            .into_iter()
            .find(|c| c.id == "welcome-import-bookmarks")
            .map(|c| c.desc);
        assert!(card.is_some_and(|d| d.contains("SSH config")), "{card:?}");
    }

    #[test]
    fn the_welcome_stops_are_the_cards_the_switch_and_close() {
        assert_eq!(WELCOME_STOPS, welcome_cards().len() + 2);
    }

    #[test]
    fn welcome_and_sidebar_share_the_import_words() {
        let cards = welcome_cards();
        // The sidebar's empty state says the same as the card, and does not repeat Quick connect.
        let sidebar = crate::sidebar::EMPTY_BUTTONS;
        let import = cards.iter().find(|c| c.title == sidebar[1]).map(|c| c.id);
        assert_eq!(import, Some("welcome-import-bookmarks"));
        assert!(cards.iter().any(|c| c.title == "Quick connect..."));
        assert!(!sidebar.iter().any(|b| b.contains("Quick connect")));
    }

    #[test]
    fn a_chosen_saved_layout_disables_the_welcome_check_box_with_a_note() {
        use crate::layouts_ui::ReopenTabs;
        assert_eq!(reopen_note(ReopenTabs::Off), None);
        assert_eq!(reopen_note(ReopenTabs::On), None);
        let n = reopen_note(ReopenTabs::SavedLayout).unwrap();
        assert!(n.contains("saved layout") && n.contains("Settings"), "{n}");
    }

    #[test]
    fn notice_cards_read_the_bound_close_chord() {
        use crate::actions::Keymap;
        use std::collections::BTreeMap;
        let default = Keymap::from_overrides(&BTreeMap::new());
        assert_eq!(close_chord(&default).as_deref(), Some("Ctrl+Shift+W"));
        let mut o = BTreeMap::new();
        o.insert("close_pane".to_string(), "ctrl-alt-q".to_string());
        let rebound = close_chord(&Keymap::from_overrides(&o));
        assert_eq!(rebound.as_deref(), Some("Ctrl+Alt+Q"));
        let said = close_tab_sentence(rebound.as_deref());
        assert!(
            said.contains("Ctrl+Alt+Q") && !said.contains("Ctrl+Shift+W"),
            "{said}"
        );
        let hint = reconnect_close_hint(rebound.as_deref());
        assert!(
            hint.contains("Ctrl+Alt+Q") && !hint.contains("Ctrl+Shift+W"),
            "{hint}"
        );
        // No key bound: the sentences point at the tab's close button, not at a key.
        for s in [close_tab_sentence(None), reconnect_close_hint(None)] {
            assert!(s.contains('\u{d7}') && !s.contains("Ctrl+"), "{s}");
        }
    }

    fn quick(text: &str) -> TabRecord {
        TabRecord::new(TabKind::Quick { text: text.into() }, "prod").unwrap()
    }

    #[test]
    fn a_quick_connect_tab_shows_its_address_written_out_and_cut() {
        assert_eq!(
            address_of(&quick("me@host:2222")).as_deref(),
            Some("me@host:2222")
        );
        let hostile = address_of(&quick("a\u{202e}b\nc")).unwrap();
        assert!(
            !hostile.contains('\u{202e}') && !hostile.contains('\n'),
            "{hostile}"
        );
        let long = address_of(&quick(&"h".repeat(400))).unwrap();
        assert!(long.chars().count() <= 81, "{}", long.chars().count());
        let b = TabRecord::new(TabKind::Bookmark { id: "b1".into() }, "prod").unwrap();
        assert_eq!(address_of(&b), None);
        assert_eq!(
            address_of(&TabRecord::new(TabKind::Local, "").unwrap()),
            None
        );
    }

    #[test]
    fn enter_reconnects_once_and_a_held_key_does_not() {
        assert!(enter_reconnects("enter", false, false, false, false));
        assert!(
            !enter_reconnects("enter", false, false, false, true),
            "key repeat"
        );
        assert!(!enter_reconnects("enter", true, false, false, false));
        assert!(!enter_reconnects("enter", false, true, false, false));
        assert!(!enter_reconnects("enter", false, false, true, false));
        assert!(!enter_reconnects("a", false, false, false, false));
    }

    #[test]
    fn reconnect_all_shows_only_when_two_or_more_tabs_wait() {
        assert_eq!(reconnect_all_label(0), None);
        assert_eq!(reconnect_all_label(1), None);
        assert_eq!(reconnect_all_label(3).as_deref(), Some("Reconnect all (3)"));
    }

    #[test]
    fn a_second_reconnect_press_waits_for_the_first_to_answer() {
        let mut g = ReconnectGate::default();
        assert!(g.begin());
        assert!(!g.begin(), "in flight: a second press starts nothing");
        g.end();
        assert!(
            g.begin(),
            "after a failed or finished connect the user can retry"
        );
    }

    #[test]
    fn session_reconnect_and_unavailable_titles_and_records_work() {
        let r = TabRecord::new(TabKind::Bookmark { id: "bm1".into() }, "db-prod").unwrap();
        let kind = NoticeKind::SessionReconnect {
            record: r.clone(),
            error: Some("connection refused".into()),
        };
        assert_eq!(title_of(&kind), "db-prod");
        let unavail = NoticeKind::Unavailable {
            title: "missing".into(),
            message: "deleted".into(),
        };
        assert_eq!(title_of(&unavail), "missing");
        assert_eq!(title_of(&NoticeKind::Welcome), "Welcome");
    }

    #[test]
    fn a_long_pod_name_does_not_cut_off_the_shell_and_the_context_note() {
        let target = RestoreTarget::Kubernetes {
            context: None,
            namespace: "production-payments".into(),
            pod: "checkout-service-7d9f8b6c5d-x2x9z-with-a-long-generated-suffix".into(),
            container: Some("app".into()),
            shell: "/bin/bash".into(),
        };
        let text = restored_target_text(&target, false);
        assert!(text.contains("/bin/bash"), "{text}");
        assert!(text.contains("context"), "{text}");
    }

    #[test]
    fn a_label_in_the_file_cannot_change_what_the_restored_notice_says() {
        let target = RestoreTarget::Docker {
            context: None,
            name: "web".into(),
            shell: "/bin/sh".into(),
        };
        let real = restored_target_text(&target, false);
        assert!(real.contains("web"));
        // The same target under a label naming another container: the text is the same.
        let kind = NoticeKind::restored_target(target.clone(), "docker: prod-db".into());
        assert_eq!(title_of(&kind), "docker: prod-db");
        assert_eq!(restored_target_text(&target, false), real);
        assert!(!real.contains("prod-db"));
        // A target that fails the validators is invalid (Close only); a good one is not.
        let bad = NoticeKind::restored_target(
            RestoreTarget::Docker {
                context: None,
                name: "--privileged".into(),
                shell: "/bin/sh".into(),
            },
            "x".into(),
        );
        assert!(matches!(
            bad,
            NoticeKind::RestoredTarget {
                invalid: Some(_),
                ..
            }
        ));
        assert!(matches!(
            kind,
            NoticeKind::RestoredTarget { invalid: None, .. }
        ));
    }

    #[test]
    fn untrusted_notice_text_strips_bidi_and_control_chars() {
        let (t, m) = sanitize_unavailable("evil\u{202E}title\x1b[31m", "bad\u{009B}msg\r\nnext");
        assert!(!t.contains('\u{202E}') && !t.contains('\x1b'));
        assert_eq!(t, "eviltitle[31m");
        assert!(!m.contains('\u{009B}') && !m.contains('\n') && !m.contains('\r'));
        assert_eq!(m, "badmsg next");

        let unavail = NoticeKind::Unavailable {
            title: "\u{202E}\x1b".into(),
            message: "x".into(),
        };
        assert_eq!(title_of(&unavail), "Unavailable");

        let err = sanitize_reconnect_error("auth\u{202E}failed\u{009D}\nretry");
        assert!(!err.contains('\u{202E}') && !err.contains('\u{009D}') && !err.contains('\n'));
        assert_eq!(err, "authfailed retry");

        let r = TabRecord::new(TabKind::Bookmark { id: "bm1".into() }, "db").unwrap();
        assert_eq!(session_reconnect_status(&r, true), "Connecting...");
    }
}

/// Layout of the bordered notice card (gpui test platform; Linux CI only, like the other gpui
/// tests).
#[cfg(all(test, not(windows)))]
mod layout_tests {
    use super::*;
    use gpui::{Bounds, Pixels, TestAppContext, VisualTestContext, size};

    fn inside(inner: &Bounds<Pixels>, outer: &Bounds<Pixels>) -> bool {
        let s = px(0.6);
        inner.left() >= outer.left() - s
            && inner.right() <= outer.right() + s
            && inner.top() >= outer.top() - s
            && inner.bottom() <= outer.bottom() + s
    }

    fn card_holds_its_buttons(kind: NoticeKind, width: f32, cx: &mut TestAppContext) {
        let (_view, cx): (_, &mut VisualTestContext) =
            cx.add_window_view(|_, cx| NoticeView::new(kind, cx));
        cx.simulate_resize(size(px(width), px(600.0)));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let card = cx.debug_bounds("notice-card").expect("card drawn");
        let actions = cx.debug_bounds("notice-actions").expect("actions drawn");
        // 640 px wide where there is room, the pane less its margins where there is not.
        let want = (width - 32.0).min(640.0);
        assert!(
            (f32::from(card.size.width) - want).abs() < 1.0,
            "at {width} px the card is {card:?}, want {want} px wide"
        );
        assert!(
            inside(&actions, &card),
            "at {width} px the buttons {actions:?} spill out of the card {card:?}"
        );
        // The card's own padding stays under the buttons.
        assert!(
            card.bottom() - actions.bottom() >= px(16.0),
            "at {width} px no room under the buttons: card {card:?}, buttons {actions:?}"
        );
    }

    fn bookmark() -> TabRecord {
        TabRecord::new(TabKind::Bookmark { id: "b1".into() }, "archetype").unwrap()
    }

    // Seen on screen: the Reconnect button hung out of the bottom of the card when the text
    // above it wrapped (the card was sized as if the text were one line).
    #[gpui::test]
    fn a_reconnect_card_holds_its_button_when_the_text_wraps(cx: &mut TestAppContext) {
        for width in [1200.0, 640.0, 420.0] {
            card_holds_its_buttons(NoticeKind::Reconnect(bookmark()), width, cx);
        }
    }

    #[gpui::test]
    fn the_other_notice_cards_hold_their_buttons(cx: &mut TestAppContext) {
        for width in [1200.0, 420.0] {
            card_holds_its_buttons(
                NoticeKind::SessionReconnect {
                    record: bookmark(),
                    error: Some("the host refused the connection after a long wait".into()),
                },
                width,
                cx,
            );
            card_holds_its_buttons(
                NoticeKind::Unavailable {
                    title: "gone".into(),
                    message: "This bookmark was deleted after the layout was saved, so there is nothing to open here.".into(),
                },
                width,
                cx,
            );
        }
    }
}
