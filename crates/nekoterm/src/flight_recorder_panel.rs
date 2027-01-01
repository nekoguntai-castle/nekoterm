//! The flight recorder's bottom drawer (`Action::ToggleFlightRecorder`): the active pane's
//! timeline with filters, a detail pane and the export buttons.
//!
//! It holds no copy of the events: only a `Weak` to the pane's log, so closing a pane frees them.
//! What reaches outside the panel (jump, undo, copy, export, save) is asked of the root, which is
//! told the pane in every request.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::{Rc, Weak};

use gpui::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Render, SharedString, StatefulInteractiveElement,
    Styled, Subscription, UniformListScrollHandle, Window, div, px,
};

use crate::flight_recorder::{
    EventKind, Filter, FlightHandle, KindFilter, SessionFlightLog, UndoStatus, duration_text,
    now_ms, time_text,
};
use crate::ui::flex::LayoutExt;
use crate::ui::list::{SCROLLBAR_GUTTER, scroll_to, virtual_list};
use crate::ui::palette::{self, Palette, hsla};
use crate::ui::panes::PaneId;
use crate::ui::scale::{R_CONTROL, T_CAPTION, T_SMALL};
use crate::ui::text_field::{FieldEvent, TextField};
use crate::ui::widgets::{Btn, checkbox, close_icon_btn, panel_header_bar};

const LIST_WIDTH: f32 = 420.0;
pub(crate) const NOTHING: &str = "Nothing to show.";
pub(crate) const HIDDEN: &str = "The filters hide every entry.";
pub(crate) const NO_MARKS: &str =
    "Commands appear only with shell integration on (palette: Set up shell integration...).";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlightPanelEvent {
    Close,
    Jump { pane: PaneId, token: u64, seq: u64 },
    Undo { pane: PaneId, id: u64 },
    Copy { pane: PaneId, id: u64 },
    CopyMarkdown(PaneId),
    Export(PaneId),
    SaveQuick { pane: PaneId, ids: Vec<u64> },
}

/// The pane the panel shows.
struct Target {
    pane: PaneId,
    log: Weak<RefCell<SessionFlightLog>>,
    label: String,
    private: bool,
}

pub struct FlightRecorderPanel {
    focus: FocusHandle,
    target: Option<Target>,
    pub(crate) filter: Filter,
    pub(crate) selected: Option<u64>,
    /// Commands ticked for "Save as Quick Command".
    pub(crate) checked: HashSet<u64>,
    search: Entity<TextField>,
    note: Entity<TextField>,
    pub(crate) adding_note: bool,
    _subs: [Subscription; 2],
    list_scroll: UniformListScrollHandle,
    detail_scroll: UniformListScrollHandle,
}

impl EventEmitter<FlightPanelEvent> for FlightRecorderPanel {}

impl Focusable for FlightRecorderPanel {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl FlightRecorderPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            TextField::new("flight-search", cx)
                .placeholder("Search")
                .with_a11y_label("Search the timeline")
        });
        let note = cx.new(|cx| {
            TextField::new("flight-note", cx)
                .placeholder("Note, then Enter")
                .with_max_chars(crate::flight_recorder::MAX_NOTE_CHARS)
                .with_a11y_label("Note")
        });
        let search_sub = cx.subscribe(&search, |this, f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => {
                this.filter.query = f.read(cx).text().to_string();
                cx.notify();
            }
            FieldEvent::Submit => {}
            FieldEvent::Cancel => this.clear_search(cx),
        });
        let note_sub = cx.subscribe(&note, |this, f, ev: &FieldEvent, cx| match ev {
            FieldEvent::Changed => {}
            FieldEvent::Submit => {
                let text = f.read(cx).text().to_string();
                this.add_note(&text, cx);
            }
            FieldEvent::Cancel => {
                this.adding_note = false;
                cx.notify();
            }
        });
        Self {
            focus: cx.focus_handle(),
            target: None,
            filter: Filter::default(),
            selected: None,
            checked: HashSet::new(),
            search,
            note,
            adding_note: false,
            _subs: [search_sub, note_sub],
            list_scroll: UniformListScrollHandle::new(),
            detail_scroll: UniformListScrollHandle::new(),
        }
    }

    pub fn focus_handles(&self) -> Vec<FocusHandle> {
        vec![self.focus.clone()]
    }

    pub fn primary_focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// Show `pane`'s log. Event numbers belong to one log, so a change of log drops the
    /// selection, the ticks and a half-typed note.
    pub fn set_target(
        &mut self,
        pane: Option<(PaneId, &FlightHandle, String, bool)>,
        cx: &mut Context<Self>,
    ) {
        let same = match (&self.target, &pane) {
            (Some(t), Some((_, log, ..))) => std::ptr::eq(t.log.as_ptr(), Rc::as_ptr(log)),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.selected = None;
            self.checked.clear();
            self.adding_note = false;
            self.note.update(cx, |f, cx| f.clear(cx));
        }
        self.target = pane.map(|(pane, log, label, private)| Target {
            pane,
            log: Rc::downgrade(log),
            label,
            private,
        });
    }

    fn log(&self) -> Option<FlightHandle> {
        self.target.as_ref()?.log.upgrade()
    }

    pub(crate) fn pane(&self) -> Option<PaneId> {
        self.target.as_ref().map(|t| t.pane)
    }

    /// The events shown, oldest first.
    pub(crate) fn shown_ids(&self) -> Vec<u64> {
        self.log().map_or_else(Vec::new, |log| {
            log.borrow()
                .events()
                .filter(|e| self.filter.matches(e))
                .map(|e| e.id)
                .collect()
        })
    }

    /// What stands in the list when it has no row.
    pub(crate) fn empty_text(&self) -> &'static str {
        let Some(log) = self.log() else {
            return NOTHING;
        };
        let log = log.borrow();
        // No command will ever show without the marks, whatever the filters say.
        let unmarked = !log.has_marks()
            && (log.events().next().is_none() || self.filter.kind == KindFilter::Commands);
        if unmarked {
            NO_MARKS
        } else if log.events().next().is_some() {
            HIDDEN
        } else {
            NOTHING
        }
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.filter.query.clear();
        self.search.update(cx, |f, cx| f.clear(cx));
        cx.notify();
    }

    pub(crate) fn add_note(&mut self, text: &str, cx: &mut Context<Self>) {
        let Some(log) = self.log() else {
            return;
        };
        if log.borrow_mut().record_note(text, now_ms()) {
            self.adding_note = false;
            self.note.update(cx, |f, cx| f.clear(cx));
            cx.notify();
        }
    }

    pub(crate) fn clear_timeline(&mut self, cx: &mut Context<Self>) {
        if let Some(log) = self.log() {
            log.borrow_mut().clear();
        }
        self.selected = None;
        self.checked.clear();
        cx.notify();
    }

    /// The ticked commands that may still be saved.
    pub(crate) fn ticked(&self) -> Vec<u64> {
        self.log().map_or_else(Vec::new, |log| {
            log.borrow()
                .events()
                .filter(|e| self.checked.contains(&e.id) && e.runbook_eligible())
                .map(|e| e.id)
                .collect()
        })
    }

    fn toggle_tick(&mut self, id: u64, cx: &mut Context<Self>) {
        if !self.checked.remove(&id) {
            self.checked.insert(id);
        }
        cx.notify();
    }

    /// Move the selection; the list is drawn newest first.
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let mut ids = self.shown_ids();
        ids.reverse();
        if ids.is_empty() {
            return;
        }
        let next = self
            .selected
            .and_then(|s| ids.iter().position(|&i| i == s))
            .map_or(0, |at| at.saturating_add_signed(delta).min(ids.len() - 1));
        self.selected = ids.get(next).copied();
        scroll_to(&self.list_scroll, next);
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        match ev.keystroke.key.as_str() {
            "escape" => cx.emit(FlightPanelEvent::Close),
            "up" => self.step(-1, cx),
            "down" => self.step(1, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn chip(
        id: &'static str,
        label: &'static str,
        on: bool,
        p: &Palette,
        cx: &mut Context<Self>,
        f: impl Fn(&mut Filter) + 'static,
    ) -> gpui::AnyElement {
        let btn = if on {
            Btn::primary(id, label, p)
        } else {
            Btn::ghost(id, label, p)
        };
        btn.on(cx.listener(move |this, _e, _w, cx| {
            f(&mut this.filter);
            cx.notify();
        }))
        .into_any_element()
    }

    fn render_list(&self, p: Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut ids = self.shown_ids();
        ids.reverse();
        if ids.is_empty() {
            return div()
                .p(px(10.0))
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child(self.empty_text())
                .into_any_element();
        }
        let me = cx.entity();
        virtual_list(
            "flight-list",
            ids.len(),
            &self.list_scroll,
            &p,
            move |range, _window, cx| {
                let this = me.read(cx);
                let Some(log) = this.log() else {
                    return Vec::new();
                };
                let log = log.borrow();
                let private = this.target.as_ref().is_some_and(|t| t.private);
                range
                    .filter_map(|ix| {
                        let id = *ids.get(ix)?;
                        let e = log.event(id)?;
                        let (kind, extra) = match &e.kind {
                            EventKind::Command(c) => (
                                "Command",
                                match (c.running, c.exit, c.duration_ms) {
                                    (true, ..) => "running".to_string(),
                                    (_, Some(x), Some(d)) => {
                                        format!("exit {x} \u{00B7} {}", duration_text(d))
                                    }
                                    (_, Some(x), None) => format!("exit {x}"),
                                    _ => String::new(),
                                },
                            ),
                            EventKind::File(f) => (
                                "File",
                                f.error.as_ref().map_or("", |_| "failed").to_string(),
                            ),
                            EventKind::Session { .. } => ("Event", String::new()),
                            EventKind::Note { .. } => ("Note", String::new()),
                        };
                        let selected = this.selected == Some(id);
                        let tick = (!private && e.runbook_eligible()).then(|| {
                            let me = me.clone();
                            checkbox(
                                ("flight-tick", id),
                                "",
                                this.checked.contains(&id),
                                true,
                                &p,
                                move |_e, _w, cx| {
                                    me.update(cx, |this, cx| this.toggle_tick(id, cx))
                                },
                            )
                        });
                        let me = me.clone();
                        Some(
                            div()
                                .id(("flight-row", id))
                                .w_full()
                                .h(px(24.0))
                                .px(px(6.0))
                                .hbox_center()
                                .gap(px(6.0))
                                .cursor_pointer()
                                .text_size(px(T_SMALL))
                                .text_color(hsla(if e.failed() { p.danger } else { p.text }))
                                .bg(hsla(if selected { p.raised } else { p.panel }))
                                .on_click(move |_e, _w, cx| {
                                    me.update(cx, |this, cx| {
                                        this.selected = Some(id);
                                        cx.notify();
                                    })
                                })
                                .child(div().w(px(20.0)).flex_none().children(tick))
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(T_CAPTION))
                                        .text_color(hsla(p.text_dim))
                                        .child(time_text(e.at_ms)),
                                )
                                .child(
                                    div()
                                        .w(px(58.0))
                                        .flex_none()
                                        .text_size(px(T_CAPTION))
                                        .text_color(hsla(p.text_dim))
                                        .child(kind),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(e.summary()),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .pr(px(SCROLLBAR_GUTTER))
                                        .text_size(px(T_CAPTION))
                                        .child(extra),
                                )
                                .into_any_element(),
                        )
                    })
                    .collect()
            },
        )
        .into_any_element()
    }

    fn render_detail(&self, p: Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let chosen = self.log().and_then(|log| {
            let log = log.borrow();
            let e = log.event(self.selected?)?;
            Some((e.id, e.detail(), e.jump_target(), e.undo_status()))
        });
        let (Some((id, detail, jump, undo)), Some(pane)) = (chosen, self.pane()) else {
            return div()
                .flex_1()
                .p(px(10.0))
                .text_size(px(T_SMALL))
                .text_color(hsla(p.text_dim))
                .child("Select an entry to see it.")
                .into_any_element();
        };
        let mut actions = div().flex_none().hbox_center().gap(px(6.0)).p(px(4.0));
        if let Some((token, seq)) = jump {
            actions = actions.child(Btn::secondary("flight-jump", "Jump to scrollback", &p).on(
                cx.listener(move |_t, _e, _w, cx| {
                    cx.emit(FlightPanelEvent::Jump { pane, token, seq })
                }),
            ));
        }
        if matches!(undo, UndoStatus::Ready | UndoStatus::Running) {
            actions =
                actions.child(
                    Btn::secondary(
                        "flight-undo",
                        if undo == UndoStatus::Running {
                            "Undoing"
                        } else {
                            "Undo"
                        },
                        &p,
                    )
                    .enabled(undo == UndoStatus::Ready)
                    .on(cx.listener(move |_t, _e, _w, cx| {
                        cx.emit(FlightPanelEvent::Undo { pane, id })
                    })),
                );
        }
        actions =
            actions.child(Btn::ghost("flight-copy", "Copy", &p).on(
                cx.listener(move |_t, _e, _w, cx| cx.emit(FlightPanelEvent::Copy { pane, id })),
            ));
        let note = match undo {
            UndoStatus::Done => Some("Undone."),
            UndoStatus::Dropped => Some("Undo was let go to save memory."),
            _ => None,
        };
        if let Some(note) = note {
            actions = actions.child(
                div()
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.text_dim))
                    .child(note),
            );
        }
        let lines: Rc<Vec<SharedString>> = Rc::new(
            detail
                .lines()
                .map(|l| SharedString::from(l.to_string()))
                .collect(),
        );
        let text = virtual_list(
            "flight-detail",
            lines.len(),
            &self.detail_scroll,
            &p,
            move |range, _window, _cx| {
                range
                    .filter_map(|ix| lines.get(ix).cloned())
                    .map(|l| {
                        div()
                            .h(px(18.0))
                            .px(px(8.0))
                            .whitespace_nowrap()
                            .font_family("monospace")
                            .text_size(px(T_SMALL))
                            .text_color(hsla(p.text))
                            .child(l)
                            .into_any_element()
                    })
                    .collect()
            },
        );
        div()
            .flex_1()
            .min_w_0()
            .vbox()
            .child(actions)
            .child(div().flex_1().min_h_0().overflow_hidden().child(text))
            .into_any_element()
    }
}

impl Render for FlightRecorderPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette::current(cx);
        self.search.update(cx, |f, _| f.set_palette(p));
        self.note.update(cx, |f, _| f.set_palette(p));
        let any = self.log().is_some_and(|l| !l.borrow().is_empty());
        let ticked = self.ticked().len();
        let pane = self.pane();
        let (label, private) = self
            .target
            .as_ref()
            .map_or((String::new(), false), |t| (t.label.clone(), t.private));

        let mut header = panel_header_bar(&p)
            .gap(px(6.0))
            .py(px(4.0))
            .bg(p.chrome_inner(p.raised))
            .child(
                div()
                    .flex_none()
                    .max_w(px(280.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(T_SMALL))
                    .text_color(hsla(p.text))
                    .child(if label.is_empty() {
                        "Flight recorder".to_string()
                    } else {
                        format!("Flight recorder: {label}")
                    }),
            );
        if private {
            header = header.child(
                div()
                    .flex_none()
                    .px(px(6.0))
                    .rounded(px(R_CONTROL))
                    .border_1()
                    .border_color(hsla(p.warn))
                    .text_size(px(T_CAPTION))
                    .text_color(hsla(p.warn))
                    .child("Private tab: in memory only, cleared on close. Export removes known host names and addresses only."),
            );
        }
        for kind in KindFilter::ALL {
            header = header.child(Self::chip(
                match kind {
                    KindFilter::All => "flight-all",
                    KindFilter::Commands => "flight-commands",
                    KindFilter::Files => "flight-files",
                    KindFilter::Events => "flight-events",
                    KindFilter::Notes => "flight-notes",
                },
                kind.label(),
                self.filter.kind == kind,
                &p,
                cx,
                move |f| f.kind = kind,
            ));
        }
        let header = header
            .child(Self::chip(
                "flight-failed",
                "Failed only",
                self.filter.failed_only,
                &p,
                cx,
                |f| f.failed_only = !f.failed_only,
            ))
            .child(div().flex_1().min_w(px(90.0)).child(self.search.clone()))
            .child(
                Btn::ghost("flight-add-note", "Add note", &p)
                    .enabled(pane.is_some())
                    .on(cx.listener(|this, _e, window, cx| {
                        this.adding_note = true;
                        this.note.update(cx, |f, _| f.focus(window));
                        cx.notify();
                    })),
            )
            .child(close_icon_btn(
                "flight-close",
                "Close flight recorder",
                &p,
                cx.listener(|_t, _e, _w, cx| cx.emit(FlightPanelEvent::Close)),
            ));

        let body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_row()
            .child(
                div()
                    .w(px(LIST_WIDTH))
                    .h_full()
                    .flex_none()
                    .overflow_hidden()
                    .border_r_1()
                    .border_color(hsla(p.border))
                    .child(self.render_list(p, cx)),
            )
            .child(self.render_detail(p, cx));

        let footer = div()
            .flex_none()
            .hbox_center()
            .gap(px(6.0))
            .px(px(8.0))
            .py(px(3.0))
            .border_t_1()
            .border_color(hsla(p.border))
            .child(
                Btn::secondary("flight-export", "Export postmortem...", &p)
                    .enabled(any)
                    .on(cx.listener(|this, _e, _w, cx| {
                        if let Some(pane) = this.pane() {
                            cx.emit(FlightPanelEvent::Export(pane));
                        }
                    })),
            )
            .child(
                Btn::ghost("flight-copy-markdown", "Copy Markdown", &p)
                    .enabled(any)
                    .on(cx.listener(|this, _e, _w, cx| {
                        if let Some(pane) = this.pane() {
                            cx.emit(FlightPanelEvent::CopyMarkdown(pane));
                        }
                    })),
            )
            .child(
                Btn::ghost(
                    "flight-save-quick",
                    SharedString::from(if ticked == 0 {
                        "Save as Quick Command...".to_string()
                    } else {
                        format!("Save as Quick Command... ({ticked})")
                    }),
                    &p,
                )
                .enabled(!private && ticked > 0)
                .on(cx.listener(|this, _e, _w, cx| {
                    if let Some(pane) = this.pane() {
                        let ids = this.ticked();
                        cx.emit(FlightPanelEvent::SaveQuick { pane, ids });
                    }
                })),
            )
            .child(div().flex_1())
            .child(
                Btn::ghost("flight-clear", "Clear timeline", &p)
                    .enabled(any)
                    .on(cx.listener(|this, _e, _w, cx| this.clear_timeline(cx))),
            );

        let mut root = div()
            .id("flight-recorder")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .vbox()
            .bg(hsla(p.panel))
            .child(header);
        if self.adding_note {
            root = root.child(
                div()
                    .flex_none()
                    .px(px(8.0))
                    .py(px(3.0))
                    .child(self.note.clone()),
            );
        }
        root.child(body).child(footer)
    }
}
